//! What is being changed in a checkout, and where that falls on the map. Lines come from Git (what is not yet committed,
//! new files in full); the code index says which function each changed line is in; the map says which step owns that
//! function. A change inside a method counts for the method, not also for the class around it. Changes no step owns are
//! "outside the map". Shared by the window (through the host) and by agents (through MCP), so both see the same thing.
use crate::{
    facts::Function,
    map_code::{Graph, Owners},
};
use archmap_core::MapDocument;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::Path,
};

/// Changed lines by repository-relative file, as inclusive ranges. An empty
/// range (n + 1, n) represents a deletion between the surviving lines n and n + 1.
pub type Ranges = HashMap<String, Vec<(u64, u64)>>;
/// A file with no new-side text hunk (deletion, empty file, binary or mode change).
/// Source lines start at one. This marker never owns a function.
pub const FILE_ONLY: (u64, u64) = (0, 0);

#[derive(Default)]
pub struct ChangeSet {
    /// Repository-relative paths and their status: new, deleted or changed.
    pub files: BTreeMap<String, &'static str>,
    pub lines: Ranges,
    /// Entries whose type or permissions cannot be verified by matching bytes.
    pub mode_changes: BTreeSet<String>,
    /// Paths whose staged version is different from the checkout being read.
    pub split_index: BTreeSet<String>,
}

/// One status read for the desktop count, new files and edits that a
/// commit-to-working-tree comparison can miss. Keep Git's literal paths.
#[derive(Default)]
pub struct CheckoutStatus {
    pub branch: Option<String>,
    pub head: Option<String>,
    pub dirty: usize,
    untracked: Vec<String>,
    split: BTreeMap<String, String>,
    // Staged additions that no longer have a working file.
    missing_adds: BTreeSet<String>,
}

impl CheckoutStatus {
    // Porcelain v2 reports the HEAD it compared with the index and worktree.
    // A clean checkout says nothing about a different (or unborn) base.
    fn clean_against(&self, base: &str) -> bool {
        self.dirty == 0
            && self
                .head
                .as_deref()
                .is_some_and(|head| base == "HEAD" || base == head)
    }
}

pub fn checkout_status(repo: &Path) -> Result<CheckoutStatus, String> {
    checkout_status_in(repo, ".")
}

fn checkout_status_in(repo: &Path, folder: &str) -> Result<CheckoutStatus, String> {
    // Porcelain v2 uses checkout-relative paths even with a directory
    // pathspec. Strip exactly Git's package prefix, including its final slash.
    let prefix = if repo.join(".git").exists() {
        String::new()
    } else {
        crate::git::text(repo, &["rev-parse", "--show-prefix"])?
    };
    let raw = crate::git::run(
        repo,
        &[
            "--no-optional-locks",
            "--literal-pathspecs",
            "status",
            "--ignore-submodules=none",
            "--porcelain=v2",
            "--branch",
            "--no-ahead-behind",
            "--no-renames",
            "--untracked-files=all",
            "-z",
            "--",
            folder,
        ],
    )?;
    let raw = std::str::from_utf8(&raw).map_err(|_| "git status: non UTF-8 path")?;
    let mut status = CheckoutStatus::default();
    let mut deleted = std::collections::HashSet::new();
    let invalid = "git status: invalid porcelain record";
    fn local<'a>(name: &'a str, prefix: &str) -> Result<&'a str, &'static str> {
        name.strip_prefix(prefix)
            .filter(|s| !s.is_empty())
            .ok_or("git status: unexpected path")
    }
    for row in raw.split_terminator('\0') {
        if let Some(head) = row.strip_prefix("# branch.oid ") {
            status.head = (head != "(initial)").then(|| head.to_owned());
        } else if let Some(branch) = row.strip_prefix("# branch.head ") {
            status.branch = (branch != "(detached)").then(|| branch.to_owned());
        } else if row.starts_with("# ") {
            continue;
        } else if let Some(path) = row.strip_prefix("? ") {
            status.untracked.push(local(path, &prefix)?.to_owned());
        } else if row.starts_with("1 ") {
            // 1 XY sub mH mI mW hH hI path. Never split the path on spaces.
            let mut fields = row.splitn(9, ' ');
            let xy = fields.nth(1).ok_or(invalid)?.as_bytes();
            let mode = fields.nth(2).ok_or(invalid)?;
            let object = fields.nth(2).ok_or(invalid)?;
            let path = local(fields.next().ok_or(invalid)?, &prefix)?;
            match xy {
                [b'D', b'.'] => {
                    deleted.insert(path);
                }
                [b'.', _] | [_, b'.'] => {}
                [_, _] => {
                    if xy == b"AD" {
                        status.missing_adds.insert(path.to_owned());
                    }
                    status
                        .split
                        .insert(path.to_owned(), format!("{mode}:{object}"));
                }
                _ => return Err(invalid.into()),
            }
            status.dirty += 1;
        } else if row.starts_with("u ") {
            // An unresolved merge has several indexed versions.
            let path = local(row.splitn(11, ' ').nth(10).ok_or(invalid)?, &prefix)?;
            status
                .split
                .insert(path.to_owned(), crate::evidence::digest(row.as_bytes()));
            status.dirty += 1;
        } else {
            return Err(invalid.into());
        }
    }
    // A staged deletion followed by recreating that path has two rows.
    for path in &status.untracked {
        if deleted.contains(path.as_str()) {
            status.split.insert(path.clone(), "deleted".into());
        } else {
            status.dirty += 1;
        }
    }
    Ok(status)
}

/// Git quotes path bytes using C escapes, including octal UTF-8 bytes.
fn unquote(path: &str) -> Option<String> {
    let mut bytes = path.strip_prefix('"')?.strip_suffix('"')?.bytes();
    let mut out = Vec::with_capacity(path.len());
    while let Some(byte) = bytes.next() {
        if byte != b'\\' {
            out.push(byte);
            continue;
        }
        out.push(match bytes.next()? {
            b'a' => 7,
            b'b' => 8,
            b't' => b'\t',
            b'n' => b'\n',
            b'v' => 11,
            b'f' => 12,
            b'r' => b'\r',
            c @ (b'"' | b'\\') => c,
            high @ b'0'..=b'3' => {
                let mid @ b'0'..=b'7' = bytes.next()? else {
                    return None;
                };
                let low @ b'0'..=b'7' = bytes.next()? else {
                    return None;
                };
                (high - b'0') * 64 + (mid - b'0') * 8 + (low - b'0')
            }
            _ => return None,
        });
    }
    String::from_utf8(out).ok()
}

/// The new-side line ranges of a zero-context Git diff, by file.
pub fn diff_ranges(diff: &str) -> Ranges {
    let mut out: Ranges = HashMap::new();
    let mut file: Option<String> = None;
    let mut in_hunk = false;
    for line in diff.lines() {
        if line.starts_with("diff --git ") {
            file = None;
            in_hunk = false;
        } else if !in_hunk && line.starts_with("+++ ") {
            // Git appends a tab after a path containing spaces. Tabs inside
            // names are escaped in a quoted header, never literal separators.
            let path = line[4..].trim_end_matches('\t');
            let decoded;
            let path = if path.starts_with('"') {
                decoded = unquote(path).unwrap_or_default();
                &decoded
            } else {
                path
            };
            file = path.strip_prefix("b/").map(str::to_owned);
        } else if let (Some(f), Some(hunk)) = (&file, line.strip_prefix("@@ ")) {
            in_hunk = true;
            let Some(new) = hunk.split(' ').find_map(|part| part.strip_prefix('+')) else {
                continue;
            };
            let (start, count) = new.split_once(',').unwrap_or((new, "1"));
            let (Ok(start), Ok(count)) = (start.parse::<u64>(), count.parse::<u64>()) else {
                continue;
            };
            let range = if count == 0 {
                (start.saturating_add(1), start)
            } else {
                let start = start.max(1);
                (start, start.saturating_add(count - 1))
            };
            out.entry(f.clone()).or_default().push(range);
        }
    }
    out
}

fn read_diff(dir: &Path, revisions: &[&str], folder: &str) -> Result<ChangeSet, String> {
    let mut args = vec![
        "-c",
        "core.quotePath=false",
        "--no-optional-locks",
        "--literal-pathspecs",
        "diff",
        "--ignore-submodules=none",
        "--submodule=short",
        "--patch-with-raw",
        "--relative",
        "--no-renames",
        "-z",
        "-U0",
        "--inter-hunk-context=0",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
        "--src-prefix=a/",
        "--dst-prefix=b/",
        "--end-of-options",
    ];
    args.extend_from_slice(revisions);
    args.extend(["--", folder]);
    let raw = crate::git::run(dir, &args)?;
    parse_diff(&raw)
}

/// A record from Git's --raw --no-renames -z format. In particular the
/// destination mode is known even when core.filemode ignores on-disk modes.
pub struct RawChange<'a> {
    pub file: &'a str,
    old_mode: &'a str,
    object: &'a str,
    pub mode: &'a str,
    pub state: &'static str,
}

impl RawChange<'_> {
    pub fn plain_content(&self) -> bool {
        matches!(
            (self.old_mode, self.mode),
            ("000000" | "100644", "100644") | ("100755", "100755")
        )
    }
}

pub fn raw_changes(raw: &[u8]) -> Result<Vec<RawChange<'_>>, String> {
    let mut fields = std::str::from_utf8(raw)
        .map_err(|_| "git diff: non UTF-8 path")?
        .split_terminator('\0');
    let mut changes = Vec::new();
    while let Some(header) = fields.next() {
        let invalid = "git diff: invalid raw record";
        let mut parts = header
            .strip_prefix(':')
            .ok_or(invalid)?
            .split_ascii_whitespace();
        let old_mode = parts.next().filter(|s| s.len() == 6).ok_or(invalid)?;
        let mode = parts.next().filter(|s| s.len() == 6).ok_or(invalid)?;
        let object = parts.nth(1).ok_or(invalid)?;
        let state = match parts.next().ok_or(invalid)? {
            "A" => "new",
            "D" => "deleted",
            _ => "changed",
        };
        let file = fields
            .next()
            .filter(|s| !s.is_empty())
            .ok_or("git diff: missing file name")?;
        changes.push(RawChange {
            file,
            old_mode,
            object,
            mode,
            state,
        });
    }
    Ok(changes)
}

// With -z and rename pairing off, each raw record is header NUL path NUL.
// Git emits one extra NUL before the patch. Only the raw records enumerate
// every changed file, including ones for which there is no +++ header.
fn parse_diff(raw: &[u8]) -> Result<ChangeSet, String> {
    if raw.is_empty() {
        return Ok(ChangeSet::default());
    }
    let end = raw
        .windows(2)
        .position(|pair| pair == [0, 0])
        .ok_or("git diff: missing patch separator")?;
    let mut files = BTreeMap::new();
    let mut mode_changes = BTreeSet::new();
    let mut gitlinks = Vec::new();
    for change in raw_changes(&raw[..end])? {
        if change.mode == "160000" {
            gitlinks.push(change.file);
        }
        if !change.plain_content() {
            mode_changes.insert(change.file.to_owned());
        }
        files.insert(change.file.to_owned(), change.state);
    }
    // Non-UTF-8 source lines must not discard the other files' hunks.
    let mut lines = diff_ranges(&String::from_utf8_lossy(&raw[end + 2..]));
    lines.retain(|file, _| files.contains_key(file));
    // A synthetic "Subproject commit" line is not source code in the parent.
    for path in gitlinks {
        lines.remove(path);
    }
    for file in files.keys() {
        if !lines.contains_key(file) {
            lines.insert(file.clone(), vec![FILE_ONLY]);
        }
    }
    Ok(ChangeSet {
        files,
        lines,
        mode_changes,
        split_index: BTreeSet::new(),
    })
}

// A gitlink refers to a checkout, not a single ordinary directory. Include
// the child HEAD and its own pending bytes so repeated edits are not collapsed
// into one "folder" digest. Do not initialize or fetch absent submodules.
fn gitlink_digest(repo: &Path, entry: &RawChange<'_>) -> Result<String, String> {
    use crate::{evidence, git};
    let parent = dunce::canonicalize(repo).map_err(|e| e.to_string())?;
    let path = parent.join(entry.file);
    if !path.join(".git").try_exists().map_err(|e| e.to_string())? {
        return Ok(format!("gitlink:{}", entry.object));
    }
    // Each recursive step must enter a real, distinct descendant checkout.
    let child = dunce::canonicalize(&path).map_err(|e| e.to_string())?;
    if child != path
        || child == parent
        || !child.starts_with(&parent)
        || git::checkout_root(&child)? != child
    {
        return Err(format!("git: invalid nested checkout {}", entry.file));
    }
    let head = git::text(&child, &["rev-parse", "--verify", "HEAD^{commit}"])?;
    let files = working_digests(&child, &head)?;
    if files.is_empty() {
        return Ok(format!("gitlink:{head}"));
    }
    let bytes = serde_json::to_vec(&files).map_err(|e| e.to_string())?;
    Ok(format!("gitlink:{head}:{}", evidence::digest(&bytes)))
}

// Compare working bytes even before the first commit. --cached omits
// intent-to-add files; ls-files includes them even after they were removed.
// Ask Git for its empty tree ID without writing an object or assuming SHA-1.
fn working_raw(repo: &Path, base: &str, folder: &str) -> Result<Vec<u8>, String> {
    use crate::git;
    let empty;
    let base = if base.is_empty() {
        empty = git::text(repo, &["hash-object", "-t", "tree", "--stdin"])?;
        &empty
    } else {
        base
    };
    git::run(
        repo,
        &[
            "--no-optional-locks",
            "--literal-pathspecs",
            "diff",
            "--ignore-submodules=none",
            "--raw",
            "--relative",
            "--no-abbrev",
            "--no-color",
            "--no-renames",
            "--no-ext-diff",
            "-z",
            "--end-of-options",
            base,
            "--",
            folder,
        ],
    )
}

/// Every file that differs from a commit, new files too. Read paths and
/// modes without asking Git to render a patch.
pub fn working_digests(repo: &Path, base: &str) -> Result<BTreeMap<String, String>, String> {
    working_digests_in(repo, base, ".")
}

/// Keep checkout-relative keys for saved Stop state, but never read or hash
/// files in sibling projects. A folder is a literal Git path, not a glob.
pub fn working_digests_in(
    repo: &Path,
    base: &str,
    folder: &str,
) -> Result<BTreeMap<String, String>, String> {
    let folder = if folder.is_empty() { "." } else { folder };
    collect_digests(repo, base, folder, checkout_status_in(repo, folder)?)
}

/// Keep the Stop baseline and the files in the same status observation. A
/// clean checkout needs neither a separate rev-parse nor a second diff.
pub fn current_digests_in(
    repo: &Path,
    folder: &str,
) -> Result<(String, BTreeMap<String, String>), String> {
    let folder = if folder.is_empty() { "." } else { folder };
    let status = checkout_status_in(repo, folder)?;
    let head = status
        .head
        .clone()
        .ok_or_else(|| crate::i18n::say("report-no-first-commit", &[]))?;
    let files = collect_digests(repo, &head, folder, status)?;
    Ok((head, files))
}

fn collect_digests(
    repo: &Path,
    base: &str,
    folder: &str,
    status: CheckoutStatus,
) -> Result<BTreeMap<String, String>, String> {
    use crate::{evidence, git};
    use std::fs;
    if status.clean_against(base) {
        return Ok(BTreeMap::new());
    }
    let tracked = working_raw(repo, base, folder)?;
    let content = |name: &str, mode: Option<&str>| -> Result<String, String> {
        let path = repo.join(name);
        match fs::symlink_metadata(&path) {
            Ok(m) if m.is_file() => {
                let hash = git::digest_file(&path)?;
                if mode.map_or_else(|| git::executable(&m), |m| m == "100755") {
                    Ok(format!("executable:{hash}"))
                } else {
                    Ok(hash)
                }
            }
            Ok(m) if m.is_symlink() => fs::read_link(&path)
                .map(|to| {
                    format!(
                        "link:{}",
                        evidence::digest(to.as_os_str().as_encoded_bytes())
                    )
                })
                .map_err(|e| e.to_string()),
            Ok(_) => Ok("folder".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok("deleted".into()),
            Err(e) => Err(e.to_string()),
        }
    };
    let mut files = BTreeMap::new();
    for entry in raw_changes(&tracked)? {
        // A removed directory may have become a file or a link. Do not
        // traverse it to hash a deleted child. A replacement is listed below.
        let digest = if entry.state == "deleted" || status.missing_adds.contains(entry.file) {
            "deleted".into()
        } else if entry.mode == "160000" {
            gitlink_digest(repo, &entry)?
        } else {
            content(entry.file, Some(entry.mode))?
        };
        files.insert(entry.file.to_owned(), digest);
    }
    for name in status.untracked {
        let hash = content(&name, None)?;
        files.insert(name, hash);
    }
    for (name, staged) in status.split {
        let absent = status.missing_adds.contains(&name);
        let value = files.entry(name).or_insert_with(|| {
            if absent {
                "deleted".into()
            } else {
                String::new()
            }
        });
        *value = format!("index:{staged}:{value}");
    }
    Ok(files)
}

/// Lines changed in a checkout since a commit.
pub fn diff(dir: &Path, base: &str) -> Ranges {
    read_diff(dir, &[base], ".")
        .map(|d| d.lines)
        .unwrap_or_default()
}

/// Lines a range of commits changed (what a pull brought in), as they are in the later commit.
pub fn between(dir: &Path, from: &str, to: &str) -> Ranges {
    read_diff(dir, &[from, to], ".")
        .map(|d| d.lines)
        .unwrap_or_default()
}

/// Compare both file status and hunks to the same revision, plus untracked files.
pub fn working_since(repo: &Path, base: &str) -> Result<ChangeSet, String> {
    working_since_in(repo, base, ".")
}

/// Limit status and patches at the Git boundary. Filtering a checkout-wide
/// diff afterwards would still let an unreadable sibling break the report.
pub fn working_since_in(repo: &Path, base: &str, folder: &str) -> Result<ChangeSet, String> {
    let folder = if folder.is_empty() { "." } else { folder };
    let status = checkout_status_in(repo, folder)?;
    if status.clean_against(base) {
        return Ok(ChangeSet::default());
    }
    let mut out = read_diff(repo, &[base], folder)?;
    for file in status.untracked {
        out.files
            .entry(file.clone())
            .and_modify(|s| *s = "changed")
            .or_insert("new");
        out.lines.insert(file, vec![(1, u64::MAX)]);
    }
    for file in status.split.into_keys() {
        // An index-only hunk has no line in the working copy's code index.
        let kind = if status.missing_adds.contains(&file) {
            "new"
        } else {
            "changed"
        };
        out.files.entry(file.clone()).or_insert(kind);
        out.lines
            .entry(file.clone())
            .or_insert_with(|| vec![FILE_ONLY]);
        out.split_index.insert(file);
    }
    Ok(out)
}

fn unborn_files(repo: &Path) -> Result<Ranges, String> {
    let mut lines = Ranges::new();
    for change in raw_changes(&working_raw(repo, "", ".")?)? {
        let range = if change.mode == "160000" {
            FILE_ONLY
        } else {
            (1, u64::MAX)
        };
        lines.insert(change.file.to_owned(), vec![range]);
    }
    let status = checkout_status(repo)?;
    for file in status.untracked {
        lines.insert(file, vec![(1, u64::MAX)]);
    }
    for file in status.split.into_keys() {
        lines.entry(file).or_insert_with(|| vec![FILE_ONLY]);
    }
    Ok(lines)
}

/// Everything not yet committed, including staged files before the first commit.
pub fn try_uncommitted(repo: &Path) -> Result<Ranges, String> {
    match working_since(repo, "HEAD") {
        Ok(set) => Ok(set.lines),
        Err(error) => {
            // Only an unborn branch has no baseline. Never turn a failed diff
            // against a real commit into a clean result.
            if crate::git::text(repo, &["rev-parse", "--revs-only", "HEAD"]).as_deref() != Ok("")
                || crate::git::run(repo, &["symbolic-ref", "-q", "HEAD"]).is_err()
            {
                return Err(error);
            }
            unborn_files(repo)
        }
    }
}

pub fn uncommitted(repo: &Path) -> Ranges {
    try_uncommitted(repo).unwrap_or_default()
}

/// A function a change falls in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Touched {
    pub name: String,
    pub file: String,
    pub line: u64,
    pub end_line: u64,
}

/// Changes by the steps that own them, and the files with changes no step owns.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ByStep {
    pub steps: BTreeMap<String, Vec<Touched>>,
    pub outside: Vec<String>,
}

/// Resolve each changed line to its innermost definitions. A single Git hunk
/// can cross a method boundary or include lines outside every definition.
/// The drill view uses the same rule with only the spans on its layer.
pub fn touched_spans(spans: &[(u64, u64)], ranges: &[(u64, u64)]) -> (BTreeSet<(u64, u64)>, bool) {
    use std::cmp::Reverse;

    let mut found = BTreeSet::new();
    let mut loose = ranges.contains(&FILE_ONLY);
    let mut select = |active: &BTreeSet<(Reverse<u64>, u64)>, gap: Option<u64>| {
        // Later starts first, shorter first for equal starts. A span contains
        // another active span iff a previous distinct span ends no later.
        let mut earliest = None;
        for &(Reverse(line), end) in active {
            // A surviving definition that starts just after a deletion
            // is adjacent to the gap, not an owner of the removed code.
            if gap == Some(line) {
                continue;
            }
            if earliest.is_none_or(|earlier| end < earlier) {
                earliest = Some(end);
                found.insert((line, end));
            }
        }
        loose |= earliest.is_none();
    };

    // An untracked file changes in full, including a class's own lines.
    // Sweep through the last known definition just as for a staged addition,
    // without inventing trailing lines or reading untracked file contents.
    let whole = (1, u64::MAX);
    let known_end = ranges
        .contains(&whole)
        .then(|| spans.iter().map(|s| s.1).max().unwrap_or(1).max(1));
    // Sweep only boundaries. End events are at the first excluded line.
    #[derive(Clone, Copy)]
    enum Event {
        Hunk(bool),
        Definition(bool, (Reverse<u64>, u64)),
        Deletion,
    }
    let mut events = Vec::new();
    let (mut first, mut last) = (u64::MAX, 0);
    for &(a, b) in ranges {
        if a.checked_sub(1) == Some(b) {
            first = first.min(a);
            last = last.max(a);
            events.push((a, Event::Deletion));
            continue;
        }
        if (a, b) == FILE_ONLY || a > b {
            continue;
        }
        let b = if (a, b) == whole {
            known_end.unwrap_or(b)
        } else {
            b
        };
        first = first.min(a);
        last = last.max(b);
        events.push((a, Event::Hunk(true)));
        if let Some(after) = b.checked_add(1) {
            events.push((after, Event::Hunk(false)));
        }
    }
    if !events.is_empty() {
        for &(line, end) in spans {
            if line > last || end < first {
                continue;
            }
            let span = (Reverse(line), end);
            events.push((line, Event::Definition(true, span)));
            if let Some(after) = end.checked_add(1) {
                events.push((after, Event::Definition(false, span)));
            }
        }
        events.sort_unstable_by_key(|e| e.0);
        let mut active = BTreeSet::new();
        let mut depth = 0usize;
        for group in events.chunk_by(|a, b| a.0 == b.0) {
            let mut deletion = false;
            for &(_, event) in group {
                match event {
                    Event::Hunk(true) => depth += 1,
                    Event::Hunk(false) => depth -= 1,
                    Event::Definition(true, s) => {
                        active.insert(s);
                    }
                    Event::Definition(false, s) => {
                        active.remove(&s);
                    }
                    Event::Deletion => deletion = true,
                }
            }
            if depth > 0 {
                select(&active, None);
            }
            if deletion {
                select(&active, Some(group[0].0));
            }
        }
    }
    (found, loose)
}

/// Preserve source order and all aliases that share a definition.
pub fn innermost<'a>(
    functions: &'a [Function],
    ranges: &[(u64, u64)],
) -> (Vec<&'a Function>, bool) {
    let spans: Vec<_> = functions
        .iter()
        .map(|f| (f.line, f.end_line.max(f.line)))
        .collect();
    let (hits, loose) = touched_spans(&spans, ranges);
    let found = functions
        .iter()
        .zip(spans)
        .filter_map(|(f, span)| hits.contains(&span).then_some(f))
        .collect();
    (found, loose)
}
/// Where the changes fall on the map. `root` is the map's code root relative to the repository ("" for the repository).
pub fn by_step(
    doc: &MapDocument,
    root: &str,
    index: &dyn Graph,
    changed: &Ranges,
) -> Result<ByStep, String> {
    let owners = Owners::of_map(doc, root, index)?;
    let mut steps: BTreeMap<String, Vec<Touched>> = BTreeMap::new();
    let mut outside = BTreeSet::new();
    let mut files: Vec<&String> = changed.keys().collect();
    files.sort();
    for file in files {
        let ranges = &changed[file];
        let functions = if ranges == &[FILE_ONLY] {
            Vec::new()
        } else {
            index.functions_in(file)?
        };
        let (touched, loose) = innermost(&functions, ranges);
        let file_owners = owners.of_file(file);
        for f in touched {
            let by = owners.of(f);
            if by.is_empty() {
                outside.insert(file.clone());
            }
            for step in by {
                steps.entry(step).or_default().push(Touched {
                    name: f.name.clone(),
                    file: f.file.clone(),
                    line: f.line,
                    end_line: f.end_line,
                });
            }
        }
        // Changes outside any function (top-level code, a new file the index has not read) belong to steps that own the
        // file whole, or are outside the map.
        if loose {
            if file_owners.is_empty() {
                outside.insert(file.clone());
            }
            for step in file_owners {
                let list = steps.entry(step.clone()).or_default();
                if !list.iter().any(|t| t.file == *file && t.name.is_empty()) {
                    list.push(Touched {
                        name: String::new(),
                        file: file.clone(),
                        line: 0,
                        end_line: 0,
                    });
                }
            }
        }
    }
    Ok(ByStep {
        steps,
        outside: outside.into_iter().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::End;

    #[test]
    fn clean_status_only_covers_its_own_head_and_the_selected_package() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(tmp.path()).unwrap();
        let git = |args: &[&str]| crate::git::run(&repo, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        let folder = "pkg[0]";
        let path = "pkg[0]/pay.py";
        std::fs::create_dir(repo.join(folder)).unwrap();
        assert!(current_digests_in(&repo, folder).is_err());
        let commit = |text: &str| {
            std::fs::write(repo.join(path), text).unwrap();
            git(&["add", "-A"]);
            git(&[
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "-qm",
                text,
            ]);
            crate::git::text(&repo, &["rev-parse", "HEAD"]).unwrap()
        };
        let first = commit("one");
        let second = commit("two");
        std::fs::write(repo.join("unrelated.txt"), "outside").unwrap();
        let (head, clean) = current_digests_in(&repo, folder).unwrap();
        assert_eq!(head, second);
        assert!(clean.is_empty());
        assert!(working_since_in(&repo, &head, folder)
            .unwrap()
            .files
            .is_empty());
        assert!(working_since_in(&repo, "not-a-revision", folder).is_err());
        assert_eq!(
            working_since_in(&repo, &first, folder).unwrap().files[path],
            "changed"
        );
        let since = working_digests_in(&repo, &first, folder).unwrap();
        assert_eq!(since.len(), 1);
        assert_eq!(since[path], crate::evidence::digest(b"two"));
        std::fs::write(repo.join(path), "third").unwrap();
        let (observed, dirty) = current_digests_in(&repo, folder).unwrap();
        assert_eq!(observed, second);
        assert_eq!(dirty[path], crate::evidence::digest(b"third"));
    }

    #[test]
    fn package_status_hunks_and_fingerprints_agree_even_for_index_only_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = dunce::canonicalize(tmp.path()).unwrap();
        let pkg = repo.join("packages/购物 cart");
        std::fs::create_dir_all(&pkg).unwrap();
        let git = |args: &[&str]| crate::git::run(&repo, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        git(&["config", "core.autocrlf", "false"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        std::fs::write(pkg.join("index.py"), "base\n").unwrap();
        std::fs::write(pkg.join("work.py"), "top\nbase\n").unwrap();
        std::fs::write(repo.join("work.py"), "other project\n").unwrap();
        git(&["add", "-A"]);
        let unborn = try_uncommitted(&pkg).unwrap();
        assert_eq!(unborn.len(), 2, "{unborn:?}");
        assert!(unborn.contains_key("index.py"));
        git(&[
            "-c",
            "user.name=test",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::write(pkg.join("index.py"), "staged\n").unwrap();
        git(&["add", "-A"]);
        std::fs::write(pkg.join("index.py"), "base\n").unwrap();
        std::fs::write(pkg.join("work.py"), "top\nchanged\n").unwrap();
        std::fs::write(pkg.join("new file.py"), "new\n").unwrap();
        std::fs::write(repo.join("work.py"), "outside\n").unwrap();
        std::fs::write(repo.join("other.txt"), "outside\n").unwrap();
        assert_eq!(checkout_status(&repo).unwrap().dirty, 5);
        assert_eq!(checkout_status(&pkg).unwrap().dirty, 3);
        let changed = working_since(&pkg, "HEAD").unwrap();
        assert_eq!(changed.files.len(), 3);
        assert_eq!(changed.lines["work.py"], [(2, 2)]);
        assert_eq!(changed.lines["index.py"], [FILE_ONLY]);
        assert!(changed.split_index.contains("index.py"));
        assert_eq!(changed.files["new file.py"], "new");
        let digests = working_digests(&pkg, "HEAD").unwrap();
        assert_eq!(
            digests.keys().collect::<Vec<_>>(),
            changed.files.keys().collect::<Vec<_>>()
        );
        assert_eq!(
            digests["work.py"],
            crate::evidence::digest(b"top\nchanged\n")
        );
    }

    #[test]
    fn diverging_index_entries_keep_literal_paths_and_do_not_invent_working_hunks() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let run = |args: &[&str]| crate::git::run(dir, args).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        run(&["init", "-q", "-b", "main"]);
        run(&["config", "core.autocrlf", "false"]);
        run(&["config", "core.hooksPath", ".git/hooks"]);
        run(&["config", "status.showUntrackedFiles", "no"]);
        for name in [" 账 单", "both", "removed", "staged", "open"] {
            write(name, "base\n");
        }
        run(&["add", "-A"]);
        run(&[
            "-c",
            "user.name=fixture",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        for name in [" 账 单", "both", "index only", "staged"] {
            write(name, "staged\n");
        }
        std::fs::remove_file(dir.join("removed")).unwrap();
        run(&["add", "-A"]);
        write(" 账 单", "base\n");
        write("both", "visible\n");
        write("removed", "replacement\n");
        write("open", "visible\n");
        write("new file", "new\n");
        std::fs::remove_file(dir.join("index only")).unwrap();
        let index = run(&["write-tree"]);
        let status = checkout_status(dir).unwrap();
        let change = working_since(dir, "HEAD").unwrap();
        assert_eq!(status.dirty, 7);
        assert_eq!(status.dirty, change.files.len());
        assert_eq!(change.lines[" 账 单"], [FILE_ONLY]);
        assert_eq!(change.lines["index only"], [FILE_ONLY]);
        assert_eq!(change.files["index only"], "new");
        assert_eq!(change.lines["both"], [(1, 1)]);
        assert_eq!(change.lines["staged"], [(1, 1)]);
        assert_eq!(change.lines["new file"], [(1, u64::MAX)]);
        assert_eq!(change.files["removed"], "changed");
        assert_eq!(
            change.split_index,
            BTreeSet::from([
                " 账 单".into(),
                "both".into(),
                "index only".into(),
                "removed".into()
            ])
        );
        let first = working_digests(dir, "HEAD").unwrap();
        assert!(first.keys().eq(change.files.keys()));
        assert_eq!(run(&["write-tree"]), index);
        // No new visible bytes, but the contents prepared for commit changed.
        write("both", "second staged\n");
        run(&["add", "--", "both"]);
        write("both", "visible\n");
        let next = working_digests(dir, "HEAD").unwrap();
        assert_ne!(first["both"], next["both"]);
        assert_eq!(first["open"], next["open"]);
        assert_eq!(first["staged"], next["staged"]);
    }

    #[test]
    fn a_hidden_submodule_is_still_checked_and_successive_edits_have_distinct_digests() {
        use crate::git;
        use std::fs;
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let name = "lib orders";
        let child = repo.join(name);
        fs::create_dir(&child).unwrap();
        let nested = child.join("x.txt");
        let commit = |dir: &Path| {
            git::run(dir, &["add", "-A"]).unwrap();
            git::run(
                dir,
                &[
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=t@example.invalid",
                    "-c",
                    "commit.gpgSign=false",
                    "commit",
                    "-qm",
                    "change",
                ],
            )
            .unwrap();
        };
        for dir in [repo, child.as_path()] {
            git::run(dir, &["init", "-q", "-b", "main"]).unwrap();
            git::run(dir, &["config", "core.hooksPath", ".git/hooks"]).unwrap();
        }
        fs::write(&nested, "original").unwrap();
        commit(&child);
        fs::write(
            repo.join(".gitmodules"),
            "[submodule \"orders\"]\npath = lib orders\nurl = ./orders\nignore = all\n",
        )
        .unwrap();
        commit(repo);
        git::run(repo, &["config", "diff.ignoreSubmodules", "all"]).unwrap();
        assert!(git::is_clean(repo).unwrap());
        let digest = || working_digests(repo, "HEAD").unwrap()[name].clone();
        fs::write(&nested, "first").unwrap();
        let first = digest();
        assert!(!git::is_clean(repo).unwrap());
        assert_eq!(checkout_status(repo).unwrap().dirty, 1);
        let changes = working_since(repo, "HEAD").unwrap();
        assert_eq!(changes.files[name], "changed");
        assert_eq!(changes.lines[name], [FILE_ONLY]);
        assert!(changes.mode_changes.contains(name));
        fs::write(&nested, "second").unwrap();
        let second = digest();
        assert_ne!(first, second);
        assert_eq!(second, digest());
        commit(&child);
        let committed = digest();
        assert_ne!(second, committed);
        let head = git::text(&child, &["rev-parse", "HEAD"]).unwrap();
        git::run(
            repo,
            &["update-index", "--cacheinfo", "160000", &head, name],
        )
        .unwrap();
        let index = git::run(repo, &["write-tree"]).unwrap();
        assert_eq!(digest(), committed);
        fs::write(child.join("unknown"), "new").unwrap();
        assert_ne!(digest(), committed);
        assert!(working_since(repo, "HEAD")
            .unwrap()
            .split_index
            .contains(name));
        assert_eq!(git::run(repo, &["write-tree"]).unwrap(), index);
        assert_eq!(
            git::text(repo, &["config", "diff.ignoreSubmodules"]).unwrap(),
            "all"
        );
    }

    #[test]
    fn an_unborn_checkout_counts_intent_to_add_only_while_the_file_exists() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| crate::git::run(repo, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        for (file, bytes) in [("empty", ""), ("kept", "content"), ("gone", "placeholder")] {
            std::fs::write(repo.join(file), bytes).unwrap();
        }
        git(&["add", "--intent-to-add", "--", "."]);
        std::fs::remove_file(repo.join("gone")).unwrap();
        let index = git(&["ls-files", "--stage", "-z"]);
        let objects = git(&["count-objects"]);
        let first = working_digests(repo, "").unwrap();
        assert_eq!(
            first.keys().map(String::as_str).collect::<Vec<_>>(),
            ["empty", "kept"]
        );
        let changes = try_uncommitted(repo).unwrap();
        assert!(changes.contains_key("kept") && changes.contains_key("empty"));
        assert!(!changes.contains_key("gone"));
        std::fs::write(repo.join("kept"), "a different value").unwrap();
        let next = working_digests(repo, "").unwrap();
        assert_ne!(first["kept"], next["kept"]);
        assert_eq!(first["empty"], next["empty"]);
        assert_eq!(index, git(&["ls-files", "--stage", "-z"]));
        assert_eq!(objects, git(&["count-objects"]));
    }

    #[test]
    fn an_unborn_staged_child_may_be_replaced_by_a_file_at_its_parent() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let dir = repo.join("folder");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("staged"), "child").unwrap();
        crate::git::run(repo, &["init", "-q"]).unwrap();
        crate::git::run(repo, &["add", "folder"]).unwrap();
        std::fs::remove_file(dir.join("staged")).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        std::fs::write(&dir, "instead").unwrap();
        let files = working_digests(repo, "").unwrap();
        assert_eq!(files["folder"], crate::git::digest_file(&dir).unwrap());
        assert!(files["folder/staged"].ends_with(":deleted"));
    }

    #[test]
    fn fingerprints_include_unborn_files_and_deleted_children_without_following_replacements() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| crate::git::run(repo, args).unwrap();
        git(&["init", "-qb", "main"]);
        git(&["config", "core.hooksPath", ".git/hooks"]);
        git(&["config", "color.ui", "always"]);
        std::fs::create_dir(repo.join("folder")).unwrap();
        std::fs::write(repo.join("folder/file"), "first").unwrap();
        git(&["add", "."]);
        std::fs::write(repo.join("draft"), "not added").unwrap();
        let unborn = working_digests(repo, "").unwrap();
        assert_eq!(unborn.len(), 2);
        assert_eq!(
            unborn["folder/file"],
            crate::git::digest_file(&repo.join("folder/file")).unwrap()
        );
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::remove_file(repo.join("folder/file")).unwrap();
        std::fs::remove_dir(repo.join("folder")).unwrap();
        std::fs::write(repo.join("folder"), "replacement").unwrap();
        let after = working_digests(repo, "HEAD").unwrap();
        assert_eq!(after["folder/file"], "deleted");
        assert_eq!(after["draft"], unborn["draft"]);
        assert_eq!(
            after["folder"],
            crate::git::digest_file(&repo.join("folder")).unwrap()
        );
    }

    #[test]
    fn all_paths_survive_without_a_text_hunk_and_renames_count_both_ends() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| crate::git::run(repo, args).unwrap();
        git(&["init", "-q"]);
        std::fs::write(repo.join("gone.py"), b"print(1)\n").unwrap();
        std::fs::write(repo.join("old.bin"), b"\0old").unwrap();
        std::fs::write(repo.join("before"), b"unchanged").unwrap();
        git(&["add", "-A"]);
        std::fs::write(repo.join("new"), b"new").unwrap();
        assert_eq!(try_uncommitted(repo).unwrap().len(), 4);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        git(&["mv", "before", "after"]);
        std::fs::remove_file(repo.join("gone.py")).unwrap();
        std::fs::write(repo.join("old.bin"), b"\0next").unwrap();
        std::fs::write(repo.join("empty"), b"").unwrap();
        git(&["add", "empty"]);
        let set = working_since(repo, "HEAD").unwrap();
        assert_eq!(set.files.len(), 6);
        assert_eq!(set.lines.len(), 6);
        for (file, state) in [
            ("gone.py", "deleted"),
            ("old.bin", "changed"),
            ("before", "deleted"),
            ("after", "new"),
            ("empty", "new"),
            ("new", "new"),
        ] {
            assert_eq!(set.files[file], state);
        }
        for file in ["gone.py", "old.bin", "before", "empty"] {
            assert_eq!(set.lines[file], [FILE_ONLY]);
        }
        assert_eq!(set.lines["after"], [(1, 1)]);
        assert!(working_since(repo, "absent-revision").is_err());
        git(&["add", "-A"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "changes",
        ]);
        let pulled = between(repo, "HEAD~1", "HEAD");
        assert_eq!(pulled["gone.py"], [FILE_ONLY]);
        assert_eq!(pulled["old.bin"], [FILE_ONLY]);
        assert_eq!(pulled.len(), 6);
    }

    #[test]
    fn malformed_file_records_fail_instead_of_shifting_later_file_names() {
        assert!(parse_diff(b":A\0bad\xff\0:M\0good\0\0patch").is_err());
        assert!(parse_diff(b":A\0\0patch").is_err());
        assert!(parse_diff(b":A\0file").is_err());
    }

    #[test]
    fn paths_and_source_lines_in_a_hunk_cannot_replace_the_current_file() {
        let patch = "+++ b/space name.py\t\n@@ -1 +1 @@\n+++ b/other.py\n@@ -5 +5 @@\n\
                     diff --git a/x b/x\n+++ \"b/quoted\\tfile.c\"\n@@ -9 +9 @@\n";
        let ranges = diff_ranges(patch);
        assert_eq!(ranges["space name.py"], [(1, 1), (5, 5)]);
        assert_eq!(ranges["quoted\tfile.c"], [(9, 9)]);
        assert_eq!(ranges.len(), 2);
    }

    #[test]
    fn pure_deletions_touch_only_definitions_spanning_the_gap() {
        let hits = |after: u64, spans: &[(u64, u64)]| {
            let patch = format!(
                "+++ b/file.py\n@@ -{},2 +{after},0 @@\n-old\n-body\n",
                after + 1
            );
            touched_spans(spans, &diff_ranges(&patch)["file.py"])
        };
        let adjacent = [(1, 2), (3, 4)];
        for at in [0, 2, 4] {
            assert_eq!(hits(at, &adjacent), (BTreeSet::new(), true), "after {at}");
        }
        assert_eq!(hits(1, &adjacent), (BTreeSet::from([(1, 2)]), false));
        let nested = [(1, 9), (2, 4), (5, 7)];
        assert_eq!(hits(4, &nested), (BTreeSet::from([(1, 9)]), false));
        assert_eq!(hits(5, &nested), (BTreeSet::from([(5, 7)]), false));
    }

    #[test]
    fn removing_one_function_leaves_its_neighbours_untouched_in_git() {
        let repo = tempfile::tempdir().unwrap();
        let dir = repo.path();
        let file = dir.join("work.py");
        let run = |args: &[&str]| crate::git::run(dir, args).unwrap();
        run(&["init", "-qb", "main"]);
        std::fs::write(
            &file,
            "def a():\n    pass\ndef b():\n    pass\ndef c():\n    pass\n",
        )
        .unwrap();
        run(&["add", "work.py"]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::write(&file, "def a():\n    pass\ndef c():\n    pass\n").unwrap();
        for staged in [false, true] {
            if staged {
                run(&["add", "work.py"]);
            }
            let diff = try_uncommitted(dir).unwrap();
            assert_eq!(
                touched_spans(&[(1, 2), (3, 4)], &diff["work.py"]),
                (BTreeSet::new(), true)
            );
        }
    }

    #[test]
    fn quoted_git_names_keep_their_own_hunks() {
        let patch = "+++ \"b/\\346\\224\\257\\344\\273\\230\\007\\v.py\"\n@@ -2 +2 @@\n";
        let ranges = diff_ranges(patch);
        assert_eq!(ranges.get("支付\x07\x0b.py"), Some(&vec![(2, 2)]));
    }

    #[test]
    fn a_diff_gives_the_new_lines_of_each_file() {
        let diff = "diff --git a/src/orders.py b/src/orders.py
--- a/src/orders.py
+++ b/src/orders.py
@@ -5,2 +5,3 @@ def create
+x
@@ -30,0 +31 @@
+y
diff --git a/src/gone.py b/src/gone.py
--- a/src/gone.py
+++ /dev/null
@@ -1,3 +0,0 @@
";
        let ranges = diff_ranges(diff);
        assert_eq!(ranges["src/orders.py"], [(5, 7), (31, 31)]);
        assert!(!ranges.contains_key("src/gone.py"));
    }

    struct Fake(Vec<Function>);
    impl Graph for Fake {
        fn find(&self, file: &str, name: &str) -> Result<Vec<Function>, String> {
            Ok(self
                .0
                .iter()
                .filter(|f| f.file == file && f.name == name)
                .cloned()
                .collect())
        }
        fn functions_in(&self, file: &str) -> Result<Vec<Function>, String> {
            Ok(self.0.iter().filter(|f| f.file == file).cloned().collect())
        }
        fn calls_of(&self, _: &str) -> Result<(Vec<End>, Vec<End>), String> {
            Ok((Vec::new(), Vec::new()))
        }
        fn callers_count(&self, _: &str) -> Result<usize, String> {
            Ok(0)
        }
    }

    fn f(name: &str, file: &str, line: u64, end: u64) -> Function {
        Function {
            key: format!("{file}:{name}"),
            name: name.into(),
            file: file.into(),
            kind: "function".into(),
            line,
            end_line: end,
            linked: true,
        }
    }

    #[test]
    fn staging_a_new_file_keeps_the_same_class_and_method_owners() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| crate::git::run(repo, args).unwrap();
        git(&["init", "-q"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "--allow-empty",
            "-qm",
            "base",
        ]);
        std::fs::write(
            repo.join("a.py"),
            "class A:\n    n = 1\n    def get(self):\n        return self.n\n",
        )
        .unwrap();
        let definitions = [f("A", "a.py", 1, 4), f("A.get", "a.py", 3, 4)];
        let read = || {
            let ranges = try_uncommitted(repo).unwrap();
            let (hits, loose) = innermost(&definitions, &ranges["a.py"]);
            (hits.into_iter().map(|h| h.line).collect::<Vec<_>>(), loose)
        };
        let before = read();
        git(&["add", "a.py"]);
        let after = read();
        assert_eq!(before, after);
        assert_eq!(after, (vec![1, 3], false));
    }

    #[test]
    fn display_context_cannot_turn_untouched_lines_into_changes() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| crate::git::run(repo, args).unwrap();
        git(&["init", "-q"]);
        git(&["config", "diff.interHunkContext", "10"]);
        std::fs::write(repo.join("steps"), "a\nb\nc\nd\ne\n").unwrap();
        git(&["add", "steps"]);
        git(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::write(repo.join("steps"), "first\nb\nc\nd\nlast\n").unwrap();
        assert_eq!(try_uncommitted(repo).unwrap()["steps"], [(1, 1), (5, 5)]);
    }

    #[test]
    fn innermost_keeps_equal_and_crossing_spans_and_handles_each_hunk_independently() {
        let functions = [
            f("outer", "a", 1, 80),
            f("one", "a", 5, 8),
            f("alias", "a", 5, 8),
            f("overlap", "a", 7, 9),
            f("tail", "a", 12, 0),
        ];
        let names = |ranges: &[(u64, u64)]| {
            let (hits, loose) = innermost(&functions, ranges);
            (
                hits.into_iter()
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>(),
                loose,
            )
        };
        assert_eq!(
            names(&[(1, u64::MAX)]),
            (vec!["outer", "one", "alias", "overlap", "tail"], false)
        );
        assert_eq!(names(&[(1, u64::MAX)]), names(&[(1, 80)]));
        assert_eq!(
            touched_spans(&[], &[(1, u64::MAX)]),
            (BTreeSet::new(), true)
        );
        assert_eq!(
            names(&[(1, 2), (5, 6), (6, 6), (90, 91)]),
            (vec!["outer", "one", "alias"], true)
        );
        assert_eq!(names(&[FILE_ONLY]), (vec![], true));
    }

    #[test]
    fn a_single_hunk_can_touch_a_container_a_method_and_unowned_lines() {
        let definitions = [
            f("outer", "a", 4, 18),
            f("one", "a", 5, 8),
            f("alias", "a", 5, 8),
            f("two", "a", 9, 12),
        ];
        let names = |a, b| {
            let (hits, loose) = innermost(&definitions, &[(a, b)]);
            (
                hits.into_iter()
                    .map(|f| f.name.as_str())
                    .collect::<Vec<_>>(),
                loose,
            )
        };
        assert_eq!(names(3, 6), (vec!["outer", "one", "alias"], true));
        assert_eq!(names(5, 12), (vec!["one", "alias", "two"], false));
        assert_eq!(names(8, 13), (vec!["outer", "one", "alias", "two"], false));
        assert_eq!(names(15, 19), (vec!["outer"], true));
    }

    #[test]
    fn interval_sweep_agrees_with_line_by_line_ownership() {
        let spans = [(1, 6), (1, 4), (2, 4), (2, 4), (4, 7), (9, 9), (9, 11)];
        for first in 1..=12 {
            for last in first..=12 {
                for other in 1..=12 {
                    let ranges = [(first, last), (other, other + 1)];
                    let mut found = BTreeSet::new();
                    let mut loose = false;
                    for line in (first..=last).chain(other..=other + 1) {
                        let covering: Vec<_> = spans
                            .iter()
                            .copied()
                            .filter(|&(a, b)| a <= line && line <= b)
                            .collect();
                        loose |= covering.is_empty();
                        for &(a, b) in &covering {
                            if !covering
                                .iter()
                                .any(|&(c, d)| a <= c && d <= b && (c, d) != (a, b))
                            {
                                found.insert((a, b));
                            }
                        }
                    }
                    assert_eq!(touched_spans(&spans, &ranges), (found, loose), "{ranges:?}");
                }
            }
        }
    }

    #[test]
    fn changes_fall_on_the_steps_that_own_them_and_the_rest_is_outside() {
        let fake = Fake(vec![
            f("create", "src/orders.py", 1, 5),
            f("total", "src/orders.py", 7, 10),
            f("Order", "src/orders.py", 12, 30),
            f("Order.pay", "src/orders.py", 14, 20),
            f("save", "src/store.py", 1, 4),
        ]);
        let doc: MapDocument = serde_json::from_value(serde_json::json!({
            "project": "shop",
            "stages": [{"id": "A", "nodes": [
                {"id": "A1", "title": "创建", "code": ["src/orders.py:create"]},
                {"id": "A2", "title": "付款", "code": ["src/orders.py:Order.pay"]},
            ]}, {"id": "B", "nodes": [
                {"id": "B1", "title": "入口", "code": ["src/app.py"]},
            ]}],
        }))
        .unwrap();
        let mut changed = Ranges::new();
        changed.insert("src/orders.py".into(), vec![(3, 3), (15, 15)]);
        changed.insert("src/store.py".into(), vec![(2, 2)]);
        changed.insert("src/app.py".into(), vec![(1, 1)]);
        let found = by_step(&doc, "", &fake, &changed).unwrap();
        let names = |id: &str| {
            found.steps[id]
                .iter()
                .map(|t| t.name.as_str())
                .collect::<Vec<_>>()
        };
        assert_eq!(names("A1"), ["create"]);
        // Inside the method, not also the class around it.
        assert_eq!(names("A2"), ["Order.pay"]);
        // A file a step names whole: a change outside any function still belongs to it.
        assert_eq!(names("B1"), [""]);
        assert_eq!(found.outside, ["src/store.py"]);
        assert!(!found.steps.contains_key("B2"));

        let changed = Ranges::from([
            ("src/app.py".into(), vec![FILE_ONLY]),
            ("src/orders.py".into(), vec![FILE_ONLY]),
        ]);
        let found = by_step(&doc, "", &fake, &changed).unwrap();
        assert_eq!(found.steps.len(), 1);
        assert_eq!(found.steps["B1"][0].line, 0);
        assert_eq!(found.outside, ["src/orders.py"]);
    }

    #[test]
    fn files_named_in_any_language_are_found() {
        let temp = tempfile::tempdir().unwrap();
        let repo = temp.path();
        let git = |args: &[&str]| {
            assert!(std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
                .args(args)
                .output()
                .unwrap()
                .status
                .success());
        };
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(repo.join("src/订单.py"), "def a():\n    return 1\n").unwrap();
        git(&["init", "-q"]);
        git(&["add", "-A"]);
        git(&["commit", "-qm", "base"]);
        std::fs::write(repo.join("src/订单.py"), "def a():\n    return 2\n").unwrap();
        std::fs::write(repo.join("src/新的 文件.py"), "x = 1\n").unwrap();
        let found = uncommitted(repo);
        assert_eq!(found["src/订单.py"], [(2, 2)]);
        assert_eq!(found["src/新的 文件.py"], [(1, u64::MAX)]);
    }
}
