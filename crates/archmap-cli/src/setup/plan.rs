//! Validate the whole edit set before writing. Recheck each original just
//! before replacement, and do not roll back over a concurrent user edit.
use archmap_infra::{activity, i18n::say, scope};
use std::{
    fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

const LIMIT: u64 = 4 * 1024 * 1024;
fn invalid() -> String {
    say("guide-editor-invalid", &[])
}
pub(super) fn conflict() -> String {
    say("guide-editor-conflict", &[])
}

fn check_path(path: &Path) -> Result<(), String> {
    if activity::resolved(path)? != path {
        return Err(invalid());
    }
    for part in path.ancestors() {
        if fs::symlink_metadata(part).is_ok_and(|m| scope::is_link(&m)) {
            return Err(invalid());
        }
    }
    Ok(())
}

/// Check the actual handle before writing. A hard link to a project file can have a perfectly ordinary local name.
pub(crate) fn open_append(path: &Path) -> Result<fs::File, String> {
    check_path(path)?;
    if fs::symlink_metadata(path).is_ok_and(|m| !m.is_file()) {
        return Err(invalid());
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .append(true)
        .open(path)
        .map_err(|e| e.to_string())?;
    if !file.metadata().is_ok_and(|m| m.is_file()) || !scope::single_link(&file).unwrap_or(false) {
        return Err(invalid());
    }
    Ok(file)
}

pub(crate) fn read(path: &Path) -> Result<Option<String>, String> {
    read_bytes(path)?
        .map(|bytes| {
            if bytes.contains(&0) {
                return Err(invalid());
            }
            String::from_utf8(bytes).map_err(|_| invalid())
        })
        .transpose()
}

pub(crate) fn read_bytes(path: &Path) -> Result<Option<Vec<u8>>, String> {
    read_up_to(path, LIMIT)
}

pub(crate) fn read_up_to(path: &Path, limit: u64) -> Result<Option<Vec<u8>>, String> {
    check_path(path)?;
    match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Ok(m) if m.is_file() && m.len() <= limit => {
            let f = fs::File::open(path).map_err(|_| invalid())?;
            if !scope::single_link(&f).map_err(|_| invalid())? {
                return Err(invalid());
            }
            let mut bytes = Vec::new();
            f.take(limit.saturating_add(1))
                .read_to_end(&mut bytes)
                .map_err(|_| invalid())?;
            if bytes.len() as u64 > limit {
                return Err(invalid());
            }
            Ok(Some(bytes))
        }
        _ => Err(invalid()),
    }
}

#[derive(Default)]
pub(super) struct Plan(Vec<Edit>);

pub(super) enum Rollback<'a> {
    Independent,
    /// Every later write depends on all earlier writes still being in place.
    Ordered,
    /// Once the new selection is active, restoring its old journals or hooks
    /// is only safe if we can first restore the previous selection.
    Selection(&'a Path),
}

struct Edit {
    path: PathBuf,
    old: Option<Vec<u8>>,
    new: Option<String>,
    /// A script that is run, not read.
    runs: bool,
}

impl Edit {
    fn new_bytes(&self) -> Option<&[u8]> {
        self.new.as_deref().map(str::as_bytes)
    }
}

impl Plan {
    /// An explicit limit reset retires the old logs even when a killed writer
    /// left invalid UTF-8. Keep all original bytes available for rollback.
    pub fn retire_log(&mut self, path: PathBuf) -> Result<(), String> {
        if self.0.iter().any(|edit| edit.path == path) {
            return Err(conflict());
        }
        if let Some(old) = read_bytes(&path)? {
            self.0.push(Edit {
                path,
                old: Some(old),
                new: None,
                runs: false,
            });
        }
        Ok(())
    }

    /// Changes a file. A second change to one file goes on from the first.
    pub fn change(
        &mut self,
        path: PathBuf,
        op: impl FnOnce(Option<&str>) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        self.edit(path, false, op)
    }

    /// Changes a script, which is made executable when it is new.
    pub fn script(
        &mut self,
        path: PathBuf,
        op: impl FnOnce(Option<&str>) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        self.edit(path, true, op)
    }

    fn edit(
        &mut self,
        path: PathBuf,
        runs: bool,
        op: impl FnOnce(Option<&str>) -> Result<Option<String>, String>,
    ) -> Result<(), String> {
        let earlier = self.0.iter().position(|e| e.path == path);
        let old = match earlier {
            Some(at) => self.0[at].new.clone(),
            None => read(&path)?,
        };
        let new = op(old.as_deref())?;
        if new.as_ref().is_some_and(|s| s.len() as u64 > LIMIT) {
            return Err(invalid());
        }
        match earlier {
            Some(at) if self.0[at].old.as_deref() == new.as_deref().map(str::as_bytes) => {
                self.0.remove(at);
            }
            Some(at) => self.0[at].new = new,
            None if old != new => self.0.push(Edit {
                path,
                old: old.map(String::into_bytes),
                new,
                runs,
            }),
            None => {}
        }
        Ok(())
    }

    /// What a file holds once the plan is applied.
    pub fn after(&self, path: &Path) -> Option<String> {
        match self.0.iter().find(|e| e.path == path) {
            Some(edit) => edit.new.clone(),
            None => read(path).ok().flatten(),
        }
    }

    pub fn paths(&self) -> Vec<&Path> {
        self.0.iter().map(|e| e.path.as_path()).collect()
    }

    pub fn apply(&self, verify: impl FnOnce() -> Result<(), String>) -> Result<(), String> {
        self.apply_checked(Rollback::Independent, |_| Ok(()), verify)
    }

    /// Some writes activate a decision made against more than the contents of
    /// the destination. Recheck its preconditions on every replacement attempt.
    pub fn apply_checked(
        &self,
        rollback: Rollback<'_>,
        ready: impl Fn(&Path) -> Result<(), String>,
        verify: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let mut done = 0;
        let result = (|| {
            for e in &self.0 {
                replace(&e.path, e.old.as_deref(), e.new_bytes(), e.runs, || {
                    ready(&e.path)
                })?;
                done += 1;
            }
            verify()
        })();
        if let Err(reason) = result {
            let mut failed = vec![];
            let mut retain = false;
            for e in self.0[..done].iter().rev() {
                // Never remove the provenance of a journal we could not undo,
                // or the journal of a permission we could not undo.
                if retain
                    || replace(&e.path, e.new_bytes(), e.old.as_deref(), e.runs, || Ok(())).is_err()
                {
                    failed.push(e.path.display().to_string());
                    retain |= match rollback {
                        Rollback::Ordered => true,
                        Rollback::Selection(path) => path == e.path,
                        Rollback::Independent => false,
                    };
                }
            }
            if !failed.is_empty() {
                let warning = say("guide-editor-rollback-incomplete", &[]);
                let detail = if reason == conflict() {
                    warning
                } else {
                    format!("{reason}\n{warning}")
                };
                return Err(format!("{detail} {}", failed.join(", ")));
            }
            return Err(reason);
        }
        Ok(())
    }
}

fn replace(
    path: &Path,
    before: Option<&[u8]>,
    after: Option<&[u8]>,
    runs: bool,
    ready: impl Fn() -> Result<(), String>,
) -> Result<(), String> {
    let io = |e: io::Error| e.to_string();
    if read_bytes(path)?.as_deref() != before {
        return Err(conflict());
    }
    let Some(bytes) = after else {
        ready()?;
        return fs::remove_file(path).map_err(io);
    };
    let dir = path.parent().ok_or_else(invalid)?;
    fs::create_dir_all(dir).map_err(io)?;
    if activity::resolved(dir)? != dir {
        return Err(invalid());
    }
    let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(io)?;
    temp.write_all(bytes).map_err(io)?;
    if before.is_some() {
        temp.as_file()
            .set_permissions(fs::metadata(path).map_err(io)?.permissions())
            .map_err(io)?;
    }
    #[cfg(unix)]
    if before.is_none() && runs {
        use std::os::unix::fs::PermissionsExt;
        temp.as_file()
            .set_permissions(fs::Permissions::from_mode(0o755))
            .map_err(io)?;
    }
    #[cfg(not(unix))]
    let _ = runs;
    temp.as_file().sync_all().map_err(io)?;
    if before.is_some() {
        return archmap_infra::map_edit::replace_checked(temp, path, || {
            ready()?;
            if read_bytes(path)?.as_deref() == before {
                Ok(())
            } else {
                Err(conflict())
            }
        });
    }
    ready()?;
    if read_bytes(path)?.is_some() {
        return Err(conflict());
    }
    temp.persist_noclobber(path).map_err(|e| io(e.error))?;
    Ok(())
}

#[test]
fn old_evidence_can_only_be_restored_under_the_old_selection() {
    for concurrent_edit in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(temp.path()).unwrap();
        let selection = root.join("selection.json");
        let log = root.join("blocked.jsonl");
        fs::write(&selection, "old").unwrap();
        let previous = b"previous log\n\x00\xff";
        fs::write(&log, previous).unwrap();
        let mut plan = Plan::default();
        assert!(plan.change(log.clone(), |_| Ok(None)).is_err());
        plan.retire_log(log.clone()).unwrap();
        plan.change(selection.clone(), |_| Ok(Some("new".into())))
            .unwrap();
        let result = plan.apply_checked(
            Rollback::Selection(&selection),
            |_| Ok(()),
            || {
                assert!(!log.exists());
                if concurrent_edit {
                    fs::write(&selection, "user change").unwrap();
                }
                Err(conflict())
            },
        );
        let problem = result.unwrap_err();
        if concurrent_edit {
            assert!(problem.contains(&say("guide-editor-rollback-incomplete", &[])));
            assert!(!problem.contains(&conflict()));
            assert_eq!(fs::read_to_string(selection).unwrap(), "user change");
            assert!(!log.exists());
        } else {
            assert_eq!(fs::read_to_string(selection).unwrap(), "old");
            assert_eq!(fs::read(log).unwrap(), previous);
        }
    }
}
