//! The edits the guard refused (`coevon guard`), kept on this computer beside the selection they were refused by, so
//! that the person can see what a tool reached for and widen the limit on purpose. A file joined on the map to an
//! allowed one says the limit was probably drawn too tight; one with no direct link, that the tool probably drifted.
//! The tools don't say why they wanted a file, and nothing here guesses.
pub(crate) mod approval;
use super::{guard, guard::Selection, quick::View};
pub use approval::Approval;
use archmap_infra::{guide, i18n::say};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

/// How large the record may grow, and how many of its newest lines are kept then.
const MOST: usize = 256 * 1024;
const KEPT: usize = 500;
/// How many files are listed.
const LISTED: usize = 100;

#[derive(clap::Args)]
pub struct Options {
    /// Let this refused file be edited too. Only one joined on the map to an allowed file. Can be given more than once
    #[arg(long, value_name = "FILE", conflicts_with = "clear")]
    allow: Vec<String>,
    /// Record why these files are needed (one line, up to 240 characters). Included in local reports
    #[arg(long, visible_alias = "note", requires = "allow", value_parser = approval::reason)]
    reason: Option<String>,
    /// Read the reason from standard input instead of the command line
    #[arg(long, requires = "allow", conflicts_with = "reason")]
    reason_stdin: bool,
    #[arg(long, hide = true, requires = "allow", value_enum)]
    source: Option<approval::Source>,
    /// Forget the refused edits. Keeps the current limit and its approvals
    #[arg(long)]
    clear: bool,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Op {
    Edit,
    Create,
    Delete,
    Move,
}

/// One refused attempt on one file.
#[derive(Deserialize, Serialize)]
struct Attempt {
    /// Seconds since 1970.
    at: i64,
    /// A single tool call can have many rows. Even identical calls within the same second need distinct receipts.
    #[serde(default)]
    event: String,
    /// Relative to the repository; in full when it is outside.
    file: String,
    op: Op,
    tool: String,
    rule: String,
}

pub(crate) fn location(view: &View) -> Result<PathBuf, String> {
    guide::index::local_file(view.ws, view.path, view.activity_root, "blocked.jsonl")
}

/// `path` without its `.` and `..`, by its spelling alone: it may not exist.
fn plain(path: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

/// The files an event asks to change, and how. Reads what it can: the event was refused already.
fn wanted(event: &Value) -> Vec<(&Path, Op)> {
    let data = &event["tool_input"];
    let path = |key: &str, op| {
        data[key]
            .as_str()
            .map(|p| (Path::new(p), op))
            .into_iter()
            .collect()
    };
    match event["tool_name"].as_str() {
        Some("apply_patch") => data["command"]
            .as_str()
            .unwrap_or_default()
            .lines()
            .filter_map(|line| {
                [
                    ("*** Update File: ", Op::Edit),
                    ("*** Add File: ", Op::Create),
                    ("*** Delete File: ", Op::Delete),
                    ("*** Move to: ", Op::Move),
                ]
                .into_iter()
                .find_map(|(head, op)| Some((Path::new(line.strip_prefix(head)?), op)))
            })
            .take(guard::MAX_PATCH_FILES)
            .collect(),
        Some("NotebookEdit") => path("notebook_path", Op::Edit),
        Some("Write") => path("file_path", Op::Create),
        Some("Edit" | "MultiEdit") => path("file_path", Op::Edit),
        _ => Vec::new(),
    }
}

/// Records what a refused event asked for. The refusal stands whether or not this can be written.
pub fn record(view: &View, selection: &Selection, event: &Value) {
    if let Err(problem) = try_record(view, selection, event) {
        eprintln!("blocked.jsonl: {problem}");
    }
}

fn try_record(view: &View, selection: &Selection, event: &Value) -> Result<(), String> {
    let root = &view.ws.repo;
    let cwd = Path::new(event["cwd"].as_str().unwrap_or_default());
    if !cwd.starts_with(root) {
        // Another checkout's work.
        return Ok(());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let id = format!("{}-{}", now.as_nanos(), std::process::id());
    let tool = event["tool_name"].as_str().unwrap_or_default();
    let mut lines = String::new();
    for (path, op) in wanted(event) {
        let full = plain(&cwd.join(path));
        let inside = full.strip_prefix(root).ok();
        let Some(file) = inside.unwrap_or(&full).to_str() else {
            continue;
        };
        #[cfg(windows)]
        let file = &*file.replace('\\', "/");
        // Writing a whole file is an edit when the file is there.
        let op = if op == Op::Create && tool == "Write" && full.is_file() {
            Op::Edit
        } else {
            op
        };
        let allowed = op == Op::Edit && inside.is_some() && selection.files.contains(file);
        if allowed || file.is_empty() || file.len() > 1024 {
            // A patch is refused as a whole; only the files that made it so are of interest.
            continue;
        }
        let rule = match (inside, op) {
            (None, _) => "outside",
            (_, Op::Edit) => "locked",
            _ => "only-edit",
        };
        let attempt = Attempt {
            at: now.as_secs() as i64,
            event: id.clone(),
            file: file.to_owned(),
            op,
            tool: tool.to_owned(),
            rule: rule.into(),
        };
        lines += &serde_json::to_string(&attempt).map_err(|e| e.to_string())?;
        lines.push('\n');
    }
    if lines.is_empty() {
        return Ok(());
    }
    let _lock = guard::lock(view)?;
    if Selection::load(view)?.as_ref() != Some(selection) {
        return Ok(());
    }
    let place = location(view)?;
    let mut file = crate::setup::open_append(&place)?;
    let size = file.metadata().map_err(|e| e.to_string())?.len();
    let mut last = *b"\n";
    if size != 0 {
        file.seek(SeekFrom::End(-1))
            .and_then(|_| file.read_exact(&mut last))
            .map_err(|e| e.to_string())?;
    }
    if last == *b"\n" && size.saturating_add(lines.len() as u64) <= MOST as u64 {
        return file.write_all(lines.as_bytes()).map_err(|e| e.to_string());
    }
    // A killed writer may leave even a UTF-8 code point unfinished. Recover complete
    // records from a bounded tail of the same checked file before appending.
    let start = size.saturating_sub(MOST as u64 + 1);
    let mut tail = vec![0; (size - start) as usize];
    file.seek(SeekFrom::Start(start))
        .and_then(|_| file.read_exact(&mut tail))
        .map_err(|e| e.to_string())?;
    drop(file);
    let mut rows = tail.split(|&b| b == b'\n');
    if start > 0 {
        rows.next();
    }
    let complete =
        rows.filter(|row| !row.is_empty() && serde_json::from_slice::<Attempt>(row).is_ok());
    let mut kept = Vec::new();
    let mut bytes = 0usize;
    for row in complete
        .chain(lines.lines().map(str::as_bytes))
        .rev()
        .take(KEPT)
    {
        if bytes + row.len() + 1 > MOST {
            break;
        }
        kept.push(row);
        bytes += row.len() + 1;
    }
    let mut compact = Vec::with_capacity(bytes);
    for row in kept.into_iter().rev() {
        compact.extend_from_slice(row);
        compact.push(b'\n');
    }
    crate::oneshot::write_atomically(&place, &compact)
}

fn log(view: &View) -> Result<Option<Vec<u8>>, String> {
    crate::setup::read_managed_bytes(&location(view)?)
}

// A killed writer can leave a partial UTF-8 sequence. Reject that row
// without inventing replacement characters in a path or losing its neighbours.
fn attempts(bytes: &[u8]) -> impl Iterator<Item = (Attempt, usize)> + '_ {
    let mut end = bytes.len();
    bytes
        .split_inclusive(|&b| b == b'\n')
        .rev()
        .filter_map(move |row| {
            let through = end;
            end -= row.len();
            let attempt = serde_json::from_str(std::str::from_utf8(row).ok()?).ok()?;
            Some((attempt, through))
        })
}

/// The last complete event, independent of how many rows were dropped during rotation.
pub fn latest(view: &View) -> Option<String> {
    let bytes = log(view).ok()??;
    let (last, through) = attempts(&bytes).next()?;
    Some(if last.event.is_empty() {
        // Identical legacy rows count separately. A torn append does not.
        archmap_infra::evidence::digest(&bytes[..through])
    } else {
        last.event
    })
}

fn clear(view: &View) -> Result<(), String> {
    let path = location(view)?;
    if !path.try_exists().map_err(|e| e.to_string())? {
        return Ok(());
    }
    let _lock = guard::lock(view)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Default)]
struct Seen {
    count: usize,
    at: i64,
    event: String,
    ops: BTreeSet<Op>,
    tools: BTreeSet<String>,
    rule: String,
}

struct Review {
    files: BTreeMap<String, Seen>,
    joined: BTreeMap<String, String>,
}

fn pending<'a>(
    bytes: &'a [u8],
    selection: &'a Selection,
    since: i64,
) -> impl Iterator<Item = Attempt> + 'a {
    attempts(bytes)
        .map(|(a, _)| a)
        .filter(move |a| a.at >= since && !(a.op == Op::Edit && selection.files.contains(&a.file)))
}

/// An otherwise empty report needs only an existence check here. Resolve the links once, when building the page.
pub fn has_activity(view: &View, since: i64) -> bool {
    let Ok(Some(selection)) = Selection::load(view) else {
        return false;
    };
    // Let the report surface a damaged approval journal instead of saying nothing happened.
    let Ok(approvals) = approval::load(view, Some(&selection)) else {
        return true;
    };
    approvals.iter().any(|a| a.at >= since)
        || log(view)
            .ok()
            .flatten()
            .is_some_and(|bytes| pending(&bytes, &selection, since).next().is_some())
}

fn review(
    view: &View,
    selection: &Selection,
    since: i64,
    only: &[String],
) -> Result<Option<Review>, String> {
    let Some(bytes) = log(view)? else {
        return Ok(None);
    };
    let only: BTreeSet<_> = only.iter().collect();
    let mut files: BTreeMap<String, Seen> = BTreeMap::new();
    for a in pending(&bytes, selection, since) {
        // Only refused edits can be approved. Never attribute a refused deletion or move to that decision.
        if !only.is_empty() && (a.op != Op::Edit || !only.contains(&a.file)) {
            continue;
        }
        let seen = files.entry(a.file).or_insert_with(|| Seen {
            at: a.at,
            event: a.event,
            rule: a.rule,
            ..Seen::default()
        });
        seen.count += 1;
        seen.ops.insert(a.op);
        seen.tools.insert(a.tool);
    }
    if files.is_empty() {
        return Ok(None);
    }
    let names = files.keys().map(String::as_str).collect();
    let mut joined = guide::joined(view.doc, view.ws, &selection.files, &names);
    // A missing or unreadable index leaves what the map itself says.
    let unresolved = names.into_iter().filter(|file| !joined.contains_key(*file));
    if let Ok(links) = guide::index::connected(
        view.ws,
        view.path,
        view.bytes,
        view.activity_root,
        unresolved,
        &selection.files,
    ) {
        joined.extend(links);
    }
    Ok(Some(Review { files, joined }))
}

impl Review {
    fn can_allow(&self, view: &View, file: &str) -> bool {
        self.joined.contains_key(file)
            && self
                .files
                .get(file)
                .is_some_and(|seen| seen.ops.contains(&Op::Edit))
            && guard::may_unlock(view, file).is_ok()
    }
}

/// Bound display work independently from the totals and the files eligible for explicit approval.
pub fn found(view: &View, selection: &Selection, since: i64) -> Result<Option<Value>, String> {
    let Some(review) = review(view, selection, since, &[])? else {
        return Ok(None);
    };
    let count = review.files.len();
    let mut files: Vec<_> = review.files.iter().collect();
    files.sort_by_key(|(_, seen)| Reverse(seen.at));
    let (mut connected, mut other) = (Vec::new(), Vec::new());
    for (file, seen) in files {
        let via = review.joined.get(file);
        let list = if via.is_some() {
            &mut connected
        } else {
            &mut other
        };
        if list.len() == LISTED {
            continue;
        }
        let row = json!({
            "file": file, "count": seen.count, "at": seen.at, "ops": seen.ops, "tools": seen.tools,
            "rule": seen.rule, "via": via, "canAllow": review.can_allow(view, file),
        });
        list.push(row);
    }
    Ok(Some(
        json!({"count": count, "connectedCount": review.joined.len(), "connected": connected, "other": other}),
    ))
}

pub fn run(view: &View, mut options: Options) -> Result<Value, String> {
    if (options.clear || !options.allow.is_empty())
        && std::env::var_os("ARCHMAP_TASK_REPO").is_some()
    {
        return Err(say("setup-not-in-a-task", &[]));
    }
    if options.clear {
        clear(view)?;
    }
    // Read before taking the writer lock. A slow pipe must never delay a guard.
    if options.reason_stdin {
        let mut text = String::new();
        io::stdin()
            .take(4097)
            .read_to_string(&mut text)
            .map_err(|e| e.to_string())?;
        if text.len() > 4096 {
            return Err(say("blocked-reason-invalid", &[]));
        }
        let line = text
            .strip_suffix("\r\n")
            .or_else(|| text.strip_suffix('\n'))
            .unwrap_or(&text);
        options.reason = Some(approval::reason(line)?);
    }
    let mut unique = BTreeSet::new();
    options.allow.retain(|file| unique.insert(file.clone()));
    let selection = if let Some(first) = options.allow.first() {
        let missing = || say("blocked-not-offered", &[("file", first)]);
        if !location(view)?.is_file() {
            return Err(missing());
        }
        // Check just the requested files under the writer lock. Clearing the log or changing the selection
        // cannot interleave with this approval. Every file must qualify under the original selection.
        let _lock = guard::lock(view)?;
        let selection = Selection::load(view)?.ok_or_else(missing)?;
        let found = review(view, &selection, 0, &options.allow)?.ok_or_else(missing)?;
        let approvals = found.approvals(view, &selection, &options)?;
        Some(crate::setup::widen(view, selection, approvals)?)
    } else {
        Selection::load(view).ok().flatten()
    };
    let blocked = selection.as_ref().map(|s| found(view, s, 0)).transpose()?;
    let mut answer = json!({"allowed": options.allow, "blocked": blocked});
    approval::include(&mut answer, &approval::load(view, selection.as_ref())?, 0);
    Ok(answer)
}

/// The refused edits in plain words, one line for each file, under a heading for each kind.
pub fn told(blocked: &Value, limit: usize) -> Vec<(&'static str, Vec<String>, usize)> {
    let line = |row: &Value| {
        let ops: Vec<_> = row["ops"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|op| say(&format!("viewer-blocked-{op}"), &[]))
            .collect();
        let ops = ops.join(&say("list-sep", &[]));
        let mut said = vec![format!(
            "{ops}  {}",
            row["file"].as_str().unwrap_or_default()
        )];
        said.push(say("viewer-blocked-times", &[("count", &row["count"])]));
        if let Some(via) = row["via"].as_str() {
            said.push(say("viewer-blocked-via", &[("name", &via)]));
        }
        said.join("  · ")
    };
    let count = blocked["count"].as_u64().unwrap_or_default() as usize;
    let connected = blocked["connectedCount"].as_u64().unwrap_or_default() as usize;
    [
        ("connected", "viewer-blocked-connected", connected),
        (
            "other",
            "viewer-blocked-other",
            count.saturating_sub(connected),
        ),
    ]
    .into_iter()
    .filter_map(|(key, title, total)| {
        let rows = blocked[key].as_array().filter(|rows| !rows.is_empty())?;
        Some((title, rows.iter().take(limit).map(line).collect(), total))
    })
    .collect()
}
