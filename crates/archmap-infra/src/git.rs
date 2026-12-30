use sha2::{Digest, Sha256};
use std::{
    io::{self, Read},
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
/// Machine-facing Git operations never need an interactive console.
pub fn command() -> Command {
    let mut cmd = Command::new("git");
    cmd.stdin(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        // A checkout can fit while a tracked file under it exceeds MAX_PATH.
        // Apply this only to the Git process; never change a user's Git settings.
        cmd.creation_flags(CREATE_NO_WINDOW)
            .args(["-c", "core.longpaths=true"]);
    }
    cmd
}
pub fn run(repo: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let out = command()
        .arg("-C")
        .arg(repo)
        .args(args)
        .output()
        .map_err(|e| format!("git: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git {}: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(out.stdout)
}
pub fn text(repo: &Path, args: &[&str]) -> Result<String, String> {
    Ok(String::from_utf8(run(repo, args)?)
        .map_err(|e| e.to_string())?
        .trim_end_matches(['\r', '\n'])
        .into())
}
/// Machine checks include every pending path, even when .gitmodules or
/// personal display settings hide changes. Renames yield two literal paths.
pub fn porcelain_status(repo: &Path) -> Result<Vec<u8>, String> {
    run(
        repo,
        &[
            "--no-optional-locks",
            "status",
            "--porcelain=v1",
            "--no-renames",
            "--ignore-submodules=none",
            "--untracked-files=all",
            "-z",
        ],
    )
}
pub fn is_clean(repo: &Path) -> Result<bool, String> {
    porcelain_status(repo).map(|paths| paths.is_empty())
}
/// A pending Git operation may have an unchanged tree and index. Its state
/// lives in the current checkout's Git directory, including for linked worktrees.
pub fn ensure_idle(repo: &Path) -> Result<(), String> {
    let dir = PathBuf::from(text(repo, &["rev-parse", "--absolute-git-dir"])?);
    for state in [
        "MERGE_HEAD",
        "CHERRY_PICK_HEAD",
        "REVERT_HEAD",
        "rebase-apply",
        "rebase-merge",
        "sequencer",
        "BISECT_START",
    ] {
        if dir.join(state).try_exists().map_err(|e| e.to_string())? {
            return Err(crate::i18n::say(
                "worktree-git-operation-in-progress",
                &[("state", &state)],
            ));
        }
    }
    Ok(())
}
/// A clean status says nothing about ignored files. Let Git check for
/// collisions while updating the checkout, including files created since
/// confirmation. Local merge preferences must not stash or squash the update.
pub fn fast_forward(repo: &Path, tip: &str) -> Result<(), String> {
    ensure_idle(repo)?;
    run(
        repo,
        &[
            "merge",
            "--ff-only",
            "--no-squash",
            "--no-autostash",
            "--no-overwrite-ignore",
            "--quiet",
            "--",
            tip,
        ],
    )?;
    Ok(())
}
/// The enclosing checkout of a canonical directory, or the directory itself outside Git.
pub fn checkout_root(dir: &Path) -> Result<PathBuf, String> {
    match text(dir, &["rev-parse", "--show-toplevel"]) {
        Ok(path) => dunce::canonicalize(path).map_err(|e| format!("WORKSPACE_MISMATCH: {e}")),
        Err(_) if enclosing_checkout(dir).is_some() => {
            Err("WORKSPACE_MISMATCH: Git checkout cannot be inspected".into())
        }
        Err(_) => Ok(dir.to_owned()),
    }
}

/// A cheap hint for opt-in discovery and storage boundaries, including packages
/// in linked worktrees (where .git is a file). Git remains authoritative for operations.
pub fn enclosing_checkout(dir: &Path) -> Option<&Path> {
    dir.ancestors().find(|d| d.join(".git").exists())
}
pub fn digest_file(path: &Path) -> Result<String, String> {
    digest_file_until(path, || false)
}

/// Stop between chunks of a large file. Only a complete read can yield a digest.
pub(crate) fn digest_file_until(
    path: &Path,
    mut cancelled: impl FnMut() -> bool,
) -> Result<String, String> {
    const CHUNK: u64 = 256 * 1024;
    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    loop {
        let n = io::copy(&mut f.by_ref().take(CHUNK), &mut h).map_err(|e| e.to_string())?;
        if cancelled() {
            return Err("CANCELLED".into());
        }
        if n < CHUNK {
            return Ok(format!("sha256:{:x}", h.finalize()));
        }
    }
}

#[test]
fn a_cancelled_file_read_never_yields_a_partial_digest() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("large");
    for len in [0, 256 * 1024, 512 * 1024 + 11] {
        let data = vec![42; len];
        std::fs::write(&file, &data).unwrap();
        assert_eq!(
            digest_file(&file).unwrap(),
            format!("sha256:{:x}", Sha256::digest(&data))
        );
    }
    let mut checks = 0;
    let result = digest_file_until(&file, || {
        checks += 1;
        checks == 2
    });
    assert_eq!(result.unwrap_err(), "CANCELLED");
    assert_eq!(checks, 2);
}
/// The owner-execute bit Git tracks on Unix, including before staging.
pub fn executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o100 != 0
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        false
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    pub repo: PathBuf,
    pub head: String,
    pub fingerprint: String,
}
impl Identity {
    /// Includes tracked deletions, nonignored untracked files, content, mode and staged entries.
    pub fn capture(repo: &Path) -> Result<Self, String> {
        let repo = dunce::canonicalize(repo).map_err(|e| e.to_string())?;
        let top = dunce::canonicalize(text(&repo, &["rev-parse", "--show-toplevel"])?)
            .map_err(|e| e.to_string())?;
        if top != repo {
            return Err("WORKSPACE_MISMATCH: expected Git checkout root".into());
        }
        let head = text(&repo, &["rev-parse", "--verify", "HEAD"])?;
        let mut hash = Sha256::new();
        let frame = |h: &mut Sha256, data: &[u8]| {
            h.update((data.len() as u64).to_be_bytes());
            h.update(data)
        };
        frame(&mut hash, &run(&repo, &["ls-files", "--stage", "-z"])?);
        let listing = run(
            &repo,
            &[
                "ls-files",
                "--cached",
                "--others",
                "--exclude-standard",
                "-z",
            ],
        )?;
        let mut names: Vec<_> = listing
            .split(|b| *b == 0)
            .filter(|n| !n.is_empty())
            .collect();
        names.sort_unstable();
        names.dedup();
        for name in names {
            let rel = std::str::from_utf8(name).map_err(|_| "non UTF-8 path")?;
            frame(&mut hash, name);
            let path = repo.join(rel);
            match std::fs::symlink_metadata(&path) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => frame(&mut hash, b"deleted"),
                Err(e) => return Err(e.to_string()),
                Ok(md) if md.file_type().is_symlink() => {
                    frame(&mut hash, b"link");
                    frame(
                        &mut hash,
                        std::fs::read_link(path)
                            .map_err(|e| e.to_string())?
                            .as_os_str()
                            .as_encoded_bytes(),
                    )
                }
                Ok(md) if md.is_file() => {
                    if !dunce::canonicalize(&path)
                        .map_err(|e| e.to_string())?
                        .starts_with(&repo)
                    {
                        return Err("WORKSPACE_MISMATCH: path escaped checkout".into());
                    }
                    // Git tracks owner-execute on Unix. An unstaged chmod must
                    // invalidate a review even when all bytes are identical.
                    frame(
                        &mut hash,
                        if executable(&md) {
                            b"executable"
                        } else {
                            b"file"
                        },
                    );
                    let mut f = std::fs::File::open(path).map_err(|e| e.to_string())?;
                    let mut contents = Sha256::new();
                    let mut buf = [0; 32768];
                    loop {
                        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
                        if n == 0 {
                            break;
                        }
                        contents.update(&buf[..n]);
                    }
                    frame(&mut hash, &contents.finalize());
                }
                Ok(_) => return Err(format!("UNSUPPORTED: non-file entry {rel}")),
            }
        }
        Ok(Self {
            repo,
            head,
            fingerprint: format!("sha256:{:x}", hash.finalize()),
        })
    }
}

#[cfg(all(test, unix))]
#[test]
fn unstaged_executable_bit_is_part_of_the_snapshot() {
    use std::os::unix::fs::PermissionsExt;
    let temp = tempfile::tempdir().unwrap();
    let repo = temp.path();
    run(repo, &["init", "-q"]).unwrap();
    let path = repo.join("run.sh");
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    run(repo, &["add", "run.sh"]).unwrap();
    run(
        repo,
        &[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ],
    )
    .unwrap();
    let before = Identity::capture(repo).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_ne!(before, Identity::capture(repo).unwrap());
}
