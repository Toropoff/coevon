//! PreToolUse checks an explicit, revision-bound selection. This is a guard
//! for structured edits, not a sandbox for shell commands or arbitrary tools.
use super::{
    blocked::Op,
    quick::{clean, clip, View},
};
use archmap_infra::{guide, i18n::say, map_edit, scope};
use clap::Args;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Read,
    path::{Path, PathBuf},
};

#[derive(Args)]
pub struct Options {
    /// Local state directory pinned by the installation that created the hook.
    #[arg(long, hide = true)]
    pub activity_root: Option<PathBuf>,
    /// Check these paths instead of reading a PreToolUse event from stdin.
    #[arg(long)]
    file: Vec<PathBuf>,
    /// Setup checking that the guard works: nobody's attempt.
    #[arg(long, hide = true)]
    probe: bool,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    revision: String,
    source: PathBuf,
    pub groups: Vec<String>,
    pub files: BTreeSet<String>,
    pub clients: Vec<crate::connect::Client>,
    pub command: String,
    #[serde(default)]
    pub created: BTreeSet<crate::connect::Client>,
    /// A commit is checked too (`coevon init --agents --commits`).
    #[serde(default)]
    pub commits: bool,
    /// Setup digests. Only known project setup files can exempt content from scope checks.
    /// Keys starting with '/' bind local receipts and cannot name a Git path.
    #[serde(default)]
    pub setup: BTreeMap<String, String>,
    /// Files the person let in one by one after they were refused (`coevon blocked --allow`). Also in `files`.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub added: BTreeSet<String>,
}

/// What a file says, whatever its line ends: Git may store them differently from the checkout.
pub fn digest(text: &[u8]) -> String {
    let mut text = text.to_vec();
    let mut kept = 0;
    for at in 0..text.len() {
        if text[at] != b'\r' || text.get(at + 1) != Some(&b'\n') {
            text[kept] = text[at];
            kept += 1;
        }
    }
    text.truncate(kept);
    archmap_infra::evidence::digest(&text)
}

pub fn location(view: &View) -> Result<PathBuf, String> {
    guide::index::local_file(view.ws, view.path, view.activity_root, "selection.json")
}

/// Git reports paths from the checkout root. A limit chosen for a package uses
/// paths from the package directory. Keep the boundary slash and literal names.
pub fn project_prefix(checkout: &Path, project: &Path) -> Result<String, String> {
    let rel = project
        .strip_prefix(checkout)
        .map_err(|_| "WORKSPACE_MISMATCH")?;
    let mut prefix = String::new();
    for part in rel.iter() {
        prefix.push_str(part.to_str().ok_or("UTF-8 project path")?);
        prefix.push('/');
    }
    Ok(prefix)
}

/// Serialize writers across hook processes. The lock survives replacement of either the selection or the log.
/// Bound the wait so contention cannot outlast the edit hook.
pub fn lock(view: &View) -> Result<std::fs::File, String> {
    let path = guide::index::local_file(view.ws, view.path, view.activity_root, "selection.lock")?;
    let lock = crate::setup::open_append(&path)?;
    // A rotation can queue several hooks at once. Exponential sleeps leave
    // too few opportunities for each waiter to acquire the lock in turn.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
    let interval = std::time::Duration::from_millis(5 + u64::from(std::process::id() % 7));
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(lock),
            Err(e @ std::fs::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return Err(e.to_string());
                }
                std::thread::sleep(interval.min(remaining));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// The rules and the map itself are never opened to a tool, nor is anything outside the mapped code.
fn unprotected(view: &View, file: &str) -> Result<(), String> {
    let map = dunce::canonicalize(view.path).map_err(|e| e.to_string())?;
    let name = file.rsplit('/').next().unwrap_or(file);
    let full = view.ws.repo.join(file);
    if !full.starts_with(&view.ws.source)
        || [
            "AGENTS.md",
            "AGENTS.override.md",
            "CLAUDE.md",
            "CLAUDE.local.md",
        ]
        .iter()
        .any(|f| name.eq_ignore_ascii_case(f))
        || full == map
    {
        return Err(say("guard-protected", &[]));
    }
    Ok(())
}

/// Whether one file can be let in by its name: there, a plain file, and not one of the protected ones.
pub fn may_unlock(view: &View, file: &str) -> Result<std::fs::File, String> {
    unprotected(view, file)?;
    scope::open_plain(&view.ws.repo, file)
        .map_err(|_| say("guard-locked", &[("file", &clip(&clean(file), 160))]))
}

impl Selection {
    pub fn new(
        view: &View,
        groups: Vec<String>,
        clients: Vec<crate::connect::Client>,
        command: String,
    ) -> Result<Self, String> {
        let files = guide::edit_files(view.doc, view.ws, &groups)?;
        for file in &files {
            unprotected(view, file)?;
        }
        Ok(Self {
            revision: map_edit::revision(view.path, view.bytes)?,
            source: view.ws.source.clone(),
            groups,
            files,
            clients,
            command,
            created: BTreeSet::new(),
            commits: false,
            setup: BTreeMap::new(),
            added: BTreeSet::new(),
        })
    }

    /// Lets one more file be edited, until the features are chosen again.
    pub fn add(&mut self, view: &View, file: &str) -> Result<(), String> {
        may_unlock(view, file)?;
        self.files.insert(file.to_owned());
        self.added.insert(file.to_owned());
        Ok(())
    }

    /// Stay stable across individual approvals and unrelated setup edits. Old installed hooks
    /// reject unknown selection fields, so the journal identifies its limit from existing fields.
    pub fn limit_id(&self) -> String {
        let key = serde_json::json!([self.revision, self.source, self.groups]);
        archmap_infra::evidence::digest(key.to_string().as_bytes())
    }

    pub fn same_limit(&self, current: &Self) -> bool {
        self.revision == current.revision
            && self.source == current.source
            && self.groups == current.groups
            && self.added.is_subset(&current.added)
            && self
                .files
                .difference(&self.added)
                .eq(current.files.difference(&current.added))
    }

    /// Whether a changed file is one the person allowed, or is still as Coevon's own setup left it.
    pub fn covers(&self, file: &str, now: impl FnOnce() -> Option<Vec<u8>>) -> bool {
        self.files.contains(file)
            || (crate::setup::FILES.contains(&file)
                && self
                    .setup
                    .get(file)
                    .is_some_and(|known| now().is_some_and(|text| &digest(&text) == known)))
    }

    pub fn load(view: &View) -> Result<Option<Self>, String> {
        let file = location(view)?;
        // Read in bulk, with the same size and link checks as setup. An
        // unbuffered JSON reader issued one file operation per byte here.
        let Some(text) =
            crate::setup::read_managed(&file).map_err(|_| say("guard-unreadable", &[]))?
        else {
            return Ok(None);
        };
        let saved: Self = serde_json::from_str(&text).map_err(|_| say("guard-unreadable", &[]))?;
        if saved.revision != map_edit::revision(view.path, view.bytes)?
            || saved.source != view.ws.source
            || saved.groups.is_empty()
            || saved.files.is_empty()
        {
            return Err(say("guard-changed", &[]));
        }
        Ok(Some(saved))
    }
}

const MAX_PATCH_FILES: usize = 256;

/// A refused malformed command cannot establish an offer to widen the limit.
/// Parse the same complete headers for enforcement and for the audit log.
pub(super) fn patch(command: &str) -> Result<Vec<(&Path, Op)>, String> {
    let invalid = || say("guard-patch", &[]);
    let mut lines = command.trim().lines().peekable();
    if lines.next() != Some("*** Begin Patch") {
        return Err(invalid());
    }
    let mut files = vec![];
    let mut needs_change = false;
    while let Some(line) = lines.next() {
        if line.starts_with("*** ") && needs_change {
            return Err(invalid());
        }
        if line == "*** End Patch" {
            if !files.is_empty() && lines.next().is_none() {
                return Ok(files);
            }
            return Err(invalid());
        }
        if let Some((path, op)) = [
            ("*** Update File: ", Op::Edit),
            ("*** Add File: ", Op::Create),
            ("*** Delete File: ", Op::Delete),
        ]
        .into_iter()
        .find_map(|(head, op)| Some((line.strip_prefix(head)?, op)))
        {
            if path.is_empty() || path.trim() != path || files.len() >= MAX_PATCH_FILES {
                return Err(invalid());
            }
            if op == Op::Edit && lines.peek().is_some_and(|s| s.starts_with("*** Move to: ")) {
                let target = lines
                    .next()
                    .and_then(|s| s.strip_prefix("*** Move to: "))
                    .ok_or_else(invalid)?;
                if target.is_empty() || target.trim() != target || files.len() + 2 > MAX_PATCH_FILES
                {
                    return Err(invalid());
                }
                files.push((Path::new(path), Op::Move));
                files.push((Path::new(target), Op::Move));
            } else {
                files.push((Path::new(path), op));
                needs_change = op == Op::Edit;
            }
        } else if line == "*** End of File" && !files.is_empty() {
            // This ends a hunk, not the patch. Check the next file too.
            continue;
        } else if files.is_empty()
            || !(line.is_empty() || line.starts_with([' ', '+', '-']) || line.starts_with("@@"))
        {
            return Err(invalid());
        } else if line.starts_with(['+', '-']) {
            needs_change = false;
        }
    }
    Err(invalid())
}

fn patch_files(command: &str) -> Result<Vec<PathBuf>, String> {
    let entries = patch(command)?;
    if entries.iter().any(|(_, op)| *op != Op::Edit) {
        return Err(say("guard-only-edit", &[]));
    }
    Ok(entries
        .into_iter()
        .map(|(path, _)| path.to_owned())
        .collect())
}

impl Options {
    pub fn read_event(&self) -> Result<Option<Value>, String> {
        self.file
            .is_empty()
            .then(|| event(std::io::stdin().lock()))
            .transpose()
    }
}

fn event(input: impl Read) -> Result<Value, String> {
    const MAX: u64 = 8 * 1024 * 1024;
    let invalid = || say("guard-event", &[]);
    let mut bytes = vec![];
    input
        .take(MAX + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid())?;
    if bytes.len() as u64 > MAX {
        return Err(invalid());
    }
    let v: Value = serde_json::from_slice(&bytes).map_err(|_| invalid())?;
    if v["hook_event_name"] != "PreToolUse" {
        return Err(invalid());
    }
    Ok(v)
}

fn asked(v: &Value) -> Result<(PathBuf, Vec<PathBuf>), String> {
    let invalid = || say("guard-event", &[]);
    let cwd = PathBuf::from(v["cwd"].as_str().ok_or_else(invalid)?);
    let data = &v["tool_input"];
    let files = match v["tool_name"].as_str() {
        Some("apply_patch") => patch_files(data["command"].as_str().ok_or_else(invalid)?)?,
        Some("Edit" | "Write" | "MultiEdit") => {
            vec![PathBuf::from(
                data["file_path"].as_str().ok_or_else(invalid)?,
            )]
        }
        Some("NotebookEdit") => vec![PathBuf::from(
            data["notebook_path"].as_str().ok_or_else(invalid)?,
        )],
        _ => return Err(invalid()),
    };
    Ok((cwd, files))
}

pub(super) fn valid_cwd(root: &Path, cwd: &Path) -> bool {
    cwd.is_absolute()
        && cwd.starts_with(root)
        && dunce::canonicalize(cwd).ok().as_deref() == Some(cwd)
}

/// Path equality can erase interior './' and doubled separators even when
/// the spelling tested against selection.files is different. Share that exact
/// spelling with the refusal log. A directory suffix never names a file.
pub(super) fn requested_name<'a>(root: &Path, path: &'a Path) -> Option<std::borrow::Cow<'a, str>> {
    let raw = path.to_str()?;
    if raw.ends_with(std::path::is_separator)
        || raw
            .strip_suffix('.')
            .is_some_and(|s| s.ends_with(std::path::is_separator))
    {
        return None;
    }
    let relative = path.strip_prefix(root).ok()?.to_str()?;
    #[cfg(windows)]
    let relative = relative.replace('\\', "/");
    Some(relative.into())
}

fn check(
    root: &Path,
    selection: &Selection,
    cwd: &Path,
    paths: Vec<PathBuf>,
) -> Result<(), String> {
    let outside = || say("guard-outside", &[]);
    if !valid_cwd(root, cwd) {
        return Err(outside());
    }
    for path in paths {
        let full = cwd.join(path);
        let relative = requested_name(root, &full).ok_or_else(|| {
            if full.starts_with(root) {
                say("guard-event", &[])
            } else {
                outside()
            }
        })?;
        let file = relative.as_ref();
        if !selection.files.contains(file) || scope::open_plain(root, file).is_err() {
            return Err(say("guard-locked", &[("file", &clip(&clean(file), 160))]));
        }
    }
    Ok(())
}

pub fn run(view: &View, options: Options, event: Option<Value>) -> Result<(), String> {
    map_edit::check_scope(view.path, Some(&view.ws.repo))?;
    let selected = Selection::load(view)?.ok_or_else(|| say("guard-none", &[]))?;
    let refused = |e: String| {
        let mut names = selected.groups.clone();
        names.extend(selected.added.iter().cloned());
        let scope = clip(&clean(&names.join(", ")), 100);
        format!("{e} | {}", say("guard-allowed", &[("scope", &scope)]))
    };
    if !options.file.is_empty() {
        return check(&view.ws.repo, &selected, &view.ws.repo, options.file).map_err(refused);
    }
    let event = event.ok_or_else(|| say("guard-event", &[]))?;
    let answer = asked(&event)
        .and_then(|(cwd, files)| check(&view.ws.repo, &selected, &cwd, files).map_err(refused));
    if answer.is_err() && !options.probe {
        super::blocked::record(view, &selected, &event);
    }
    answer
}
