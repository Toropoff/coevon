//! The edits the guard refused (`coevon guard`), kept on this computer beside the selection they were refused by, so
//! that the person can see what a tool reached for and widen the limit on purpose. A file joined on the map to an
//! allowed one says the limit was probably drawn too tight; one with no direct link, that the tool probably drifted.
//! The tools don't say why they wanted a file, and nothing here guesses.
pub(crate) mod approval;
use super::{guard, guard::Selection, quick::View};
pub use approval::Approval;
use archmap_infra::{evidence::digest, guide, i18n::say};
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
    /// Require the exact file offer or refusal list reviewed by the caller
    #[arg(long, hide = true)]
    expected: Option<String>,
    /// Forget the refused edits. Keeps the current limit and its approvals
    #[arg(long, conflicts_with_all = ["reason", "reason_stdin", "source"])]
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

fn valid_time(at: i64) -> bool {
    at >= 0 && chrono::DateTime::from_timestamp(at, 0).is_some()
}

fn valid_event(event: &str) -> bool {
    // Missing event IDs are legitimate on old records.
    event.is_empty() || (!event.trim().is_empty() && super::quick::clean(event) == event)
}

fn known_tool(tool: &str) -> bool {
    matches!(
        tool,
        "apply_patch" | "Edit" | "Write" | "MultiEdit" | "NotebookEdit"
    )
}

impl Attempt {
    fn valid(&self) -> bool {
        let operation = match self.op {
            Op::Edit => known_tool(&self.tool),
            Op::Create => matches!(self.tool.as_str(), "Write" | "apply_patch"),
            Op::Move | Op::Delete => self.tool == "apply_patch",
        };
        let rule = match self.rule.as_str() {
            "locked" | "unavailable" => self.op == Op::Edit,
            "only-edit" => self.op != Op::Edit,
            "outside" => true,
            _ => false,
        };
        operation
            && rule
            && !self.file.trim().is_empty()
            && self.file.len() <= 1024
            && valid_time(self.at)
            && valid_event(&self.event)
    }

    fn pending(&self, selection: &Selection, since: i64) -> bool {
        self.at >= since
            && !(self.op == Op::Edit
                && self.rule == "locked"
                && selection.files.contains(&self.file))
    }

    fn locked_edit(&self) -> bool {
        self.op == Op::Edit && self.rule == "locked"
    }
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

/// Only complete, recognizable operations may inform a later approval.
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
        Some("apply_patch") => {
            let mut files =
                guard::patch(data["command"].as_str().unwrap_or_default()).unwrap_or_default();
            // Older writers put an edit immediately before a move target.
            // Keep move rows together at the start so an independent edit
            // in a new mixed patch can never look like that legacy source.
            files.sort_by_key(|(_, op)| *op != Op::Move);
            files
        }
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
    if !guard::valid_cwd(root, cwd) {
        // Another checkout's work.
        return Ok(());
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let id = format!("{}-{}", now.as_nanos(), std::process::id());
    let tool = event["tool_name"].as_str().unwrap_or_default();
    let mut lines = String::new();
    let mut seen = BTreeSet::new();
    for (path, op) in wanted(event) {
        let requested = cwd.join(path);
        let full = plain(&requested);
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
        if file.trim().is_empty() || file.len() > 1024 {
            continue;
        }
        let rule = match (inside, op) {
            (None, _) => "outside",
            // Only the exact path that was checked may qualify for approval. A normalized
            // display path can conceal a parent traversal or another rejected spelling.
            (_, Op::Edit) if guard::requested_name(root, &requested).as_deref() != Some(file) => {
                "unavailable"
            }
            (_, Op::Edit) if selection.files.contains(file) => {
                // A selected file can have disappeared or been replaced by a link.
                if archmap_infra::scope::open_plain(root, file).is_ok() {
                    continue;
                }
                "unavailable"
            }
            (_, Op::Edit) => "locked",
            _ => "only-edit",
        };
        if !seen.insert((file.to_owned(), op, rule)) {
            continue;
        }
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
    // Another refusal can wait behind the approval of a different file. Keep it
    // if the selected features are still the same, even though `added` changed.
    if !Selection::load(view)?.is_some_and(|current| selection.same_limit(&current)) {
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
    let mut rows = without_torn_tail(&tail).split(|&b| b == b'\n');
    if start > 0 {
        rows.next();
    }
    // Retain damaged complete lines under the same limits as valid records.
    // Compaction must not silently make an incomplete review actionable.
    let complete = rows.filter(|row| !row.iter().all(u8::is_ascii_whitespace));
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

// A killed writer can leave even the last UTF-8 code point unfinished. A
// complete record without a final newline is still valid, including on append.
fn without_torn_tail(bytes: &[u8]) -> &[u8] {
    let last = bytes.rsplit(|&b| b == b'\n').next().unwrap_or_default();
    if !last.is_empty()
        && serde_json::from_slice::<Attempt>(last).is_err_and(|e| {
            e.is_eof() || std::str::from_utf8(last).is_err_and(|e| e.error_len().is_none())
        })
    {
        &bytes[..bytes.len() - last.len()]
    } else {
        bytes
    }
}

// A complete but invalid line is an audit gap, never evidence for an
// approval. Never substitute lossy paths.
fn attempts(bytes: &[u8]) -> impl Iterator<Item = (Option<Attempt>, usize)> + '_ {
    let bytes = without_torn_tail(bytes);
    let mut end = bytes.len();
    let mut target: Option<(i64, String)> = None;
    bytes
        .split_inclusive(|&b| b == b'\n')
        .rev()
        .filter_map(move |row| {
            let through = end;
            end -= row.len();
            if row.iter().all(u8::is_ascii_whitespace) {
                return None;
            }
            let mut attempt = serde_json::from_slice::<Attempt>(row)
                .ok()
                .filter(Attempt::valid);
            // Old hooks recorded move targets but omitted already-allowed
            // sources. Even two consecutive targets can therefore follow a
            // legacy source recorded as an edit. It cannot prove an edit.
            let next = target.take();
            if let Some(a) = attempt.as_mut().filter(|a| a.tool == "apply_patch") {
                let paired = next.is_some_and(|(at, event)| at == a.at && event == a.event);
                if a.op == Op::Move {
                    target = Some((a.at, a.event.clone()));
                } else if a.op == Op::Edit && paired {
                    a.op = Op::Move;
                    if a.rule == "locked" {
                        a.rule = "only-edit".into();
                    }
                }
            }
            Some((attempt, through))
        })
}

/// The last complete event, independent of how many rows were dropped during rotation.
pub fn latest(view: &View) -> Option<String> {
    let bytes = match log(view) {
        Ok(bytes) => bytes?,
        Err(_) => return Selection::load(view).ok()?.map(|_| "unreadable".into()),
    };
    let mut rows = attempts(&bytes);
    let (last, through) = rows.next()?;
    if last.is_none() || rows.any(|(row, _)| row.is_none()) {
        return Some(format!("incomplete:{}", digest(&bytes[..through])));
    }
    let last = last?;
    Some(if last.event.is_empty() {
        // Identical legacy rows count separately. A torn append does not.
        archmap_infra::evidence::digest(&bytes[..through])
    } else {
        last.event
    })
}

fn changed() -> String {
    say("blocked-offer-changed", &[])
}

/// Recheck the data the user saw under the same lock as approval or clearing.
/// A token is only a freshness check. Eligibility is always resolved again.
fn review_id(selection: &Selection, bytes: &[u8]) -> Result<String, String> {
    serde_json::to_vec(&(selection, digest(bytes)))
        .map(|v| digest(&v))
        .map_err(|e| e.to_string())
}

fn clear(view: &View, expected: Option<&str>) -> Result<(), String> {
    let path = location(view)?;
    if !path.try_exists().map_err(|e| e.to_string())? {
        return if expected.is_some() {
            Err(changed())
        } else {
            Ok(())
        };
    }
    let _lock = guard::lock(view)?;
    let selection = Selection::load(view)?;
    if let Some(expected) = expected {
        let current = selection.as_ref().ok_or_else(changed)?;
        let bytes = log(view)?.ok_or_else(changed)?;
        if review_id(current, &bytes)? != expected {
            return Err(changed());
        }
    }
    // Clearing the only surviving evidence of an old reset must not make an
    // unrelated legacy reason appear to belong to today's decision again.
    let journal = approval::Journal::load(view, selection.as_ref());
    crate::setup::remember_detached(view, journal.detached)?;
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

#[derive(Default, Serialize)]
struct Edits {
    count: usize,
    at: i64,
    event: String,
    tools: BTreeSet<String>,
}

#[derive(Default, Serialize)]
struct Seen {
    count: usize,
    at: i64,
    ops: BTreeSet<Op>,
    tools: BTreeSet<String>,
    rule: String,
    events: BTreeSet<(String, Op, String)>,
    edits: Edits,
}

impl Seen {
    // Rows arrive newest first. A patch may have multiple different operations
    // on one file. Replaying the same event must not inflate the edit count.
    fn include(&mut self, a: Attempt) {
        if !a.event.is_empty() && !self.events.insert((a.event.clone(), a.op, a.rule.clone())) {
            return;
        }
        if self.count == 0 {
            self.at = a.at;
        }
        // The clients use this field to label the edit in a mixed row. A
        // later delete must not mask an unavailable path, nor can an alias
        // make a separate eligible edit appear impossible to approve.
        if self.count == 0
            || (a.op == Op::Edit && !self.ops.contains(&Op::Edit))
            || (a.locked_edit() && self.edits.count == 0)
        {
            self.rule = a.rule.clone();
        }
        if a.locked_edit() {
            if self.edits.count == 0 {
                self.edits.at = a.at;
                self.edits.event = a.event;
            }
            self.edits.count += 1;
            self.edits.tools.insert(a.tool.clone());
        }
        self.count += 1;
        self.ops.insert(a.op);
        self.tools.insert(a.tool);
    }
}

struct Review {
    id: String,
    scope: String,
    limit: String,
    damaged: bool,
    files: BTreeMap<String, Seen>,
    joined: BTreeMap<String, String>,
}

/// An otherwise empty report needs only an existence check here. Resolve the links once, when building the page.
pub fn has_activity(view: &View, since: i64) -> bool {
    let selection = match Selection::load(view) {
        Ok(Some(selection)) => selection,
        Ok(None) => return false,
        // A damaged selection can hide the only evidence of an approval.
        // The empty-diff shortcut must not turn it into a clean report.
        Err(_) => return true,
    };
    // Let the report surface a damaged approval journal instead of saying nothing happened.
    approval::Journal::load(view, Some(&selection)).has_activity(since)
        || match log(view) {
            Ok(Some(bytes)) => {
                attempts(&bytes).any(|(row, _)| row.is_none_or(|a| a.pending(&selection, since)))
            }
            Ok(None) => false,
            Err(_) => true,
        }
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
    let mut damaged = false;
    for (row, _) in attempts(&bytes) {
        let Some(a) = row else {
            damaged = true;
            continue;
        };
        if !a.pending(selection, since) || (!only.is_empty() && !only.contains(&a.file)) {
            continue;
        }
        files.entry(a.file.clone()).or_default().include(a);
    }
    if damaged && !only.is_empty() {
        return Err(say("blocked-log-damaged", &[]));
    }
    if files.is_empty() && !damaged {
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
    Ok(Some(Review {
        id: review_id(selection, &bytes)?,
        scope: digest(&serde_json::to_vec(selection).map_err(|e| e.to_string())?),
        limit: selection.limit_id(),
        damaged,
        files,
        joined,
    }))
}

struct Offer {
    expected: String,
    draft_key: String,
}

impl Review {
    fn editable(&self, view: &View, file: &str) -> Option<fs::File> {
        if self.damaged || !self.joined.contains_key(file) || self.files.get(file)?.edits.count == 0
        {
            return None;
        }
        guard::may_unlock(view, file).ok()
    }

    fn offer(&self, file: &str, mut handle: fs::File) -> Option<Offer> {
        let via = self.joined.get(file)?;
        let meta = handle.metadata().ok()?;
        let contents = archmap_infra::evidence::digest_exact(&mut handle, meta.len()).ok()?;
        let after = handle.metadata().ok()?;
        if meta.len() != after.len() || meta.modified().ok() != after.modified().ok() {
            return None;
        }
        // Clearing acts on the whole log. A single approval is bound to this
        // file's reviewed events, scope, current link and bytes only.
        let key =
            serde_json::to_vec(&(&self.limit, file, via, self.files.get(file)?, contents)).ok()?;
        // Another file's approval changes the permission snapshot, but not
        // the identity of this unsent note. A draft key never authorizes a write.
        let draft_key = digest(&key);
        let expected = digest(&serde_json::to_vec(&(&self.scope, &draft_key)).ok()?);
        Some(Offer {
            expected,
            draft_key,
        })
    }
}

/// Bound display work independently from the totals and the files eligible for explicit approval.
fn found(
    view: &View,
    selection: &Selection,
    since: i64,
    interactive: bool,
) -> Result<Option<Value>, String> {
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
        if list.len() < LISTED {
            list.push((file, seen, via));
        }
        if connected.len() == LISTED && other.len() == LISTED {
            break;
        }
    }
    let row = |&(file, seen, via): &(&String, &Seen, Option<&String>)| {
        let handle = review.editable(view, file);
        let eligible = handle.is_some();
        let offer = handle
            .filter(|_| interactive)
            .and_then(|h| review.offer(file, h));
        let mut row = json!({
            "file": file, "count": seen.count, "at": seen.at, "ops": seen.ops, "tools": seen.tools,
            "rule": seen.rule, "via": via, "canAllow": if interactive {offer.is_some()} else {eligible},
        });
        if let Some(offer) = offer {
            row["expected"] = offer.expected.into();
            row["draftKey"] = offer.draft_key.into();
        }
        row
    };
    // Bound the work before opening any files. Only the connected list
    // requires reading contents. Parallel batches preserve row order.
    let connected = archmap_infra::parallel::map(&connected, row);
    let other: Vec<_> = other.iter().map(row).collect();
    let mut result = json!({"count": count, "connectedCount": review.joined.len(), "connected": connected, "other": other});
    if review.damaged {
        result["incomplete"] = true.into();
    }
    if interactive {
        result["expected"] = review.id.into();
    }
    Ok(Some(result))
}

/// Losing access to one log must not hide the other. Both the report and the
/// desktop use this view. Only a live review receives action tokens.
pub(crate) struct Snapshot {
    blocked: Result<Option<Value>, String>,
    approvals: approval::Journal,
    since: i64,
}

impl Snapshot {
    pub fn read(view: &View, selection: Option<&Selection>, since: i64, interactive: bool) -> Self {
        let blocked = selection.map_or(Ok(None), |s| found(view, s, since, interactive));
        Self {
            blocked,
            approvals: approval::Journal::load(view, selection),
            since,
        }
    }

    pub fn incomplete(&self) -> bool {
        self.approvals.damaged
            || match &self.blocked {
                Ok(Some(v)) => v["incomplete"] == true,
                Ok(None) => false,
                Err(_) => true,
            }
    }

    pub fn has_undated_grants(&self) -> bool {
        self.approvals.has_gaps()
    }

    pub fn include(self, answer: &mut Value, display: impl Fn(&str) -> String) {
        let unreadable = self.blocked.is_err();
        let mut blocked = self.blocked.ok().flatten().unwrap_or_default();
        for key in ["connected", "other"] {
            for row in blocked
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                row["file"] = display(row["file"].as_str().unwrap_or_default()).into();
            }
        }
        answer["blocked"] = blocked;
        approval::include(answer, &self.approvals, self.since, display);
        let damaged = answer["blocked"]["incomplete"] == true;
        if unreadable || damaged {
            answer["blockedUnreadable"] = true.into();
            let previous = answer["auditWarning"].as_str().unwrap_or_default();
            let warning = if damaged {
                "blocked-log-damaged"
            } else {
                "blocked-read-failed"
            };
            answer["auditWarning"] = format!("{previous} {}", say(warning, &[])).trim().into();
        }
    }
}

pub fn run(view: &View, mut options: Options) -> Result<Value, String> {
    if (options.clear || !options.allow.is_empty())
        && std::env::var_os("ARCHMAP_TASK_REPO").is_some()
    {
        return Err(say("setup-not-in-a-task", &[]));
    }
    if options.expected.is_some() && !options.clear && options.allow.len() != 1 {
        return Err(changed());
    }
    if options.clear {
        clear(view, options.expected.as_deref())?;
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
        let missing = || {
            if options.expected.is_some() {
                changed()
            } else {
                say("blocked-not-offered", &[("file", first)])
            }
        };
        if !location(view)?.is_file() {
            return Err(missing());
        }
        // Check just the requested files under the writer lock. Clearing the log or changing the selection
        // cannot interleave with this approval. Every file must qualify under the original selection.
        let _lock = guard::lock(view)?;
        let selection = Selection::load(view)?.ok_or_else(missing)?;
        let found = review(view, &selection, 0, &options.allow)?.ok_or_else(missing)?;
        let approvals = found.approvals(view, &selection, &options)?;
        Ok(Some(crate::setup::widen(view, selection, approvals)?))
    } else {
        Selection::load(view)
    };
    let mut answer = json!({"allowed": options.allow});
    if let Err(problem) = &selection {
        answer["auditWarning"] = problem.clone().into();
    }
    Snapshot::read(
        view,
        selection.as_ref().ok().and_then(Option::as_ref),
        0,
        true,
    )
    .include(&mut answer, str::to_owned);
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
            .map(|op| {
                let op = if op == "edit" && row["rule"] == "unavailable" {
                    "unavailable"
                } else {
                    op
                };
                say(&format!("viewer-blocked-{op}"), &[])
            })
            .collect();
        let ops = ops.join(&say("list-sep", &[]));
        let mut said = vec![format!(
            "{ops}  {}",
            super::quick::clean(row["file"].as_str().unwrap_or_default())
        )];
        said.push(say("viewer-blocked-times", &[("count", &row["count"])]));
        if let Some(via) = row["via"].as_str() {
            said.push(say(
                "viewer-blocked-via",
                &[("name", &super::quick::clean(via))],
            ));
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
