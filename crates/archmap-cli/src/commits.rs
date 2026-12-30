//! The check before a commit (`coevon init --agents --commits`): a commit that holds files outside the allowed ones is
//! refused, however they were changed. The edit guard only sees an editor's own editing tools; a command in a terminal
//! passes it by, and stops here. A person can still commit past any Git hook, so this is a check, not a wall.
use super::{guard::Selection, quick::View};
use archmap_infra::{git, i18n::say};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const SAID: usize = 12;

#[derive(clap::Args)]
pub struct Options {
    /// Local state directory pinned by the installation that created the hook.
    #[arg(long, hide = true)]
    pub activity_root: Option<PathBuf>,
}

/// Whether the commit being made is one of this checkout. Every worktree of a repository runs the same hook, and the
/// limit was set for one of them.
pub fn concerns(repo: &Path) -> bool {
    let here = git::text(Path::new("."), &["rev-parse", "--show-toplevel"])
        .ok()
        .and_then(|top| dunce::canonicalize(top).ok());
    let (Some(here), Ok(project)) = (here, dunce::canonicalize(repo)) else {
        return false;
    };
    project == here
        || (project.starts_with(&here)
            && git::checkout_root(&project).is_ok_and(|root| root == here))
}

pub fn run(view: &View) -> Result<(), String> {
    let refused = |reason: String| format!("{reason}\n{}", say("commit-how", &[]));
    let Some(selection) = Selection::load(view).map_err(refused)? else {
        return Ok(());
    };
    let repo = git::checkout_root(&view.ws.repo)?;
    let prefix = crate::guard::project_prefix(&repo, &view.ws.repo)?;
    let out: Vec<_> = staged(&repo)?
        .into_iter()
        .filter(|(file, plain_content)| {
            let Some(local) = file.strip_prefix(&prefix) else {
                return true;
            };
            !selection.covers(local, || {
                if !plain_content {
                    return None;
                }
                git::run(&repo, &["cat-file", "blob", &format!(":0:{file}")]).ok()
            })
        })
        .map(|(file, _)| file)
        .collect();
    if out.is_empty() {
        return Ok(());
    }
    let mut lines = vec![say("commit-blocked", &[("count", &out.len())])];
    lines.extend(
        out.iter()
            .take(SAID)
            .map(|f| format!("  {}", crate::quick::clean(f))),
    );
    if out.len() > SAID {
        let more = say("oneshot-problems-more", &[("count", &(out.len() - SAID))]);
        lines.push(format!("  {more}"));
    }
    Err(refused(lines.join("\n")))
}

/// The files the commit changes itself. What a merge brings in from the other side was decided there, and a rebase
/// replays commits that were made before.
/// The value indicates whether a content digest can identify an unchanged setup file.
fn staged(repo: &Path) -> Result<BTreeMap<String, bool>, String> {
    let place = |name: &str| {
        git::text(repo, &["rev-parse", "--git-path", name]).map(|path| repo.join(path))
    };
    if place("rebase-merge")?.is_dir() || place("rebase-apply")?.is_dir() {
        return Ok(BTreeMap::new());
    }
    let against = |commit: Option<&str>| -> Result<BTreeMap<String, bool>, String> {
        let mut args = vec![
            "diff",
            "--ignore-submodules=none",
            "--cached",
            "--raw",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "-z",
            "--end-of-options",
        ];
        args.extend(commit);
        args.push("--");
        let raw = git::run(repo, &args)?;
        Ok(archmap_infra::changes::raw_changes(&raw)?
            .into_iter()
            .map(|change| (change.file.to_owned(), change.plain_content()))
            .collect())
    };
    // Git compares the index with an empty tree on an unborn branch.
    let mut files = against(None)?;
    if let Ok(merged) = std::fs::read_to_string(place("MERGE_HEAD")?) {
        for commit in merged.lines() {
            let changed = against(Some(commit))?;
            files.retain(|file, _| changed.contains_key(file));
        }
    }
    Ok(files)
}
