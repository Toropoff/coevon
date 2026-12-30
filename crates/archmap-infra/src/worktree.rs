//! Isolated Git workspaces. Creating one never stages, commits or stashes the original.
mod external;
use crate::git::{self, Identity};
use crate::i18n::say;
pub use external::{ExternalMap, ExternalRestore, EXTERNAL_MAP};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

pub fn clean(repo: &Path) -> Result<(), String> {
    if !git::is_clean(repo)? {
        return Err(say("worktree-dispatch-needs-clean-git", &[]));
    }
    git::ensure_idle(repo)
}
/// A disposable checkout starting at an exact host-selected commit.
pub fn detached(repo: &Path, directory: &Path, start: &str) -> Result<(), String> {
    add_checkout(repo, directory, start, None, &[])
}

/// A revert preview must not run project hooks, including during checkout.
pub fn detached_preview(repo: &Path, directory: &Path, start: &str) -> Result<(), String> {
    add_checkout(
        repo,
        directory,
        start,
        None,
        &["-c", "core.hooksPath=/dev/null"],
    )
}

fn add_checkout(
    repo: &Path,
    directory: &Path,
    start: &str,
    branch: Option<&str>,
    settings: &[&str],
) -> Result<(), String> {
    let path = directory.to_str().ok_or("non UTF-8 worktree")?;
    // Git for Windows can reject the absolute GIT_DIR passed to the child
    // checkout well before MAX_PATH, even with longpaths enabled. In long
    // directories let Git discover .git from inside the registered worktree.
    let separate = cfg!(windows) && path.len() >= 200;
    #[cfg(windows)]
    if separate {
        use std::os::windows::ffi::OsStrExt;
        // Git still has to discover the .git file before reading the index.
        // Reject an unreadable root before creating a branch or registration.
        if directory.join(".git").as_os_str().encode_wide().count()
            >= windows_sys::Win32::Foundation::MAX_PATH as usize
        {
            return Err(say("worktree-git-path-too-long", &[]));
        }
    }
    let mut args = settings.to_vec();
    args.extend(["worktree", "add"]);
    if separate {
        args.push("--no-checkout");
    }
    if let Some(name) = branch {
        args.extend(["-b", name]);
    } else {
        args.push("--detach");
    }
    args.extend(["--", path, start]);
    git::run(repo, &args)?;
    if separate {
        // Never populate a parent checkout if the new directory vanished.
        if !directory.join(".git").is_file()
            || git::checkout_root(directory)? != directory
            || git::text(directory, &["rev-parse", "--verify", "HEAD"])? != start
        {
            return Err("WORKSPACE_MISMATCH".into());
        }
        let mut checkout = settings.to_vec();
        checkout.extend([
            "checkout",
            "--no-overwrite-ignore",
            "--no-guess",
            "--no-recurse-submodules",
        ]);
        if let Some(name) = branch {
            checkout.push(name);
        } else {
            checkout.extend(["--detach", "HEAD"]);
        }
        checkout.push("--");
        git::run(directory, &checkout)?;
    }
    Ok(())
}
pub fn release_detached(repo: &Path, directory: &Path) -> Result<(), String> {
    git::run(
        repo,
        &[
            "worktree",
            "remove",
            "--force",
            "--",
            directory.to_str().ok_or("non UTF-8 worktree")?,
        ],
    )?;
    Ok(())
}

/// Stable within a checkout even when a moved file has been completely rewritten.
pub fn file_identity(path: &Path) -> std::io::Result<Option<[u64; 2]>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => m,
        Ok(_) => return Ok(None),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };
    #[cfg(windows)]
    {
        if crate::scope::is_link(&metadata) {
            return Ok(None);
        }
        crate::scope::handle_identity(&fs::File::open(path)?)
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok((metadata.ino() != 0).then_some([metadata.dev(), metadata.ino()]))
    }
}
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Worktree {
    pub main: PathBuf,
    pub original_map: PathBuf,
    pub repo: PathBuf,
    pub map: PathBuf,
    pub base: String,
    pub branch: String,
    pub target: String,
}
impl Worktree {
    pub fn create(repo: &Path, map: &Path, storage: &Path) -> Result<Self, String> {
        let repo = dunce::canonicalize(repo).map_err(|e| e.to_string())?;
        let top = dunce::canonicalize(git::text(&repo, &["rev-parse", "--show-toplevel"])?)
            .map_err(|e| e.to_string())?;
        if top != repo {
            return Err(say("worktree-needs-root-folder-git", &[]));
        }
        clean(&repo)?;
        let target = git::text(&repo, &["symbolic-ref", "--short", "HEAD"])?;
        let base = git::text(&repo, &["rev-parse", "HEAD"])?;
        let original_map = dunce::canonicalize(map).map_err(|e| e.to_string())?;
        let inside = original_map.strip_prefix(&repo).ok();
        if let Some(rel) = inside {
            let spec = format!(
                "{}:{}",
                base,
                rel.to_str().ok_or("non UTF-8 map")?.replace('\\', "/")
            );
            if git::text(&repo, &["cat-file", "-t", &spec])? != "blob" {
                return Err(say("worktree-map-isn-t-committed", &[]));
            }
        }
        // Storage must exist and be outside the original checkout, including directory junction aliases.
        let parent = dunce::canonicalize(storage).map_err(|e| e.to_string())?;
        if parent.starts_with(&repo) {
            return Err(say("worktree-task-folder-must-be", &[]));
        }
        let folder = tempfile::Builder::new()
            .prefix("run-")
            .tempdir_in(&parent)
            .map_err(|e| e.to_string())?
            .keep();
        let id = folder
            .file_name()
            .and_then(|v| v.to_str())
            .ok_or(say("mod-not-valid-task-folder", &[]))?;
        let work = folder.join("work");
        let branch = format!("archmap/{id}");
        add_checkout(&repo, &work, &base, Some(&branch), &[]).inspect_err(|_| {
            // Only remove the empty directory we just reserved. A populated or
            // registered checkout, including changes by a hook, must survive.
            let _ = fs::remove_dir(&folder);
        })?;
        let task_map = match inside {
            Some(rel) => work.join(rel),
            None => {
                let f = folder.join("map").join(
                    original_map
                        .file_name()
                        .ok_or(say("worktree-map-path-has-no", &[]))?,
                );
                fs::create_dir(f.parent().unwrap())
                    .and_then(|_| fs::copy(&original_map, &f))
                    .map_err(|e| e.to_string())?;
                f
            }
        };
        let task = Self {
            main: repo,
            original_map,
            map: task_map,
            repo: work,
            base,
            branch,
            target,
        };
        let metadata = serde_json::to_vec_pretty(&task).map_err(|e| e.to_string())?;
        fs::write(folder.join("v31-worktree.json"), metadata).map_err(|e| e.to_string())?;
        clean(&task.main)?;
        if git::text(&task.main, &["symbolic-ref", "--short", "HEAD"])? != task.target
            || git::text(&task.main, &["rev-parse", "HEAD"])? != task.base
        {
            return Err(say(
                "worktree-original-branch-changed-during",
                &[("folder", &folder.display())],
            ));
        }
        Ok(task)
    }
    /// Returns both ends of renames, staged and unstaged files, and untracked paths.
    pub fn changed_files(&self) -> Result<BTreeSet<String>, String> {
        self.changed_since(Some(&self.base))
    }
    // With no tree, compare the working files to the index.
    fn changed_since(&self, tree: Option<&str>) -> Result<BTreeSet<String>, String> {
        let mut args = vec![
            "--no-optional-locks",
            "diff",
            "--ignore-submodules=none",
            "--no-renames",
            "--no-ext-diff",
            "--no-textconv",
            "--name-only",
            "-z",
        ];
        args.extend(tree);
        args.push("--");
        let changed = git::run(&self.repo, &args)?;
        let added = git::run(
            &self.repo,
            &["ls-files", "--others", "--exclude-standard", "-z"],
        )?;
        let files = changed
            .split(|b| *b == 0)
            .chain(added.split(|b| *b == 0))
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).map_err(|e| e.to_string()))
            .collect::<Result<BTreeSet<_>, _>>()?;
        // EXTERNAL_MAP can authorize only the separate map copy. Never pass
        // a colliding Git path to a review, or to git add as a reviewed file.
        if !self.map.starts_with(&self.repo)
            && (files.contains(EXTERNAL_MAP) || self.staged_external_name()?)
        {
            return Err(say("worktree-external-name-collision", &[]));
        }
        Ok(files)
    }
    // A staged change can be invisible to either diff above. In particular,
    // restoring the working bytes cancels a staged edit in the net diff.
    fn staged_external_name(&self) -> Result<bool, String> {
        let paths = git::run(
            &self.repo,
            &[
                "--no-optional-locks",
                "diff",
                "--ignore-submodules=none",
                "--cached",
                "--no-renames",
                "--no-ext-diff",
                "--no-textconv",
                "--name-only",
                "-z",
                &self.base,
                "--",
                EXTERNAL_MAP,
            ],
        )?;
        // A pathspec also matches children of a directory with this name.
        Ok(paths
            .split(|b| *b == 0)
            .any(|p| p == EXTERNAL_MAP.as_bytes()))
    }

    pub fn snapshot(&self) -> Result<String, String> {
        self.snapshot_with_head().map(|(snapshot, _)| snapshot)
    }

    /// A caller checking history must use the same tip as the reviewed bytes.
    pub fn snapshot_with_head(&self) -> Result<(String, String), String> {
        use sha2::{Digest, Sha256};
        let id = Identity::capture(&self.repo)?;
        let map = git::digest_file(&self.map)?;
        let snapshot = format!(
            "{:x}",
            Sha256::digest(format!("{}\0{}\0{}", id.head, id.fingerprint, map))
        );
        Ok((snapshot, id.head))
    }
    fn scratch(&self) -> Result<tempfile::TempDir, String> {
        tempfile::tempdir_in(
            self.repo
                .parent()
                .ok_or(say("integration-task-folder-missing", &[]))?,
        )
        .map_err(|e| e.to_string())
    }

    /// Stage only reviewed files which still differ from the index. A deletion
    /// already staged by the author no longer matches any Git pathspec.
    pub fn stage_reviewed(&self, reviewed: &BTreeSet<String>) -> Result<(), String> {
        let pending = self.changed_since(None)?;
        if !pending.is_subset(reviewed) {
            return Err(say("integration-files-changed-after-staging", &[]));
        }
        if pending.is_empty() {
            return Ok(());
        }
        // A file-backed list handles literal path names and large deliveries on Windows.
        let directory = self.scratch()?;
        let pathspec = directory.path().join("paths");
        let paths = pending
            .iter()
            .flat_map(|name| name.as_bytes().iter().copied().chain([0]))
            .collect::<Vec<u8>>();
        fs::write(&pathspec, paths).map_err(|e| e.to_string())?;
        git::run(
            &self.repo,
            &[
                "--literal-pathspecs",
                "add",
                "--all",
                "--pathspec-file-nul",
                &format!(
                    "--pathspec-from-file={}",
                    pathspec
                        .to_str()
                        .ok_or(say("worktree-task-folder-path-isn", &[]))?
                ),
            ],
        )?;
        Ok(())
    }

    /// Materialize Git objects with a disposable index in the task directory.
    /// The original and worktree indexes, commits, branches and refs remain untouched.
    pub fn tree_object(&self) -> Result<String, String> {
        // Start from the worktree's index, including forced additions and mode
        // changes that cannot be inferred from the files on disk. Git replaces
        // the index atomically. Copy one open handle and preserve its timestamp
        // so Git still rechecks files written in the same timestamp interval.
        let private = self.scratch()?;
        let index = private.path().join("index");
        let source = git::text(
            &self.repo,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?;
        let copy = || -> std::io::Result<()> {
            let mut input = fs::File::open(source)?;
            let modified = input.metadata()?.modified()?;
            let mut output = fs::File::create_new(&index)?;
            std::io::copy(&mut input, &mut output)?;
            output.set_modified(modified)
        };
        copy().map_err(|e| e.to_string())?;
        let run = |args: &[&str]| -> Result<String, String> {
            let out = git::command()
                .arg("-C")
                .arg(&self.repo)
                .args(args)
                .env("GIT_INDEX_FILE", &index)
                .stdin(std::process::Stdio::null())
                .output()
                .map_err(|e| e.to_string())?;
            if !out.status.success() {
                return Err(say(
                    "worktree-git-snapshot-failed",
                    &[("from_utf8_lossy", &String::from_utf8_lossy(&out.stderr))],
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).trim().into())
        };
        // The private index represents the entire visible checkout. Only
        // stage_reviewed may update the real index and is restricted to its list.
        run(&["add", "--all", "--"])?;
        run(&["write-tree"])
    }
    /// Always perform a bounded read and signal truncation. Never execute diff/textconv helpers.
    pub fn diff(&self, limit: usize) -> Result<(Vec<u8>, bool), String> {
        let working = self.tree_object()?;
        self.diff_trees(&self.base, &working, limit)
    }
    pub fn diff_trees(
        &self,
        before: &str,
        after: &str,
        limit: usize,
    ) -> Result<(Vec<u8>, bool), String> {
        self.diff_scope(before, after, None, limit)
    }
    fn diff_command(&self, before: &str, after: &str) -> Result<std::process::Command, String> {
        if [before, after]
            .iter()
            .any(|s| !matches!(s.len(), 40 | 64) || !s.bytes().all(|b| b.is_ascii_hexdigit()))
        {
            return Err(say("worktree-not-valid-git-object", &[]));
        }
        let mut command = git::command();
        command
            .arg("-C")
            .arg(&self.repo)
            .args([
                "--literal-pathspecs",
                "diff",
                "--ignore-submodules=none",
                "--submodule=short",
                "--no-ext-diff",
                "--no-textconv",
                "--find-renames",
                before,
                after,
                "--",
            ])
            .stderr(std::process::Stdio::null());
        Ok(command)
    }
    /// Stream the same diff as the preview, without its byte limit, straight
    /// to a caller-created file. No unbounded output crosses the UI transport.
    pub fn write_diff(&self, output: &fs::File) -> Result<(), String> {
        let tree = self.tree_object()?;
        let out = output.try_clone().map_err(|e| e.to_string())?;
        let status = self
            .diff_command(&self.base, &tree)?
            .stdout(out)
            .status()
            .map_err(|e| e.to_string())?;
        if !status.success() {
            return Err("git diff failed".into());
        }
        Ok(())
    }
    pub fn diff_scope(
        &self,
        before: &str,
        after: &str,
        files: Option<&BTreeSet<String>>,
        limit: usize,
    ) -> Result<(Vec<u8>, bool), String> {
        use std::io::Read;
        if files.is_some_and(|names| names.is_empty()) {
            return Ok((Vec::new(), false));
        }
        let mut child = self
            .diff_command(before, after)?
            .args(files.into_iter().flatten())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| e.to_string())?;
        let mut buf = vec![];
        let count = child
            .stdout
            .take()
            .ok_or("missing diff pipe")?
            .take(limit.saturating_add(1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        if count > limit {
            let _ = child.kill();
            let _ = child.wait();
            buf.truncate(limit);
            return Ok((buf, true));
        }
        if !child.wait().map_err(|e| e.to_string())?.success() {
            return Err("git diff failed".into());
        }
        Ok((buf, false))
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    fn fixture(temp: &tempfile::TempDir) -> (PathBuf, PathBuf, PathBuf) {
        let repo = temp.path().join("repo");
        let store = temp.path().join("tasks");
        fs::create_dir(&store).unwrap();
        fs::create_dir(&repo).unwrap();
        git::run(&repo, &["init", "-q", "-b", "feature"]).unwrap();
        let map = repo.join("map.json");
        fs::write(&map, "{}").unwrap();
        git::run(&repo, &["add", "map.json"]).unwrap();
        git::run(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qm",
                "baseline",
            ],
        )
        .unwrap();
        (repo, map, store)
    }

    #[test]
    #[cfg(windows)]
    fn deep_checkouts_populate_the_right_branch_and_preview_keeps_hooks_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let store = dunce::canonicalize(store).unwrap();
        let pad = 220usize.saturating_sub(store.as_os_str().len());
        let deep = store.join("s".repeat(pad));
        fs::create_dir(&deep).unwrap();
        let name = "nested/this-file-is-longer-than-the-Windows-path-limit-in-the-copy.txt";
        fs::create_dir(repo.join("nested")).unwrap();
        fs::write(repo.join(name), "present").unwrap();
        git::run(&repo, &["config", "core.longpaths", "false"]).unwrap();
        git::run(&repo, &["add", name]).unwrap();
        git::run(
            &repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=t@example.invalid",
                "commit",
                "-qm",
                "nested",
            ],
        )
        .unwrap();
        let base = git::text(&repo, &["rev-parse", "HEAD"]).unwrap();
        let task = Worktree::create(&repo, &map, &deep).unwrap();
        assert_eq!(
            git::text(&task.repo, &["symbolic-ref", "--short", "HEAD"]).unwrap(),
            task.branch
        );
        assert_eq!(fs::read_to_string(task.repo.join(name)).unwrap(), "present");
        clean(&task.repo).unwrap();
        fs::write(task.repo.join(name), "task only").unwrap();
        assert!(!git::is_clean(&task.repo).unwrap());
        assert_eq!(fs::read_to_string(repo.join(name)).unwrap(), "present");
        let copy = deep.join("trial");
        detached(&repo, &copy, &base).unwrap();
        assert!(git::text(&copy, &["symbolic-ref", "HEAD"]).is_err());
        assert_eq!(git::text(&copy, &["rev-parse", "HEAD"]).unwrap(), base);
        clean(&copy).unwrap();
        release_detached(&repo, &copy).unwrap();
        let hooks = repo.join(".git/hooks");
        fs::create_dir_all(&hooks).unwrap();
        fs::write(hooks.join("post-checkout"), "#!/bin/sh\nexit 7\n").unwrap();
        git::run(
            &repo,
            &["config", "core.hooksPath", hooks.to_str().unwrap()],
        )
        .unwrap();
        detached_preview(&repo, &copy, &base).unwrap();
        assert_eq!(fs::read_to_string(copy.join(name)).unwrap(), "present");
        release_detached(&repo, &copy).unwrap();
        assert_eq!(
            git::text(&repo, &["config", "--local", "core.longpaths"]).unwrap(),
            "false"
        );
        clean(&repo).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn an_unreadable_git_marker_path_does_not_leave_a_branch_or_a_registration() {
        use std::os::windows::ffi::OsStrExt;
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let store = dunce::canonicalize(store).unwrap();
        let pad = 241usize.saturating_sub(store.as_os_str().encode_wide().count());
        let deep = store.join("s".repeat(pad));
        fs::create_dir(&deep).unwrap();
        let state = || {
            (
                git::run(&repo, &["for-each-ref", "refs/heads"]).unwrap(),
                git::run(&repo, &["worktree", "list", "--porcelain"]).unwrap(),
            )
        };
        let before = state();
        assert_eq!(
            Worktree::create(&repo, &map, &deep).unwrap_err(),
            say("worktree-git-path-too-long", &[])
        );
        assert_eq!(state(), before);
        assert!(fs::read_dir(deep).unwrap().next().is_none());
    }

    #[test]
    fn external_map_checks_also_see_staged_files_with_no_working_tree_delta() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let external = temp.path().join("external.json");
        fs::copy(map, &external).unwrap();
        let wt = Worktree::create(&repo, &external, &store).unwrap();
        let path = wt.repo.join(EXTERNAL_MAP);
        fs::write(&path, "index only").unwrap();
        git::run(&wt.repo, &["add", "--", EXTERNAL_MAP]).unwrap();
        let staged = git::text(&wt.repo, &["write-tree"]).unwrap();
        fs::remove_file(&path).unwrap();
        assert!(wt.changed_files().is_err());
        assert_eq!(git::text(&wt.repo, &["write-tree"]).unwrap(), staged);
    }

    #[test]
    fn staging_an_external_map_rejects_the_staged_marker_but_allows_a_nested_file() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let external = temp.path().join("external.json");
        fs::copy(map, &external).unwrap();
        let wt = Worktree::create(&repo, &external, &store).unwrap();
        let path = wt.repo.join(EXTERNAL_MAP);
        let reviewed = BTreeSet::from([EXTERNAL_MAP.to_owned()]);
        fs::write(&path, "staged").unwrap();
        git::run(&wt.repo, &["add", "--", EXTERNAL_MAP]).unwrap();
        let staged = git::text(&wt.repo, &["write-tree"]).unwrap();
        assert!(wt.stage_reviewed(&reviewed).is_err());
        assert_eq!(git::text(&wt.repo, &["write-tree"]).unwrap(), staged);
        let wt = Worktree::create(&repo, &external, &store).unwrap();
        let path = wt.repo.join(EXTERNAL_MAP);
        fs::create_dir(&path).unwrap();
        fs::write(path.join("nested"), "separate path").unwrap();
        let files = BTreeSet::from([format!("{EXTERNAL_MAP}/nested")]);
        wt.stage_reviewed(&files).unwrap();
        assert_eq!(wt.changed_files().unwrap(), files);
        wt.stage_reviewed(&files).unwrap();
    }

    #[test]
    fn a_real_file_cannot_be_staged_as_the_external_map() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let external = temp.path().join("external.json");
        fs::copy(&map, &external).unwrap();
        let wt = Worktree::create(&repo, &external, &store).unwrap();
        let marker = BTreeSet::from([EXTERNAL_MAP.to_owned()]);
        fs::write(wt.repo.join(EXTERNAL_MAP), "regular file").unwrap();
        assert!(wt.stage_reviewed(&marker).is_err());
        assert!(git::run(&wt.repo, &["diff", "--cached", "--name-only"])
            .unwrap()
            .is_empty());
        assert!(wt.changed_files().is_err());
        git::run(&wt.repo, &["add", "--", EXTERNAL_MAP]).unwrap();
        assert!(wt.changed_files().is_err());

        let internal = Worktree::create(&repo, &map, &store).unwrap();
        fs::write(internal.repo.join(EXTERNAL_MAP), "regular file").unwrap();
        assert_eq!(internal.changed_files().unwrap(), marker);
        internal.stage_reviewed(&marker).unwrap();
    }

    #[test]
    fn a_restored_file_never_reappears_in_the_review_tree() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let wt = Worktree::create(&repo, &map, &store).unwrap();
        fs::write(&wt.map, r#"{"intermediate":true}"#).unwrap();
        git::run(
            &wt.repo,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@example.invalid",
                "commit",
                "-qam",
                "intermediate",
            ],
        )
        .unwrap();
        fs::write(&wt.map, "{}").unwrap();
        let index = || git::run(&wt.repo, &["ls-files", "--stage", "-z"]).unwrap();
        let before = index();
        assert!(wt.changed_files().unwrap().is_empty());
        assert_eq!(
            wt.tree_object().unwrap(),
            git::text(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap()
        );
        fs::write(wt.repo.join("keep.txt"), "reviewed").unwrap();
        let diff = String::from_utf8(wt.diff(4096).unwrap().0).unwrap();
        assert!(
            diff.contains("keep.txt") && !diff.contains("map.json"),
            "{diff}"
        );
        assert_eq!(index(), before);
    }

    #[test]
    fn review_tree_keeps_staged_mode_and_forced_adds_without_changing_the_real_index() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let wt = Worktree::create(&repo, &map, &store).unwrap();
        let git = |args: &[&str]| git::text(&wt.repo, args).unwrap();
        git(&["config", "core.filemode", "false"]);
        git(&["update-index", "--chmod=+x", "map.json"]);
        let index = git(&["rev-parse", "--path-format=absolute", "--git-path", "index"]);
        let verify = || {
            let before = fs::read(&index).unwrap();
            let tree = wt.tree_object().unwrap();
            assert_eq!(fs::read(&index).unwrap(), before);
            assert!(git(&["ls-tree", &tree, "map.json"]).starts_with("100755 "));
            tree
        };
        verify();
        fs::write(wt.repo.join(".gitignore"), "kept.log\n").unwrap();
        fs::write(wt.repo.join("kept.log"), "first").unwrap();
        git(&["add", "-f", "kept.log"]);
        fs::write(wt.repo.join("kept.log"), "last").unwrap();
        let tree = verify();
        assert_eq!(git(&["show", &format!("{tree}:kept.log")]), "last");
        assert_eq!(git(&["show", ":kept.log"]), "first");
        wt.stage_reviewed(&wt.changed_files().unwrap()).unwrap();
        assert_eq!(git(&["write-tree"]), tree);
    }

    #[test]
    fn staging_refuses_unreviewed_paths_before_touching_the_index() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        let wt = Worktree::create(&repo, &map, &store).unwrap();
        fs::write(wt.repo.join("allowed"), "yes").unwrap();
        fs::write(wt.repo.join("extra"), "no").unwrap();
        assert!(wt
            .stage_reviewed(&BTreeSet::from(["allowed".into()]))
            .is_err());
        assert!(git::run(&wt.repo, &["diff", "--cached", "--name-only"])
            .unwrap()
            .is_empty());
    }

    #[test]
    fn dirty_refused_then_worktree_keeps_source_isolated() {
        let temp = tempfile::tempdir().unwrap();
        let (repo, map, store) = fixture(&temp);
        fs::write(repo.join("dirty"), "draft").unwrap();
        assert!(Worktree::create(&repo, &map, &store).is_err());
        assert!(store.read_dir().unwrap().next().is_none());
        fs::remove_file(repo.join("dirty")).unwrap();
        let wt = Worktree::create(&repo, &map, &store).unwrap();
        assert_eq!(wt.target, "feature");
        let before = wt.snapshot().unwrap();
        fs::write(wt.repo.join("new.rs"), "changed").unwrap();
        fs::write(&wt.map, "{ }").unwrap();
        assert_ne!(wt.snapshot().unwrap(), before);
        assert_eq!(
            wt.changed_files().unwrap(),
            BTreeSet::from(["map.json".into(), "new.rs".into()])
        );
        assert_eq!(fs::read_to_string(map).unwrap(), "{}");
        let (diff, truncated) = wt.diff(8).unwrap();
        assert_eq!(diff.len(), 8);
        assert!(truncated);
    }
}
