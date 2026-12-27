mod package;
use clap::{CommandFactory, Parser, Subcommand};
use package::{hash, load, valid_digest, verify, Manifest, R};
use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    fs::{self, File, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, ExitCode},
};

const MARKER: &str = "ARCHMAP-RUST-INSTALL/1\n";
const CBM: &str = "tools/cbm-0.9.0/codebase-memory-mcp.exe";
/// The `coevon` command on PATH: a copy of this manager in its own folder, so that folder exposes nothing else. It
/// runs the selected release's CLI, so agent settings that name it keep working after upgrades and rollbacks.
const ENTRY_DIR: &str = "bin";
const ENTRY_NAME: &str = "coevon.exe";
const ENTRIES: [&str; 2] = ["Coevon.exe", "bin/coevon.exe"];
/// Tells the CLI which stable path started it, for `mcp-config` to print instead of a release folder.
const ENTRY_VAR: &str = "COEVON_ENTRY";
/// Where shortcuts take their icon from: the selected release's own icon, kept beside the launcher, so a shortcut always
/// shows the icon of what it opens. The window keeps it too when it starts (`win/Model/InstallIcon.cs`).
const ICON: &str = "Coevon.ico";
const RELEASE_ICON: &str = "Assets/archmap.ico";
#[derive(Parser)]
#[command(name = "coevon-install", version = option_env!("COEVON_RELEASE").unwrap_or(env!("CARGO_PKG_VERSION")), about = "Coevon offline per-user installation manager")]
struct Args {
    #[arg(long, global = true)]
    root: Option<PathBuf>,
    #[command(subcommand)]
    command: Option<Action>,
}
#[derive(Subcommand)]
enum Action {
    /// Verify and install the package beside this executable, or specify another package.
    Install {
        #[arg(long)]
        package: Option<PathBuf>,
        #[arg(long)]
        expected_manifest_sha256: Option<String>,
    },
    Status,
    Verify,
    Rollback,
    /// Forward all arguments after -- to the selected release.
    Launch {
        #[arg(long)]
        cli: bool,
        #[arg(last = true)]
        args: Vec<OsString>,
    },
}
#[derive(Serialize, Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Active {
    current: String,
    previous: Option<String>,
}
struct Install {
    root: PathBuf,
}

fn atomic(path: &Path, data: &[u8]) -> R<()> {
    let mut temp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or("Missing destination directory")?)?;
    temp.write_all(data)?;
    temp.as_file().sync_all()?;
    temp.persist(path)?;
    Ok(())
}
/// Puts a copy of this manager at `path`; fails rather than replace anything already there.
fn copy_self(path: &Path) -> R<()> {
    let mut tmp =
        tempfile::NamedTempFile::new_in(path.parent().ok_or("Missing destination directory")?)?;
    std::io::copy(&mut File::open(std::env::current_exe()?)?, &mut tmp)?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(path)?;
    Ok(())
}
fn checked_entry(root: &Path, name: &str) -> R<PathBuf> {
    let path = package::checked_file(root, name)?;
    if fs::metadata(&path)?.len() == 0 {
        return Err(format!("Empty installation entry: {}", path.display()).into());
    }
    Ok(path)
}

/// The installation this program belongs to when it runs as `<root>\bin\coevon.exe`, the `coevon` command.
fn entry_root(exe: &Path) -> Option<PathBuf> {
    let bin = exe.parent()?;
    let root = bin.parent()?;
    (exe.file_name()?.to_str()?.eq_ignore_ascii_case(ENTRY_NAME)
        && bin.file_name()?.to_str()?.eq_ignore_ascii_case(ENTRY_DIR)
        && root.join("archmap-rust.root").is_file())
    .then(|| root.to_owned())
}
/// While the `coevon` command waits for the CLI, Ctrl+C is the CLI's to handle: the console sends it to both, and the
/// command must not return to the prompt while the CLI is still writing. A handler (unlike ignoring the signal) is not
/// inherited by the CLI.
fn leave_ctrl_c_to_the_cli() {
    #[cfg(windows)]
    {
        unsafe extern "system" fn handled(_event: u32) -> i32 {
            1
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn SetConsoleCtrlHandler(
                handler: Option<unsafe extern "system" fn(u32) -> i32>,
                add: i32,
            ) -> i32;
        }
        // SAFETY: registers a handler that only returns TRUE; it lives for the whole process.
        unsafe { SetConsoleCtrlHandler(Some(handled), 1) };
    }
}
/// Copies a release's icon to where shortcuts take theirs from, when it is not there already, and tells Windows to show
/// icons again. A release without an icon leaves it as it was. Whether anything was written.
fn keep_icon(root: &Path, release: &Path, m: &Manifest) -> R<bool> {
    let Some(expected) = m.files.get(RELEASE_ICON) else {
        return Ok(false);
    };
    let source = package::checked_file(release, RELEASE_ICON)?;
    if &hash(&source)? != expected {
        return Err("Release icon checksum mismatch".into());
    }
    let bytes = fs::read(&source)?;
    let target = root.join(ICON);
    if fs::read(&target).ok().as_deref() == Some(bytes.as_slice()) {
        return Ok(false);
    }
    atomic(&target, &bytes)?;
    icons_changed();
    Ok(true)
}

/// Tells Windows Explorer that icons changed, so shortcuts show the new one at once.
fn icons_changed() {
    #[cfg(windows)]
    {
        #[link(name = "shell32")]
        extern "system" {
            fn SHChangeNotify(
                event: i32,
                flags: u32,
                item1: *const std::ffi::c_void,
                item2: *const std::ffi::c_void,
            );
        }
        const SHCNE_ASSOCCHANGED: i32 = 0x0800_0000;
        const SHCNF_IDLIST: u32 = 0;
        // SAFETY: a documented broadcast that takes no items.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
    }
}

impl Install {
    /// Shortcuts show the icon of the release now selected. Nothing here stops an install or a rollback.
    fn keep_icon(&self) {
        let kept = self
            .active()
            .and_then(|a| self.release(&a.current))
            .and_then(|(path, m)| keep_icon(&self.root, &path, &m));
        if let Err(e) = kept {
            eprintln!("Shortcut icon not updated: {e}");
        }
    }
    fn open(root: &Path, create: bool) -> R<Self> {
        if !root.exists() && create {
            fs::create_dir_all(root)?
        }
        let root = dunce::canonicalize(root)?;
        let marker = root.join("archmap-rust.root");
        if !marker.exists() && create {
            if fs::read_dir(&root)?.next().is_some() {
                return Err(
                    "Install root contains other files. Select a dedicated empty directory.".into(),
                );
            }
            let mut temp = tempfile::NamedTempFile::new_in(&root)?;
            temp.write_all(MARKER.as_bytes())?;
            temp.as_file().sync_all()?;
            temp.persist_noclobber(&marker)?;
        }
        if fs::read_to_string(package::checked_file(&root, "archmap-rust.root")?)? != MARKER {
            return Err("Directory is not a Coevon installation".into());
        }
        Ok(Self { root })
    }
    fn lock(&self) -> R<File> {
        let lock = self.root.join("maintenance.lock");
        if lock.exists() {
            package::checked_file(&self.root, "maintenance.lock")?;
        }
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(lock)?;
        f.try_lock()?;
        Ok(f)
    }
    fn active(&self) -> R<Active> {
        let a: Active = serde_json::from_slice(&fs::read(package::checked_file(
            &self.root,
            "active.json",
        )?)?)?;
        if !valid_digest(&a.current) || a.previous.as_ref().is_some_and(|h| !valid_digest(h)) {
            return Err("Invalid release pointer".into());
        }
        Ok(a)
    }
    fn release(&self, id: &str) -> R<(PathBuf, Manifest)> {
        if !valid_digest(id) {
            return Err("Invalid release identifier".into());
        }
        let path = self.root.join("releases").join(id);
        if dunce::canonicalize(&path)? != path {
            return Err("Redirected release directory".into());
        }
        let (actual, m) = load(&path)?;
        if actual != id {
            return Err("Installed release manifest changed".into());
        }
        Ok((path, m))
    }
    fn verified_release(&self, id: &str) -> R<Manifest> {
        let (path, manifest) = self.release(id)?;
        verify(&path, None, &manifest)?;
        Ok(manifest)
    }

    // A damaged current version must not displace the only working rollback.
    // The files themselves stay in place, even when neither pointer is usable.
    fn rollback_target(&self, old: Active, activating: &str) -> Option<String> {
        for id in [Some(old.current), old.previous].into_iter().flatten() {
            if id == activating {
                continue;
            }
            match self.verified_release(&id) {
                Ok(_) => return Some(id),
                Err(e) => eprintln!("Cannot use release {id} for rollback: {e}"),
            }
        }
        None
    }

    fn save(&self, a: &Active) -> R<()> {
        atomic(
            &self.root.join("active.json"),
            &serde_json::to_vec_pretty(a)?,
        )?;
        Ok(())
    }
    fn install(&self, source: &Path, id: &str, manifest: &Manifest) -> R<()> {
        let _lease = self.lock()?;
        self.check_entries()?;
        let prev = if self.root.join("active.json").try_exists()? {
            Some(self.active()?)
        } else {
            None
        };
        let releases = self.root.join("releases");
        fs::create_dir_all(&releases)?;
        if dunce::canonicalize(&releases)? != releases {
            return Err("Redirected releases directory".into());
        }
        let dest = releases.join(id);
        if dest.exists() {
            self.verified_release(id)?;
        } else {
            let stage = tempfile::Builder::new()
                .prefix(".staging-")
                .tempdir_in(&releases)?;
            verify(source, Some(stage.path()), manifest)?;
            fs::copy(
                package::checked_file(source, "manifest.json")?,
                stage.path().join("manifest.json"),
            )?;
            if load(stage.path())?.0 != id {
                return Err("Package changed during staging".into());
            }
            fs::rename(stage.path(), &dest)?;
        }
        if prev.as_ref().is_some_and(|a| a.current == id) {
            return self.place_entries();
        }
        let previous = prev.and_then(|a| self.rollback_target(a, id));
        self.place_entries()?;
        self.save(&Active {
            current: id.into(),
            previous,
        })?;
        Ok(())
    }
    // Activation may create missing entries but must never replace a broken one.
    fn check_entries(&self) -> R<()> {
        // The command cannot sit beside Coevon.exe on a case-insensitive volume.
        let folder = self.root.join(ENTRY_DIR);
        if folder.try_exists()? && (!folder.is_dir() || dunce::canonicalize(&folder)? != folder) {
            return Err("Redirected command directory".into());
        }
        for name in ENTRIES {
            match fs::symlink_metadata(self.root.join(name)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e.into()),
                Ok(_) => checked_entry(&self.root, name)?,
            };
        }
        Ok(())
    }
    fn verify_entries(&self) -> R<()> {
        self.check_entries()?;
        // Pre-command installations have no bin directory, and the earliest
        // format-1 launcher was named "ArchMap Rust.exe". Never repair here.
        if self.root.join(ENTRY_DIR).try_exists()? {
            checked_entry(&self.root, ENTRIES[1])?;
            checked_entry(&self.root, ENTRIES[0])?;
        } else if self.root.join(ENTRIES[0]).try_exists()? {
            checked_entry(&self.root, ENTRIES[0])?;
        } else {
            checked_entry(&self.root, "ArchMap Rust.exe")?;
        }
        Ok(())
    }

    fn place_entries(&self) -> R<()> {
        // Staging may take time. Recheck both paths before creating either.
        self.check_entries()?;
        let folder = self.root.join(ENTRY_DIR);
        fs::create_dir_all(&folder)?;
        if dunce::canonicalize(&folder)? != folder {
            return Err("Redirected command directory".into());
        }
        for name in ENTRIES {
            let path = self.root.join(name);
            if !path.try_exists()? {
                copy_self(&path)?;
            }
            checked_entry(&self.root, name)?;
        }
        Ok(())
    }
    fn rollback(&self) -> R<()> {
        let _lease = self.lock()?;
        let a = self.active()?;
        let prior = a
            .previous
            .as_ref()
            .filter(|prior| *prior != &a.current)
            .ok_or("No previous release")?;
        self.verified_release(prior)?;
        let current = prior.clone();
        let previous = self.rollback_target(a, &current);
        self.place_entries()?;
        self.save(&Active { previous, current })
    }
    fn launch(&self, cli: bool, args: &[OsString]) -> R<ExitCode> {
        let mut cmd = self.command(cli, args)?;
        if cli {
            let exit = cmd.status()?.code().unwrap_or(1);
            return Ok(ExitCode::from(u8::try_from(exit).unwrap_or(1)));
        }
        cmd.spawn()?;
        Ok(ExitCode::SUCCESS)
    }
    /// The selected release's CLI or window, checked against its manifest, with the arguments and environment it gets.
    fn command(&self, cli: bool, args: &[OsString]) -> R<Command> {
        let (p, m) = self.release(&self.active()?.current)?;
        let modern = m.files.contains_key("coevon.exe");
        let parts: &[&str] = match (modern, cli) {
            (true, true) => &["coevon.exe"],
            (true, false) => &[
                "coevon-desktop.exe",
                "coevon-desktop.dll",
                "coevon-host.exe",
                "coevon.exe",
            ],
            (false, true) => &["archmap.exe"],
            (false, false) => &[
                "archmap-desktop.exe",
                "archmap-desktop.dll",
                "archmap-host.exe",
                "archmap.exe",
            ],
        };
        let path = package::checked_file(&p, parts[0])?;
        // Some early releases list only the launcher and CLI.
        for part in parts {
            let Some(expected) = m.files.get(*part) else {
                continue;
            };
            if &hash(&package::checked_file(&p, part)?)? != expected {
                return Err(format!("Executable checksum mismatch: {part}").into());
            }
        }
        let mut cmd = Command::new(path);
        cmd.args(args);
        if m.files.contains_key(CBM) {
            cmd.env("ARCHMAP_CBM", package::checked_file(&p, CBM)?);
        }
        if cli {
            if let Ok(entry) = checked_entry(&self.root, &format!("{ENTRY_DIR}/{ENTRY_NAME}")) {
                cmd.env(ENTRY_VAR, entry);
            }
        }
        Ok(cmd)
    }
}
fn run() -> R<ExitCode> {
    let exe = std::env::current_exe()?;
    // As the `coevon` command every argument belongs to the CLI, so none is parsed here.
    if let Some(root) = entry_root(&exe) {
        let install = Install::open(&root, false)?;
        let args: Vec<OsString> = std::env::args_os().skip(1).collect();
        leave_ctrl_c_to_the_cli();
        return install.launch(true, &args);
    }
    let args = Args::parse();
    let home = exe.parent().ok_or("Invalid manager location")?;
    let installed = home.join("archmap-rust.root").is_file();
    let root = match args.root {
        Some(p) => p,
        None if installed => home.to_owned(),
        None => {
            let base = PathBuf::from(
                std::env::var_os("LOCALAPPDATA").ok_or("Pass --root or set LOCALAPPDATA")?,
            );
            let old = base.join("Programs/ArchMap-Rust");
            let new = base.join("Programs/Coevon");
            if !new.exists() && old.join("archmap-rust.root").is_file() {
                old
            } else {
                new
            }
        }
    };
    match args.command {
        Some(Action::Install {
            package,
            expected_manifest_sha256,
        }) => {
            let folder = dunce::canonicalize(package.unwrap_or_else(|| home.join("payload")))?;
            let (id, m) = load(&folder)?;
            if expected_manifest_sha256.as_ref().is_some_and(|e| *e != id) {
                return Err("Unexpected package manifest checksum".into());
            }
            let i = Install::open(&root, true)?;
            i.install(&folder, &id, &m)?;
            i.keep_icon();
            println!("Installed {} ({id}) at {}", m.release, i.root.display());
        }
        Some(Action::Rollback) => {
            let i = Install::open(&root, false)?;
            i.rollback()?;
            i.keep_icon();
            println!("Active {}", i.active()?.current);
        }
        Some(Action::Verify) => {
            let i = Install::open(&root, false)?;
            let selected = i.active()?.current;
            let m = i.verified_release(&selected)?;
            i.verify_entries()?;
            if i.active()?.current != selected {
                return Err("Active release changed during verification".into());
            }
            println!("Verified {} ({} files)", m.release, m.files.len());
        }
        Some(Action::Status) => {
            let i = Install::open(&root, false)?;
            let a = i.active()?;
            let (_, m) = i.release(&a.current)?;
            println!(
                "{}",
                serde_json::json!({"release":m.release,"current":a.current,"previous":a.previous,"root":i.root})
            );
        }
        Some(Action::Launch { cli, args }) => {
            return Install::open(&root, false)?.launch(cli, &args)
        }
        None if installed => return Install::open(&root, false)?.launch(false, &[]),
        None => {
            Args::command().print_help()?;
            println!();
        }
    }
    Ok(ExitCode::SUCCESS)
}
fn main() -> ExitCode {
    run().unwrap_or_else(|e| {
        eprintln!("Coevon installer: {e}");
        ExitCode::FAILURE
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    /// A release folder with the files `load` requires, each holding its own name.
    fn release_package(dir: &Path) -> (String, Manifest) {
        let mut m = Manifest {
            format: 1,
            release: "test".into(),
            files: BTreeMap::new(),
        };
        for name in [
            "coevon.exe",
            "coevon-desktop.exe",
            "coevon-desktop.dll",
            "coevon-host.exe",
            "third-party/dependencies.json",
        ] {
            let file = dir.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, name).unwrap();
            m.files.insert(name.into(), hash(&file).unwrap());
        }
        fs::write(
            dir.join("manifest.json"),
            serde_json::to_vec_pretty(&m).unwrap(),
        )
        .unwrap();
        load(dir).unwrap()
    }

    #[test]
    fn a_duplicate_payload_key_is_not_silently_overwritten_before_validation() {
        let package = tempfile::tempdir().unwrap();
        let (_, manifest) = release_package(package.path());
        let path = package.path().join("manifest.json");
        let json = serde_json::to_string(&manifest).unwrap();
        // The escaped spelling decodes to the same key. A normal map
        // deserializer would keep only the later, valid digest.
        let duplicated = json.replacen(
            r#""files":{"#,
            r#""files":{"coevon\u002eexe":"invalid","#,
            1,
        );
        assert_ne!(duplicated, json);
        fs::write(path, duplicated).unwrap();
        assert!(load(package.path()).is_err());
    }

    #[test]
    fn a_payload_file_cannot_also_be_a_directory_or_the_manifest() {
        let package = tempfile::tempdir().unwrap();
        let (_, mut manifest) = release_package(package.path());
        for name in [
            "COEVON.exe/file",
            "THIRD-PARTY",
            "Manifest.JSON",
            "manifest.json/file",
        ] {
            manifest.files.insert(name.into(), "1".repeat(64));
            fs::write(
                package.path().join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            assert!(load(package.path()).is_err(), "{name}");
            manifest.files.remove(name);
        }
    }

    #[test]
    fn only_bin_coevon_in_an_installation_is_the_coevon_command() {
        let root = tempfile::tempdir().unwrap();
        fs::write(root.path().join("archmap-rust.root"), MARKER).unwrap();
        let r = root.path();
        assert_eq!(
            entry_root(&r.join("bin").join("coevon.exe")).as_deref(),
            Some(r)
        );
        assert_eq!(
            entry_root(&r.join("Bin").join("Coevon.EXE")).as_deref(),
            Some(r),
            "Windows names ignore case"
        );
        assert_eq!(entry_root(&r.join("Coevon.exe")), None, "the launcher");
        assert_eq!(entry_root(&r.join("bin").join("coevon-install.exe")), None);
        assert_eq!(
            entry_root(&r.join("releases").join("abc").join("coevon.exe")),
            None,
            "the release's own CLI"
        );
        let elsewhere = tempfile::tempdir().unwrap();
        assert_eq!(
            entry_root(&elsewhere.path().join("bin").join("coevon.exe")),
            None,
            "not an installation"
        );
    }

    #[test]
    fn empty_programs_cannot_be_accepted_even_with_a_matching_manifest() {
        let package = tempfile::tempdir().unwrap();
        let (_, mut manifest) = release_package(package.path());
        let path = package.path().join("manifest.json");
        let empty = package.path().join("empty.txt");
        fs::write(&empty, []).unwrap();
        manifest
            .files
            .insert("empty.txt".into(), hash(&empty).unwrap());
        fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        load(package.path()).unwrap();
        for name in [
            "coevon.exe",
            "coevon-host.exe",
            "coevon-desktop.exe",
            "coevon-desktop.dll",
        ] {
            let file = package.path().join(name);
            fs::write(&file, []).unwrap();
            let original = manifest
                .files
                .insert(name.into(), hash(&file).unwrap())
                .unwrap();
            fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
            assert!(load(package.path()).is_err(), "{name}");
            manifest.files.insert(name.into(), original);
            fs::write(&file, name).unwrap();
        }
    }

    #[test]
    fn a_broken_intermediate_release_does_not_evict_the_good_rollback() {
        let folder = tempfile::tempdir().unwrap();
        let install = Install::open(folder.path(), true).unwrap();
        let publish = |version: &str| {
            let package = tempfile::tempdir().unwrap();
            let (_, mut manifest) = release_package(package.path());
            manifest.release = version.into();
            fs::write(
                package.path().join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            let (id, m) = load(package.path()).unwrap();
            install.install(package.path(), &id, &m).unwrap();
            id
        };
        let first = publish("one");
        let second = publish("two");
        assert_eq!(install.active().unwrap().previous.as_ref(), Some(&first));
        let broken = install
            .root
            .join("releases")
            .join(&second)
            .join("coevon-host.exe");
        fs::write(&broken, b"damaged").unwrap();
        let third = publish("three");
        assert_eq!(install.active().unwrap().previous.as_ref(), Some(&first));
        assert_eq!(fs::read(&broken).unwrap(), b"damaged");
        install.rollback().unwrap();
        let active = install.active().unwrap();
        assert_eq!(active.current, first);
        assert_eq!(active.previous.as_ref(), Some(&third));
        install.rollback().unwrap();
        assert_eq!(install.active().unwrap().current, third);
    }

    #[test]
    fn only_activation_repairs_missing_entries_and_old_launchers_need_no_command() {
        let root = tempfile::tempdir().unwrap();
        let install = Install::open(root.path(), true).unwrap();
        let old = install.root.join("ArchMap Rust.exe");
        fs::write(&old, b"old launcher").unwrap();
        install.verify_entries().unwrap();
        assert!(!install.root.join(ENTRY_DIR).exists());
        install.place_entries().unwrap();
        for name in ENTRIES {
            let path = install.root.join(name);
            fs::remove_file(&path).unwrap();
            assert!(install.verify_entries().is_err(), "{name}");
            assert!(!path.exists());
            install.place_entries().unwrap();
            install.verify_entries().unwrap();
        }
        assert_eq!(fs::read(old).unwrap(), b"old launcher");
    }

    #[test]
    fn rollback_must_leave_the_active_release_alone_if_an_entry_is_broken() {
        let package = tempfile::tempdir().unwrap();
        let (first, mut m) = release_package(package.path());
        let root = tempfile::tempdir().unwrap();
        let install = Install::open(root.path(), true).unwrap();
        install.install(package.path(), &first, &m).unwrap();
        m.release = "next".into();
        fs::write(
            package.path().join("manifest.json"),
            serde_json::to_vec(&m).unwrap(),
        )
        .unwrap();
        let (next, m) = load(package.path()).unwrap();
        install.install(package.path(), &next, &m).unwrap();
        let active = install.root.join("active.json");
        let before = fs::read(&active).unwrap();
        for name in ["Coevon.exe", "bin/coevon.exe"] {
            let entry = install.root.join(name);
            let bytes = fs::read(&entry).unwrap();
            fs::write(&entry, []).unwrap();
            assert!(install.rollback().is_err(), "{name}");
            assert_eq!(fs::read(&active).unwrap(), before);
            assert!(fs::read(&entry).unwrap().is_empty());
            fs::remove_file(&entry).unwrap();
            fs::create_dir(&entry).unwrap();
            assert!(install.rollback().is_err(), "{name}");
            assert_eq!(fs::read(&active).unwrap(), before);
            fs::remove_dir(&entry).unwrap();
            fs::write(&entry, bytes).unwrap();
        }
        // Older installations did not necessarily include the command.
        fs::remove_file(install.root.join("bin/coevon.exe")).unwrap();
        install.rollback().unwrap();
        assert_eq!(install.active().unwrap().current, first);
        assert!(checked_entry(&install.root, "bin/coevon.exe").is_ok());
    }

    #[test]
    fn legacy_desktop_components_can_be_absent_but_not_declared_empty() {
        let package = tempfile::tempdir().unwrap();
        let (_, mut m) = release_package(package.path());
        m.files.retain(|k, _| !k.starts_with("coevon"));
        for name in ["archmap.exe", "archmap-desktop.exe"] {
            let file = package.path().join(name);
            fs::write(&file, name).unwrap();
            m.files.insert(name.into(), hash(&file).unwrap());
        }
        let manifest = package.path().join("manifest.json");
        fs::write(&manifest, serde_json::to_vec(&m).unwrap()).unwrap();
        load(package.path()).unwrap();
        for name in ["archmap-host.exe", "archmap-desktop.dll", CBM] {
            fs::create_dir_all(package.path().join(name).parent().unwrap()).unwrap();
            let file = package.path().join(name);
            fs::write(&file, []).unwrap();
            m.files.insert(name.into(), hash(&file).unwrap());
            fs::write(&manifest, serde_json::to_vec(&m).unwrap()).unwrap();
            assert!(load(package.path()).is_err(), "{name}");
            m.files.remove(name);
        }
    }

    #[test]
    fn current_packages_also_validate_the_legacy_launcher_copies() {
        let package = tempfile::tempdir().unwrap();
        let (_, mut manifest) = release_package(package.path());
        for name in [
            "archmap.exe",
            "archmap-desktop.exe",
            "ArchMap-Desktop.exe",
            "ARCHMAP.EXE",
        ] {
            let path = package.path().join(name);
            fs::write(&path, []).unwrap();
            manifest.files.insert(name.into(), hash(&path).unwrap());
            fs::write(
                package.path().join("manifest.json"),
                serde_json::to_vec(&manifest).unwrap(),
            )
            .unwrap();
            assert!(load(package.path()).is_err(), "{name}");
            manifest.files.remove(name);
        }
    }

    #[test]
    fn a_bad_command_does_not_leave_a_new_launcher_or_a_staged_release() {
        let package = tempfile::tempdir().unwrap();
        let (id, m) = release_package(package.path());
        let root = tempfile::tempdir().unwrap();
        let install = Install::open(root.path(), true).unwrap();
        fs::create_dir(install.root.join("bin")).unwrap();
        let bad = install.root.join("bin/coevon.exe");
        fs::write(&bad, []).unwrap();
        assert!(install.install(package.path(), &id, &m).is_err());
        assert!(!install.root.join("Coevon.exe").exists());
        assert!(!install.root.join("releases").join(id).exists());
        assert!(!install.root.join("active.json").exists());
        assert!(fs::read(&bad).unwrap().is_empty());
    }

    #[test]
    fn empty_entry_points_are_preserved_and_cannot_activate_a_release() {
        let package = tempfile::tempdir().unwrap();
        let (id, manifest) = release_package(package.path());
        for name in ["Coevon.exe", "bin/coevon.exe"] {
            let root = tempfile::tempdir().unwrap();
            let install = Install::open(root.path(), true).unwrap();
            let path = install.root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, []).unwrap();
            assert!(
                install.install(package.path(), &id, &manifest).is_err(),
                "{name}"
            );
            assert!(!install.root.join("active.json").exists());
            assert_eq!(fs::metadata(&path).unwrap().len(), 0);
        }
    }

    #[test]
    fn a_directory_at_either_entry_point_cannot_activate_a_release() {
        let package = tempfile::tempdir().unwrap();
        let (id, manifest) = release_package(package.path());
        for path in ["Coevon.exe", "bin/coevon.exe"] {
            let root = tempfile::tempdir().unwrap();
            let install = Install::open(root.path(), true).unwrap();
            fs::create_dir_all(install.root.join(path)).unwrap();
            assert!(install.install(package.path(), &id, &manifest).is_err());
            assert!(!install.root.join("active.json").exists());
            assert!(install.root.join(path).is_dir());
        }
    }

    #[test]
    fn install_places_the_coevon_command_which_runs_the_selected_cli() {
        let package = tempfile::tempdir().unwrap();
        let (id, m) = release_package(package.path());
        let root = tempfile::tempdir().unwrap();
        let install = Install::open(root.path(), true).unwrap();
        install.install(package.path(), &id, &m).unwrap();
        let entry = install.root.join("bin").join("coevon.exe");
        let own = fs::read(std::env::current_exe().unwrap()).unwrap();
        assert_eq!(fs::read(&entry).unwrap(), own);
        assert_eq!(fs::read(install.root.join("Coevon.exe")).unwrap(), own);
        assert_eq!(entry_root(&entry).as_ref(), Some(&install.root));

        let cmd = install.command(true, &["map".into(), ".".into()]).unwrap();
        assert_eq!(
            Path::new(cmd.get_program()),
            install.root.join("releases").join(&id).join("coevon.exe")
        );
        assert_eq!(cmd.get_args().collect::<Vec<_>>(), ["map", "."]);
        let entry_var = cmd
            .get_envs()
            .find(|(k, _)| *k == ENTRY_VAR)
            .and_then(|(_, v)| v);
        assert_eq!(entry_var.map(Path::new), Some(entry.as_path()));
        let window = install.command(false, &[]).unwrap();
        assert!(
            window.get_envs().all(|(k, _)| k != ENTRY_VAR),
            "the window starts as before"
        );

        // Installing again keeps an existing command, as it keeps the launcher.
        fs::write(&entry, b"kept").unwrap();
        install.install(package.path(), &id, &m).unwrap();
        assert_eq!(fs::read(&entry).unwrap(), b"kept");
        fs::remove_file(&entry).unwrap();
        assert!(
            install
                .command(true, &[])
                .unwrap()
                .get_envs()
                .all(|(k, _)| k != ENTRY_VAR),
            "no command, no entry path"
        );
    }

    #[test]
    fn the_shortcut_icon_follows_the_selected_release() {
        let root = tempfile::tempdir().unwrap();
        let release = tempfile::tempdir().unwrap();
        fs::create_dir_all(release.path().join("Assets")).unwrap();
        let ico = release.path().join(RELEASE_ICON);
        fs::write(&ico, b"icon one").unwrap();
        let mut m = Manifest {
            format: 1,
            release: "test".into(),
            files: BTreeMap::new(),
        };
        m.files.insert(RELEASE_ICON.into(), hash(&ico).unwrap());
        let shared = root.path().join(ICON);
        assert!(keep_icon(root.path(), release.path(), &m).unwrap());
        assert_eq!(fs::read(&shared).unwrap(), b"icon one");
        assert!(
            !keep_icon(root.path(), release.path(), &m).unwrap(),
            "already there"
        );
        fs::write(&ico, b"icon two").unwrap();
        assert!(
            keep_icon(root.path(), release.path(), &m).is_err(),
            "a file that isn't the release's own is not copied"
        );
        assert_eq!(fs::read(&shared).unwrap(), b"icon one");
        m.files.insert(RELEASE_ICON.into(), hash(&ico).unwrap());
        assert!(keep_icon(root.path(), release.path(), &m).unwrap());
        assert_eq!(fs::read(&shared).unwrap(), b"icon two");
        m.files.clear();
        assert!(
            !keep_icon(root.path(), release.path(), &m).unwrap(),
            "no icon, no change"
        );
        assert_eq!(fs::read(&shared).unwrap(), b"icon two");
    }
}
