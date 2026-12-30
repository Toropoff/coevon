//! The report an AI tool's work ends with (`coevon init --agents --report`). Claude Code and Codex run a `Stop` hook
//! when they have answered; it writes the change report and shows its summary to the person. It never blocks the tool,
//! and says nothing when nothing changed since the last time.
use super::{blocked, guard, quick::View};
use archmap_infra::{
    changes::{current_digests_in, working_digests_in},
    git, guide,
    i18n::say,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::{BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};

/// How long the tool waits for the hook, in seconds; the report itself ends before, so that something is always said.
pub const WAIT: u64 = 120;
pub const WAIT_TESTED: u64 = 600;
const MARGIN: u64 = 20;
const SAID: usize = 5;

#[derive(clap::Args)]
pub struct Options {
    /// Local state directory pinned by the installation that created the hook.
    #[arg(long, hide = true)]
    pub activity_root: Option<PathBuf>,
}

/// What was set up. Kept outside the project, so nothing in it can name a command to run.
#[derive(Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Watch {
    pub clients: Vec<crate::connect::Client>,
    pub command: String,
    /// The person's own test command.
    pub test: Option<String>,
    pub created: BTreeSet<crate::connect::Client>,
}

impl Watch {
    pub fn wait(&self) -> u64 {
        if self.test.is_some() {
            WAIT_TESTED
        } else {
            WAIT
        }
    }
}

pub fn location(view: &View) -> Result<PathBuf, String> {
    guide::index::local_file(view.ws, view.path, view.activity_root, "finish.json")
}

// Serialize Stop hooks from different tools without holding the edit guard's
// lock during tests. Setup must fail promptly if a report is still running.
pub fn lock(view: &View, until: Option<Instant>) -> Result<fs::File, String> {
    let path = guide::index::local_file(view.ws, view.path, view.activity_root, "finish.lock")?;
    let file = crate::setup::open_append(&path)?;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if until.is_some_and(|end| Instant::now() < end) => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(e) => return Err(e.to_string()),
        }
    }
}

/// Every changed file, with a digest of what is in it: the same before and after it is committed.
type Files = BTreeMap<String, String>;

/// What had been reported when the tool last finished.
#[derive(Default, Deserialize, Serialize)]
struct Seen {
    base: String,
    /// Open edits acknowledged at the last Stop or at setup. Older state
    /// also had a permanent "before" exemption, which serde ignores.
    files: Files,
    /// These arrived after the report took its snapshot. Report them once,
    /// but do not let a test repeatedly trigger itself on its own output.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    during_test: Files,
    /// A refused edit does not change the working tree.
    #[serde(default)]
    blocked: Option<String>,
    #[serde(default)]
    widened: Option<String>,
}

impl Seen {
    // A large checkout can have tens of thousands of pending files. This state
    // must be readable on the next Stop, including the files produced by a test.
    const MAX_BYTES: u64 = 64 * 1024 * 1024;

    fn location(view: &View) -> Result<PathBuf, String> {
        guide::index::local_file(view.ws, view.path, view.activity_root, "finish-state.json")
    }

    fn load(view: &View) -> Result<Option<Self>, String> {
        let invalid = || say("finish-state-unreadable", &[]);
        let bytes = crate::setup::read_up_to(&Self::location(view)?, Self::MAX_BYTES)
            .map_err(|_| invalid())?;
        bytes
            .map(|b| serde_json::from_slice(&b).map_err(|_| invalid()))
            .transpose()
    }

    fn save(&self, view: &View) -> Result<(), String> {
        let text = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if text.len() as u64 > Self::MAX_BYTES {
            return Err(say("finish-state-unreadable", &[]));
        }
        crate::oneshot::write_atomically(&Self::location(view)?, &text)
    }
}

/// On reconfiguration, only the files setup actually wrote are new baseline
/// material. A no-op setup must not acknowledge pending edits or refusals.
pub fn begin(
    view: &View,
    previous: Option<&Watch>,
    replacement: Option<&Watch>,
    written: &[&Path],
) -> Result<(), String> {
    let checkout = git::checkout_root(&view.ws.repo)?;
    let repo = checkout.as_path();
    let prefix = guard::project_prefix(repo, &view.ws.source)?;
    if let Some((previous, mut seen)) =
        previous.and_then(|w| Seen::load(view).ok().flatten().map(|seen| (w, seen)))
    {
        // Only the command that produced these versions could trigger itself.
        // A replacement test still needs to check the pending edits.
        let reset = !seen.during_test.is_empty()
            && replacement.is_some_and(|new| new.test != previous.test);
        if reset {
            seen.during_test.clear();
        }
        let local: Vec<_> = written
            .iter()
            .filter_map(|path| path.strip_prefix(repo).ok()?.to_str())
            .map(|path| path.replace('\\', "/"))
            .collect();
        if local.is_empty() {
            return if reset { seen.save(view) } else { Ok(()) };
        }
        let (_, open) = current_digests_in(repo, &prefix)?;
        for path in local {
            seen.during_test.remove(&path);
            if let Some(digest) = open.get(&path) {
                seen.files.insert(path, digest.clone());
            } else {
                seen.files.remove(&path);
            }
        }
        return seen.save(view);
    }
    let (base, files) = current_digests_in(repo, &prefix)?;
    Seen {
        base,
        files,
        during_test: Files::new(),
        blocked: blocked::latest(view),
        widened: blocked::approval::latest(view),
    }
    .save(view)
}

pub fn forget(view: &View) {
    if let Ok(file) = Seen::location(view) {
        let _ = fs::remove_file(file);
    }
}

pub fn head(repo: &Path) -> Result<String, String> {
    git::text(repo, &["rev-parse", "--verify", "--quiet", "HEAD^{commit}"])
        .map_err(|_| say("report-no-first-commit", &[]))
}

fn names(listing: &[u8]) -> impl Iterator<Item = String> + '_ {
    listing
        .split(|b| *b == 0)
        .filter(|name| !name.is_empty())
        .map(|name| String::from_utf8_lossy(name).into_owned())
}

/// The files of the commits made here since `base`, going by Git's own record of how HEAD moved. What a pull, a merge
/// or a switch of branches brought in is other people's work. `None`: the record does not go back that far.
fn committed_here(repo: &Path, base: &str) -> Option<BTreeSet<String>> {
    const MOST: usize = 200;
    let moves = git::text(
        repo,
        &[
            "log",
            "-g",
            &format!("-n{}", MOST + 1),
            "--no-notes",
            "--no-show-signature",
            "--format=%H %gs",
            "HEAD",
            "--",
        ],
    )
    .ok()?;
    let mut files = BTreeSet::new();
    for (at, line) in moves.lines().enumerate() {
        let (commit, how) = line.split_once(' ')?;
        if commit == base {
            return Some(files);
        }
        if at == MOST {
            break;
        }
        let here = ["commit", "revert", "cherry-pick"]
            .iter()
            .any(|word| how.starts_with(word))
            || ["(pick)", "(continue)"]
                .iter()
                .any(|word| how.contains(word));
        if here {
            // For a merge: only what differs from every side of it.
            let made = [
                "diff-tree",
                "--ignore-submodules=none",
                "--root",
                "--no-commit-id",
                "--name-only",
                "--no-renames",
                "-r",
                "-c",
                "-z",
                commit,
            ];
            files.extend(names(&git::run(repo, &made).ok()?));
        }
    }
    None
}

/// Whether the event is one of this checkout's tools coming to an end.
fn stopped(input: impl Read, repo: &Path) -> bool {
    const MAX: u64 = 8 * 1024 * 1024;
    let mut bytes = vec![];
    if input.take(MAX + 1).read_to_end(&mut bytes).is_err() || bytes.len() as u64 > MAX {
        return false;
    }
    let Ok(event) = serde_json::from_slice::<Value>(&bytes) else {
        return false;
    };
    event["hook_event_name"] == "Stop"
        && event["cwd"]
            .as_str()
            .and_then(|cwd| dunce::canonicalize(cwd).ok())
            .is_some_and(|cwd| cwd.starts_with(repo))
}

/// What the person is shown, if anything.
pub fn run(view: &View) -> Result<Option<String>, String> {
    let repo = &view.ws.repo;
    // The desktop reports on its own tasks.
    if std::env::var_os("ARCHMAP_TASK_REPO").is_some() || !stopped(std::io::stdin().lock(), repo) {
        return Ok(None);
    }
    let read_watch = || -> Result<Option<Watch>, String> {
        crate::setup::read_managed(&location(view)?)?
            .map(|text| serde_json::from_str(&text).map_err(|e| e.to_string()))
            .transpose()
    };
    // Missing means disconnected. An invalid configuration must not execute
    // a command, acknowledge the pending work, or expose its raw contents.
    let unreadable = || Ok(Some(say("finish-config-unreadable", &[])));
    let watch = match read_watch() {
        Ok(Some(watch)) => watch,
        Ok(None) => return Ok(None),
        Err(_) => return unreadable(),
    };
    let until = Instant::now() + Duration::from_secs(watch.wait() - MARGIN);
    let _lock = lock(view, Some(until))?;
    match read_watch() {
        Ok(current) if current.as_ref() == Some(&watch) => {}
        Ok(_) => return Ok(None),
        Err(_) => return unreadable(),
    }
    let checkout = git::checkout_root(repo)?;
    let repo = checkout.as_path();
    // A tool that commits its own work is reported on as well: against the commit it began from.
    let saved = match Seen::load(view) {
        Ok(saved) => saved,
        Err(problem) => return Ok(Some(problem)),
    };
    let prefix = guard::project_prefix(repo, &view.ws.source)?;
    let (head, mut open) = current_digests_in(repo, &prefix)?;
    let seen = saved
        .filter(|seen| {
            let ancestor = ["merge-base", "--is-ancestor", &seen.base, &head];
            seen.base == head || (!seen.base.is_empty() && git::run(repo, &ancestor).is_ok())
        })
        .unwrap_or_else(|| Seen {
            base: head.clone(),
            ..Seen::default()
        });
    let blocked = blocked::latest(view);
    let widened = blocked::approval::latest(view);
    if seen.base == head
        && seen.files == open
        && seen.blocked == blocked
        && seen.widened == widened
        && seen.during_test.is_empty()
    {
        return Ok(None);
    }
    let mut now = if seen.base == head {
        open.clone()
    } else {
        let mut now = working_digests_in(repo, &seen.base, &prefix)?;
        if let Some(here) = committed_here(repo, &seen.base) {
            now.retain(|file, _| here.contains(file));
        }
        // An open edit can undo a commit made since the last Stop. It then
        // differs from HEAD even though it is absent from the old-base diff.
        now.extend(open.clone());
        now
    };
    let in_view = |file: &str| file.starts_with(&prefix);
    now.retain(|file, content| in_view(file) && seen.files.get(file) != Some(content));
    let new_refusal = blocked.is_some() && blocked != seen.blocked;
    let new_approval = widened.is_some() && widened != seen.widened;
    let mut during_test = Files::new();
    let said = if !now.is_empty() || new_refusal || new_approval {
        // Older setup versions could save an empty command. Keep reporting
        // these changes without claiming a test ran or passing a rejected
        // argument to the child. Keep the original hook timeout for removal.
        let test = watch
            .test
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .filter(|_| {
                now.iter()
                    .any(|(file, content)| seen.during_test.get(file) != Some(content))
            });
        match report(view, test, &seen.base, now.keys().collect(), until) {
            Ok(report) if report["report"].is_null() => None,
            Ok(report) => {
                if !report["report"]["test"].is_null() {
                    // A user or another tool may edit while the test runs.
                    // Only acknowledge the versions the report actually saw.
                    let mut after = working_digests_in(repo, &head, &prefix)?;
                    open.retain(|file, content| after.get(file) == Some(content));
                    after.retain(|file, _| in_view(file) && !open.contains_key(file));
                    during_test = after;
                }
                Some(told(&report, &during_test))
            }
            // A failed report has not been shown. Leave it pending for the next Stop.
            Err(problem) => return Ok(Some(say("finish-failed", &[("problem", &problem)]))),
        }
    } else {
        None
    };
    Seen {
        files: open,
        during_test,
        base: head,
        blocked,
        widened,
    }
    .save(view)?;
    Ok(said)
}

/// The change report, made as `coevon report` makes it.
fn report(
    view: &View,
    test: Option<&str>,
    base: &str,
    files: Vec<&String>,
    until: Instant,
) -> Result<Value, String> {
    if Instant::now() >= until {
        return Err(say("finish-too-long", &[]));
    }
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mut command = Command::new(exe);
    command
        .arg("--repo")
        .arg(&view.ws.repo)
        .arg("--map")
        .arg(view.path)
        .arg("report")
        .arg(&view.ws.source)
        .args(["--no-open", "--json", "--listed", "--since", base]);
    if let Some(test) = test {
        command.arg("--test").arg(test);
    }
    if let Some(root) = view.activity_root {
        command.env("ARCHMAP_ACTIVITY_ROOT", root);
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let listed = serde_json::to_vec(&files).map_err(|e| e.to_string())?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| e.to_string())?;
    // Pipe I/O must not defeat the Stop deadline. A large list can fill stdin
    // while Git is still running. A test's descendants may keep stderr open.
    if let Some(mut pipe) = child.stdin.take() {
        std::thread::spawn(move || {
            let _ = pipe.write_all(&listed);
        });
    }
    let stdout = child.stdout.take().expect("piped stdout");
    let stderr = child.stderr.take().expect("piped stderr");
    let out = receive(move || serde_json::from_reader(BufReader::new(stdout)));
    let problems = receive(move || diagnostic_tail(stderr));
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        if Instant::now() >= until {
            stop(&mut child);
            return Err(say("finish-too-long", &[]));
        }
        std::thread::sleep(Duration::from_millis(40));
    };
    if !status.success() {
        let problems = problems(until)?;
        let last = problems.lines().rfind(|l| !l.trim().is_empty());
        return Err(last.unwrap_or_default().to_owned());
    }
    out(until)?.map_err(|e| e.to_string())
}

fn receive<T: Send + 'static>(
    read: impl FnOnce() -> T + Send + 'static,
) -> impl FnOnce(Instant) -> Result<T, String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(read());
    });
    move |until| {
        rx.recv_timeout(until.saturating_duration_since(Instant::now()))
            .map_err(|_| say("finish-too-long", &[]))
    }
}

/// Drain all test output so the child can finish. Only the last diagnostic
/// is shown, so keep at most 16 KiB, including for tests that omit newlines.
fn diagnostic_tail(mut pipe: impl Read) -> String {
    const KEEP: usize = 16 * 1024;
    let mut tail = Vec::with_capacity(KEEP);
    let mut block = [0; 8192];
    loop {
        match pipe.read(&mut block) {
            Ok(0) => break,
            Ok(n) => {
                tail.drain(..(tail.len() + n).saturating_sub(KEEP));
                tail.extend_from_slice(&block[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    String::from_utf8_lossy(&tail).into_owned()
}

/// Lets the report stop its own reader first, where it can be asked to.
fn stop(child: &mut Child) {
    #[cfg(unix)]
    {
        use nix::{
            sys::signal::{kill, Signal},
            unistd::Pid,
        };
        let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
        for _ in 0..60 {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// The report in a few lines: whether to accept it, what stands out, and where the rest is.
fn told(made: &Value, during_test: &Files) -> String {
    let path_line = |file: &str| format!("  {}", crate::quick::clean(file));
    let report = &made["report"];
    if report.is_null() {
        return say(
            "finish-title",
            &[("verdict", &say("viewer-report-ok", &[]))],
        );
    }
    let verdict = report["verdict"].as_str().unwrap_or("look");
    let verdict = if verdict == "ok" && !during_test.is_empty() {
        "look"
    } else {
        verdict
    };
    let verdict = say(&format!("viewer-report-{verdict}"), &[]);
    let mut lines = vec![say("finish-title", &[("verdict", &verdict)])];
    let empty = report["count"] == 0;
    lines.push(if empty {
        say("viewer-report-no-change", &[])
    } else {
        say("finish-files", &[("count", &report["count"])])
    });
    let scope = &report["scope"];
    let out: Vec<&str> = scope["out"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    match scope["state"].as_str() {
        Some("out") => {
            lines.push(say("finish-out", &[("count", &out.len())]));
            lines.extend(out.iter().take(SAID).map(|f| path_line(f)));
            if out.len() > SAID {
                let more = say("oneshot-problems-more", &[("count", &(out.len() - SAID))]);
                lines.push(format!("  {more}"));
            }
        }
        Some("in") if !empty => lines.push(say("finish-in", &[])),
        Some("stale") => lines.push(say("viewer-report-scope-stale", &[])),
        _ => {}
    }
    if let Some(files) = report["splitIndex"].as_array().filter(|f| !f.is_empty()) {
        lines.push(say("viewer-report-split-index", &[]));
        lines.extend(
            files
                .iter()
                .take(SAID)
                .filter_map(Value::as_str)
                .map(path_line),
        );
        if files.len() > SAID {
            lines.push(say(
                "oneshot-problems-more",
                &[("count", &(files.len() - SAID))],
            ));
        }
    }
    if let Some(count) = report["blocked"]["count"].as_u64() {
        let joined = &report["blocked"]["connectedCount"];
        lines.push(say(
            "finish-blocked",
            &[("count", &count), ("connected", joined)],
        ));
    }
    // Only the count goes to a connected tool. Keep the account label and review note local.
    if let Some(count) = report["widenedCount"].as_u64().filter(|n| *n > 0) {
        lines.push(say("finish-widened", &[("count", &count)]));
    }
    if report["auditIncomplete"] == true {
        lines.push(say("blocked-audit-damaged", &[]));
    } else if let Some(count) = report["unrecordedCount"].as_u64() {
        lines.push(say("blocked-audit-missing", &[("count", &count)]));
    }
    if report["blockedUnreadable"] == true {
        let warning = if report["blocked"]["incomplete"] == true {
            "blocked-log-damaged"
        } else {
            "blocked-read-failed"
        };
        lines.push(say(warning, &[]));
    }
    lines.push(if report["test"].is_null() {
        say("finish-no-test", &[])
    } else {
        say(
            "finish-test",
            &[("result", &crate::oneshot::report::tested(&report["test"]))],
        )
    });
    if !during_test.is_empty() {
        lines.push(say("finish-during-test", &[]));
        lines.extend(during_test.keys().take(SAID).map(|file| path_line(file)));
        if during_test.len() > SAID {
            lines.push(say(
                "oneshot-problems-more",
                &[("count", &(during_test.len() - SAID))],
            ));
        }
    }
    if let Some(page) = made["html"].as_str() {
        lines.push(say("finish-page", &[("path", &crate::quick::clean(page))]));
    }
    lines.join("\n")
}

/// What the hook answers with, in the form both tools read.
pub fn answer(said: &str) -> Value {
    json!({ "systemMessage": said })
}

/// The files of the project setup writes or adds to, as they are once it is done.
pub fn setup_digests(
    repo: &Path,
    after: impl Fn(&Path) -> Option<String>,
) -> BTreeMap<String, String> {
    crate::setup::FILES
        .iter()
        .filter_map(|file| {
            let text = after(&repo.join(file))?;
            Some(((*file).to_owned(), guard::digest(text.as_bytes())))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trailing_bytes_past_the_stop_limit_cannot_turn_a_prefix_into_a_valid_event() {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        let mut bytes =
            serde_json::to_vec(&serde_json::json!({"hook_event_name":"Stop","cwd":root})).unwrap();
        bytes.resize(8 * 1024 * 1024, b' ');
        bytes.push(b'x');
        assert!(!stopped(bytes.as_slice(), &root));
    }

    #[test]
    fn changes_during_tests_show_the_count_of_additional_files() {
        let files: Files = (0..SAID + 7)
            .map(|i| (format!("edited-{i}.py"), "v2".to_owned()))
            .collect();
        let report = serde_json::json!({"report":{"verdict":"ok","count":1}});
        let message = told(&report, &files);
        let expected = say("oneshot-problems-more", &[("count", &7)]);
        assert!(message.ends_with(&expected), "{message}");
    }

    #[test]
    fn a_long_test_log_retains_only_the_final_diagnostic() {
        let mut output = vec![b'x'; 1024 * 1024];
        output.extend_from_slice(b"\xff\nlast line\n");
        let text = diagnostic_tail(&output[..]);
        assert!(text.len() < 17 * 1024);
        assert!(text.ends_with("\nlast line\n"));
    }

    #[test]
    fn a_pipe_held_by_a_descendant_cannot_extend_the_deadline() {
        let (release, waiting) = std::sync::mpsc::channel::<()>();
        let read = receive(move || waiting.recv_timeout(Duration::from_secs(5)));
        assert!(read(Instant::now()).is_err());
        release.send(()).unwrap();
    }
}
