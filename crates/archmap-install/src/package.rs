use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
};

pub type R<T> = Result<T, Box<dyn std::error::Error>>;
pub fn hash(path: &Path) -> R<String> {
    let mut h = Sha256::new();
    io::copy(&mut fs::File::open(path)?, &mut h)?;
    Ok(format!("{:x}", h.finalize()))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub format: u32,
    pub release: String,
    #[serde(deserialize_with = "read_files")]
    pub files: BTreeMap<String, String>,
}

// The default map deserializer replaces an earlier entry with the same
// decoded name before load() has a chance to validate either one.
fn read_files<'de, D: serde::Deserializer<'de>>(
    input: D,
) -> Result<BTreeMap<String, String>, D::Error> {
    struct Files;
    impl<'de> serde::de::Visitor<'de> for Files {
        type Value = BTreeMap<String, String>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a release file list with unique paths")
        }

        fn visit_map<M: serde::de::MapAccess<'de>>(
            self,
            mut map: M,
        ) -> Result<Self::Value, M::Error> {
            let mut files = BTreeMap::new();
            while let Some((path, digest)) = map.next_entry::<String, String>()? {
                if files.insert(path, digest).is_some() {
                    return Err(serde::de::Error::custom("Duplicate release path"));
                }
            }
            Ok(files)
        }
    }
    input.deserialize_map(Files)
}

pub fn valid_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|c| c.is_ascii_digit() || matches!(c, b'a'..=b'f'))
}

pub fn relative(name: &str) -> bool {
    !name.is_empty()
        && name.split('/').all(|s| {
            let stem = s
                .split('.')
                .next()
                .unwrap_or_default()
                .trim_end()
                .to_ascii_uppercase();
            !s.is_empty()
                && s != "."
                && s != ".."
                && !s.ends_with([' ', '.'])
                && !s.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
                && !s.chars().any(char::is_control)
                && !matches!(
                    stem.as_str(),
                    "CON" | "PRN" | "AUX" | "NUL" | "CLOCK$" | "CONIN$" | "CONOUT$"
                )
                && !stem
                    .strip_prefix("COM")
                    .or_else(|| stem.strip_prefix("LPT"))
                    .is_some_and(|n| {
                        matches!(n.as_bytes(), [b'0'..=b'9']) || matches!(n, "¹" | "²" | "³")
                    })
        })
}

#[test]
fn package_paths_exclude_device_aliases_in_every_component() {
    for name in [
        "bin/NUL .txt",
        "com¹.exe",
        "x/LPT²/file",
        "cOm³.cfg",
        "aux .a.b",
    ] {
        assert!(!relative(name), "{name}");
    }
    for name in ["bin/COM10.txt", "com¹-extra.exe", "x/my lpt².doc"] {
        assert!(relative(name), "{name}");
    }
}

pub fn load(folder: &Path) -> R<(String, Manifest)> {
    let file = checked_file(folder, "manifest.json")?;
    let mut bytes = vec![];
    fs::File::open(file)?
        .take(8 * 1024 * 1024 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > 8 * 1024 * 1024 {
        return Err("Release manifest exceeds 8 MiB".into());
    }
    let m: Manifest = serde_json::from_slice(&bytes)?;
    if m.format != 1
        || m.release.trim().is_empty()
        || m.release.len() > 120
        || m.release.chars().any(char::is_control)
        || m.files.is_empty()
    {
        return Err("Unsupported release manifest".into());
    }
    // The manifest is copied separately. Validate the entire destination
    // layout before staging any files, independent of the host filesystem.
    let mut names = BTreeSet::from(["manifest.json".to_owned()]);
    for (name, digest) in &m.files {
        if !relative(name) || !valid_digest(digest) || !names.insert(name.to_lowercase()) {
            return Err(format!("Invalid release entry {name:?}").into());
        }
    }
    for name in &names {
        if name
            .match_indices('/')
            .any(|(i, _)| names.contains(&name[..i]))
        {
            return Err(format!("Conflicting release path {name:?}").into());
        }
    }
    const MODERN: &[&str] = &[
        "coevon.exe",
        "coevon-desktop.exe",
        "coevon-desktop.dll",
        "coevon-host.exe",
    ];
    const LEGACY: &[&str] = &["archmap.exe", "archmap-desktop.exe"];
    let programs = if m
        .files
        .keys()
        .any(|key| key.starts_with("coevon-") || key == "coevon.exe")
    {
        MODERN
    } else {
        LEGACY
    };
    // An empty program can match its declared checksum but cannot launch.
    // Non-program assets, including intentionally empty files, are allowed.
    let empty = format!("{:x}", Sha256::digest([]));
    // Format-1 launchers may still start the compatibility copies bundled
    // with current releases. Validate every program the payload declares.
    for (name, digest) in &m.files {
        if digest == &empty
            && MODERN
                .iter()
                .chain(LEGACY)
                .copied()
                .chain(["archmap-host.exe", "archmap-desktop.dll", super::CBM])
                .any(|program| name.eq_ignore_ascii_case(program))
        {
            return Err(format!("Empty release program {name}").into());
        }
    }
    for required in programs
        .iter()
        .copied()
        .chain(["third-party/dependencies.json"])
    {
        if !m.files.contains_key(required) {
            return Err(format!("Missing required release asset {required}").into());
        }
    }
    Ok((format!("{:x}", Sha256::digest(&bytes)), m))
}

pub fn checked_file(folder: &Path, relative: &str) -> R<PathBuf> {
    if !self::relative(relative) {
        return Err("Invalid package path".into());
    }
    let mut current = folder.to_owned();
    for part in Path::new(relative).components() {
        current.push(part);
        let info = fs::symlink_metadata(&current)?;
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if info.file_attributes() & 0x400 != 0 {
                return Err(format!("Unexpected reparse point: {relative}").into());
            }
        }
        if info.file_type().is_symlink() {
            return Err(format!("Unexpected package link: {relative}").into());
        }
    }
    if !current.is_file() {
        return Err(format!("Expected regular package file: {relative}").into());
    }
    Ok(current)
}

pub fn verify(folder: &Path, copy: Option<&Path>, manifest: &Manifest) -> R<()> {
    for (key, digest) in &manifest.files {
        let p = checked_file(folder, key)?;
        let actual = if let Some(to) = copy {
            let target = to.join(key);
            fs::create_dir_all(target.parent().unwrap())?;
            fs::copy(&p, &target)?;
            hash(&target)?
        } else {
            hash(&p)?
        };
        if &actual != digest {
            return Err(format!("Checksum mismatch: {key}").into());
        }
    }
    Ok(())
}
