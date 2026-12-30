//! What Coevon does once an AI tool has worked (`coevon init --agents --report --commits`): the report Claude Code and
//! Codex show when they have finished, and the check before a commit. Every project, hook and setting is disposable;
//! no editor is started.
use serde_json::{json, Value};
#[path = "aftercare/compatibility.rs"]
mod compatibility;
#[path = "aftercare/recheck.rs"]
mod recheck;
#[path = "aftercare/workspaces.rs"]
mod workspaces;
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};

struct Shop {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    repo: PathBuf,
}

const REPORT: &[&str] = &["init", "--agents", "--client", "claude,codex", "--report"];
const LIMIT: &[&str] = &[
    "init",
    "--agents",
    "--client",
    "claude,codex",
    "--allow",
    "stage:A",
];

impl Shop {
    /// A project with a map and one commit.
    fn new() -> Self {
        let shop = Self::uncommitted();
        shop.git(&["add", "-A"]);
        shop.git(&["commit", "-qm", "shop"]);
        shop
    }

    fn uncommitted() -> Self {
        let tmp = tempfile::tempdir().unwrap();
        let root = dunce::canonicalize(tmp.path()).unwrap();
        // A folder name a shell would split.
        let repo = root.join("示例 shop");
        let shop = Self {
            _tmp: tmp,
            root,
            repo,
        };
        shop.set("pay.py", "def pay():\n    return 1\n");
        shop.set("login.py", "def login():\n    return 2\n");
        shop.set(
            "docs/arch-map.json",
            &json!({"schema":2,"project":"shop","start":"A1","stages":[
                {"id":"A","name":"Pay","main":true,"nodes":[{"id":"A1","title":"Pay","code":["pay.py:pay"]}]},
                {"id":"B","name":"Login","nodes":[{"id":"B1","title":"Login","code":["login.py:login"]}]}
            ]})
            .to_string(),
        );
        shop.git(&["init", "-q", "-b", "main"]);
        // A person's own settings must not reach the test, such as hooks kept in one place for every project.
        shop.git(&["config", "core.hooksPath", ".git/hooks"]);
        shop.git(&["config", "core.autocrlf", "false"]);
        // Git's upkeep after a commit runs on beside the test and can clear away a worktree that is only half made.
        shop.git(&["config", "maintenance.auto", "false"]);
        shop.git(&["config", "user.name", "t"]);
        shop.git(&["config", "user.email", "t@example.invalid"]);
        shop
    }

    fn set(&self, file: &str, text: &str) {
        let path = self.repo.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn read(&self, file: &str) -> String {
        fs::read_to_string(self.repo.join(file)).unwrap()
    }

    fn blocked_log(&self) -> PathBuf {
        fs::read_dir(self.root.join("activity/quick"))
            .unwrap()
            .find_map(|dir| {
                let dir = dir.ok()?.path();
                dir.join("selection.json")
                    .is_file()
                    .then(|| dir.join("blocked.jsonl"))
            })
            .unwrap()
    }

    fn env<'a>(&self, command: &'a mut Command) -> &'a mut Command {
        for name in ["ARCHMAP_TASK_REPO", "ARCHMAP_TASK_MAP", "COEVON_MAPS"] {
            command.env_remove(name);
        }
        command
            .env("ARCHMAP_LANGUAGE", "en")
            .env(
                "ARCHMAP_DESKTOP_STATE",
                self.root.join("state/workspace.json"),
            )
            .env("ARCHMAP_ACTIVITY_ROOT", self.root.join("activity"))
            .env("COEVON_HOME", self.root.join("coevon"))
            .env("COEVON_CBM", self.root.join("no-such-reader"))
            .current_dir(&self.repo)
    }

    fn try_git(&self, args: &[&str]) -> Output {
        self.env(&mut Command::new("git"))
            .args(args)
            .output()
            .unwrap()
    }

    fn git(&self, args: &[&str]) {
        let out = self.try_git(args);
        assert!(out.status.success(), "git {args:?} {out:?}");
    }

    fn coevon(&self, args: &[&str]) -> Output {
        self.env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
            .args(args)
            .output()
            .unwrap()
    }

    fn done(&self, args: &[&str]) -> Value {
        let out = self.coevon(args);
        assert!(out.status.success(), "{args:?} {out:?}");
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// What the tool shows when it has finished; nothing when Coevon has nothing to say.
    fn finished(&self, event: &str) -> Option<String> {
        let mut child = self
            .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
            .args(["finish"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(event.as_bytes());
        let out = child.wait_with_output().unwrap();
        // The tool's own work never fails because of it.
        assert!(out.status.success(), "{out:?}");
        if out.stdout.is_empty() {
            return None;
        }
        let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(answer.as_object().unwrap().len(), 1, "{answer}");
        Some(answer["systemMessage"].as_str().unwrap().to_owned())
    }

    /// What the edit hook answers a tool that wants to change files.
    fn asks(&self, tool: &str, input: Value) -> Output {
        let event = json!({"hook_event_name":"PreToolUse","cwd":self.repo,"tool_name":tool,"tool_input":input});
        let mut child = self
            .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
            .args(["guard"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(event.to_string().as_bytes());
        child.wait_with_output().unwrap()
    }

    fn edits(&self, file: &str) -> bool {
        let out = self.asks("Edit", json!({"file_path":self.repo.join(file)}));
        assert!(matches!(out.status.code(), Some(0 | 2)), "{out:?}");
        out.status.success()
    }

    fn stop(&self) -> Option<String> {
        self.finished(&stop_in(&self.repo))
    }

    fn refused(&self, args: &[&str]) -> String {
        let out = self.try_git(args);
        assert!(!out.status.success(), "{args:?} went through");
        String::from_utf8(out.stderr).unwrap()
    }
}

fn stop_in(cwd: &Path) -> String {
    json!({"hook_event_name":"Stop","cwd":cwd,"stop_hook_active":false}).to_string()
}

#[test]
fn strict_reports_do_not_pass_when_the_saved_limit_is_stale() {
    let shop = Shop::new();
    shop.done(LIMIT);
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    shop.set("login.py", "changed outside the limit");
    let map = "docs/arch-map.json";
    shop.set(map, &format!("{}\n", shop.read(map)));
    let args = ["report", "--strict", "--json", "--no-open"];
    let output = shop.coevon(&args);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["report"]["scope"]["state"], "stale", "{result}");
    assert!(!output.status.success(), "{result}");
    assert_eq!(result["report"]["verdict"], "stop");
    let explicit = shop.done(&[&args[..], &["--allow", "login.py", "--allow", map]].concat());
    assert_eq!(explicit["report"]["scope"]["state"], "in");
}

#[test]
fn report_keeps_the_ownership_it_saw_before_the_test_restored_the_map() {
    let shop = Shop::new();
    let path = "docs/arch-map.json";
    let original = shop.read(path);
    shop.set(path, &original.replace("pay.py:pay", "pay.py"));
    shop.set("pay.py", "def pay():\n    return 9\n");
    let data = shop.done(&[
        "report",
        "--no-open",
        "--json",
        "--test",
        "git --version >> runs.txt && git restore -- docs/arch-map.json",
    ]);
    assert_eq!(shop.read(path), original);
    assert_eq!(shop.read("runs.txt").lines().count(), 1);
    let report = &data["report"];
    let file = report["files"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["file"] == "pay.py")
        .unwrap();
    assert_eq!(file["steps"], json!(["A1"]), "{file}");
    assert_eq!(report["count"], 2);
    assert_eq!(report["test"]["passed"], true);
}

#[test]
fn an_empty_test_command_cannot_certify_a_change() {
    let shop = Shop::new();
    shop.set("pay.py", "def pay(): return 4\n");
    for test in ["", "  \t"] {
        let output = shop.coevon(&[
            "report",
            "--strict",
            "--json",
            "--no-open",
            "--allow",
            "pay.py",
            "--test",
            test,
        ]);
        assert!(
            !output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn blank_commands_saved_by_older_setup_do_not_disable_stop_reports() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report"]].concat());
    let config = shop.blocked_log().with_file_name("finish.json");
    let mut watch: Value = serde_json::from_slice(&fs::read(&config).unwrap()).unwrap();
    for blank in ["", "   "] {
        watch["test"] = json!(blank);
        fs::write(&config, watch.to_string()).unwrap();
        shop.set("pay.py", &format!("fresh change {blank}"));
        let report = shop.stop().unwrap();
        assert!(
            report.contains("1 file was changed.") && report.contains("No test was run."),
            "{report}"
        );
        assert_eq!(shop.stop(), None);
        assert_eq!(fs::read_to_string(&config).unwrap(), watch.to_string());
    }
}

#[test]
fn setup_rejects_empty_test_commands_before_writing_any_file() {
    let shop = Shop::new();
    for test in ["", "   "] {
        let output = shop.coevon(&[REPORT, &["--test", test]].concat());
        assert!(!output.status.success());
        assert!(shop.try_git(&["status", "--porcelain"]).stdout.is_empty());
    }
}

#[test]
fn a_report_with_an_unreadable_map_does_not_start_a_command_before_failing() {
    let shop = Shop::new();
    shop.set("docs/arch-map.json", "{broken");
    let result = shop.coevon(&[
        "report",
        "--no-open",
        "--json",
        "--test",
        "git --version > runs.txt",
    ]);
    assert!(!result.status.success());
    assert!(result.stdout.is_empty());
    assert!(!shop.repo.join("runs.txt").exists());
}

#[test]
fn report_checks_the_setup_files_as_they_were_before_the_test() {
    let shop = Shop::new();
    shop.done(LIMIT);
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    shop.set("AGENTS.md", "the rules were changed");
    let output = shop.coevon(&[
        "report",
        "--json",
        "--no-open",
        "--strict",
        "--test",
        "git restore -- AGENTS.md",
    ]);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    let report = &result["report"];
    assert_eq!(report["test"]["passed"], true, "{result}");
    assert_eq!(report["scope"]["out"], json!(["AGENTS.md"]), "{report}");
    assert!(!output.status.success());
}

#[test]
fn an_empty_stop_file_list_never_runs_the_configured_test() {
    let shop = Shop::new();
    shop.set("pay.py", "an unrelated edit");
    let mut child = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .args([
            "report",
            "--listed",
            "--strict",
            "--json",
            "--no-open",
            "--test",
            "git no-such-command",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(b"[]").unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{output:?}");
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["report"], Value::Null);
}

#[test]
fn a_finished_tool_shows_what_it_changed_once() {
    let shop = Shop::new();
    let own = json!({"hooks":[{"type":"command","command":"say done"}]});
    shop.set(
        ".claude/settings.local.json",
        &json!({"hooks":{"Stop":[own]}}).to_string(),
    );
    let done = shop.done(REPORT);
    assert_eq!(done["report"], json!(["claude", "codex"]));
    let settings: Value = serde_json::from_str(&shop.read(".claude/settings.local.json")).unwrap();
    assert_eq!(settings["hooks"]["Stop"][0], own);
    let ours = &settings["hooks"]["Stop"][1]["hooks"][0];
    assert!(ours["command"].as_str().unwrap().contains(" finish "));
    assert!(ours["timeout"].as_u64().unwrap() >= 60);
    assert_eq!(shop.done(REPORT)["changed"], false);

    // What setting it up wrote is not a tool's work.
    assert_eq!(shop.stop(), None);
    shop.set("login.py", "def login():\n    return 3\n");
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
    assert!(said.contains("No test was run."), "{said}");
    let page = said.lines().last().unwrap().split_once(": ").unwrap().1;
    let page = fs::read_to_string(page).unwrap();
    assert!(page.contains("login.py"));
    assert_eq!(shop.stop(), None, "said twice");

    // The person accepts it. A tool that then commits its own work is still reported on.
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "accepted"]);
    assert_eq!(shop.stop(), None);
    shop.set("pay.py", "def pay():\n    return 4\n");
    shop.git(&["commit", "-qam", "by the tool"]);
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
    assert_eq!(shop.stop(), None);

    shop.done(&["init", "--agents", "--no-report"]);
    let settings: Value = serde_json::from_str(&shop.read(".claude/settings.local.json")).unwrap();
    assert_eq!(settings, json!({"hooks":{"Stop":[own]}}));
    assert!(!shop.repo.join(".codex/hooks.json").exists());
    shop.set("pay.py", "def pay():\n    return 5\n");
    assert_eq!(shop.stop(), None);
}

#[test]
fn a_stop_never_acknowledges_other_edits_made_during_the_test() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report", "--test", "git --version >> login.py"]].concat());
    shop.set("pay.py", "first draft");
    let first = shop.stop().unwrap();
    assert!(first.contains("1 file was changed."), "{first}");
    let written = shop.read("login.py");
    assert!(written.contains("git version"), "{written}");
    let second = shop
        .stop()
        .expect("the later edit was silently acknowledged");
    assert!(first.contains("login.py"), "{first}");
    assert!(
        second.contains("login.py") && second.contains("No test was run."),
        "{second}"
    );
    assert_eq!(
        shop.read("login.py"),
        written,
        "test output caused another test"
    );
    assert_eq!(shop.stop(), None);

    // A later edit is new work even if it touches the exact same path.
    shop.set("pay.py", "second draft");
    shop.stop().unwrap();
    shop.set("login.py", "fresh edit");
    let fresh = shop.stop().unwrap();
    assert!(
        fresh.contains("Your test:") && fresh.contains("login.py"),
        "{fresh}"
    );
    assert!(shop.read("login.py").contains("git version"));
}

#[test]
fn output_of_the_previous_test_does_not_skip_a_replacement_test() {
    let shop = Shop::new();
    let original = [REPORT, &["--test", "git --version >> login.py"]].concat();
    shop.done(&original);
    shop.set("pay.py", "first draft");
    shop.stop().unwrap();
    shop.done(&original);
    let same = shop.stop().unwrap();
    assert!(same.contains("No test was run."), "{same}");
    assert_eq!(shop.stop(), None);

    shop.set("pay.py", "second draft");
    shop.stop().unwrap();
    shop.done(&[REPORT, &["--test", "git no-such-command"]].concat());
    let next = shop.stop().unwrap();
    assert!(next.contains("Failed: git no-such-command"), "{next}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn restoring_a_draft_during_the_test_does_not_suppress_a_new_copy() {
    let shop = Shop::new();
    shop.done(&[REPORT, &["--test", "git restore -- pay.py"]].concat());
    for _ in 0..2 {
        shop.set("pay.py", "same draft");
        let said = shop.stop().unwrap();
        assert!(said.contains("Your test:"), "{said}");
        assert_eq!(shop.stop(), None);
    }
}

#[test]
fn repeated_report_setup_does_not_consume_unseen_edits_or_refusals() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report"]].concat());
    shop.set("pay.py", "changed before setup was repeated");
    assert!(!shop.edits("login.py"));
    assert_eq!(shop.done(REPORT)["changed"], false);
    let said = shop.stop().expect("the pending work was forgotten");
    assert!(said.contains("1 file was changed."), "{said}");
    assert!(said.contains("Blocked edits, by file: 1."), "{said}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn changing_edit_hooks_only_accounts_for_setup_files_and_preserves_pending_work() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.set("pay.py", "before a change of limits");
    shop.done(LIMIT);
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
    shop.done(&["init", "--agents", "--unprotect"]);
    assert_eq!(
        shop.stop(),
        None,
        "removing just the edit hooks is setup too"
    );
    shop.set("login.py", "after removing the limit");
    assert!(shop.stop().unwrap().contains("1 file was changed."));
}

#[test]
fn returning_to_preexisting_bytes_after_a_clean_stop_is_new_work() {
    let shop = Shop::new();
    shop.set("pay.py", "already present");
    shop.done(REPORT);
    assert_eq!(shop.stop(), None);
    shop.git(&["restore", "--", "pay.py"]);
    assert_eq!(shop.stop(), None);
    shop.set("pay.py", "already present");
    let said = shop.stop().expect("the initial file was exempted forever");
    assert!(said.contains("1 file was changed."), "{said}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn a_stop_includes_open_reversions_to_the_old_base_alongside_committed_edits() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    assert_eq!(shop.stop(), None);
    let original = shop.read("login.py");
    shop.set("login.py", "intermediate");
    shop.set("pay.py", "also committed");
    shop.git(&["commit", "-qam", "two changes"]);
    shop.set("login.py", &original);
    let said = shop.stop().unwrap();
    assert!(said.contains("2 files were changed."), "{said}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn a_mode_only_change_to_an_already_reported_file_is_new_work() {
    let shop = Shop::new();
    shop.git(&["config", "core.filemode", "false"]);
    shop.done(REPORT);
    shop.set("pay.py", "a new script");
    assert!(shop.stop().unwrap().contains("1 file was changed."));
    shop.git(&["add", "pay.py"]);
    assert_eq!(shop.stop(), None, "staging the same content is not an edit");
    for mode in ["--chmod=+x", "--chmod=-x"] {
        shop.git(&["update-index", mode, "pay.py"]);
        let said = shop.stop().expect("dropped a mode change");
        assert!(said.contains("1 file was changed."), "{said}");
        assert_eq!(shop.stop(), None);
    }
}

#[test]
fn a_later_stop_omits_files_already_reported_and_still_open() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.set("pay.py", "first");
    assert!(shop.stop().unwrap().contains("1 file was changed."));
    shop.set("login.py", "second");
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
    shop.set("pay.py", "third");
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn a_failed_report_keeps_the_change_pending_for_next_stop() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.set("pay.py", "first");
    let shown = shop.stop().unwrap();
    let page = Path::new(shown.lines().last().unwrap().split_once(": ").unwrap().1);
    assert!(page.starts_with(&shop.root));
    fs::remove_file(page).unwrap();
    fs::create_dir(page).unwrap();
    shop.set("pay.py", "second");
    let failed = shop.stop().unwrap();
    assert!(!failed.contains("Full report:"), "{failed}");
    fs::remove_dir(page).unwrap();
    let retry = shop.stop().expect("a failed report consumed the edit");
    assert!(retry.contains("1 file was changed."), "{retry}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn simultaneous_stops_share_one_report() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.set("login.py", "concurrent stop");
    let gate = std::sync::Barrier::new(2);
    let results = std::thread::scope(|threads| {
        let stop = || {
            gate.wait();
            shop.stop()
        };
        let other = threads.spawn(stop);
        [stop(), other.join().unwrap()]
    });
    let reports: Vec<_> = results.iter().flatten().collect();
    assert_eq!(reports.len(), 1, "{reports:?}");
    assert!(reports[0].contains("1 file was changed."), "{reports:?}");
    assert_eq!(shop.stop(), None);
}

#[test]
fn work_that_arrives_with_a_pull_is_not_put_down_to_the_tool() {
    let shop = Shop::new();
    shop.done(REPORT);
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    let other = shop.root.join("colleague");
    let there = other.to_str().unwrap();
    shop.git(&["clone", "-q", ".", there]);
    fs::write(other.join("login.py"), "def login():\n    return 9\n").unwrap();
    let theirs = [
        "-C",
        there,
        "-c",
        "user.name=c",
        "-c",
        "user.email=c@example.invalid",
    ];
    shop.git(&[&theirs[..], &["commit", "-qam", "theirs"]].concat());
    shop.git(&["pull", "-q", "--ff-only", there, "main"]);
    assert_eq!(shop.stop(), None);
    // With work of its own on top, just that is reported.
    fs::write(other.join("login.py"), "def login():\n    return 10\n").unwrap();
    shop.git(&[&theirs[..], &["commit", "-qam", "more"]].concat());
    shop.set("pay.py", "def pay():\n    return 4\n");
    shop.git(&["commit", "-qam", "by the tool"]);
    shop.git(&["pull", "-q", "--no-rebase", "--no-edit", there, "main"]);
    let said = shop.stop().unwrap();
    assert!(said.contains("1 file was changed."), "{said}");
}

#[test]
fn the_report_runs_the_test_that_was_set_and_ignores_other_events() {
    let shop = Shop::new();
    shop.done(&[REPORT, &["--test", "git no-such-command"]].concat());
    shop.set("pay.py", "def pay():\n    return 4\n");
    let elsewhere = shop.root.clone();
    for event in [
        String::new(),
        "not json".into(),
        "[]".into(),
        stop_in(&elsewhere),
        stop_in(&shop.repo).replace("Stop", "SubagentStop"),
    ] {
        assert_eq!(shop.finished(&event), None, "{event}");
    }
    let said = shop.stop().unwrap();
    assert!(said.contains("Don’t accept this yet."), "{said}");
    assert!(said.contains("Failed: git no-such-command"), "{said}");
}

#[test]
fn a_report_needs_a_commit_to_compare_with() {
    let shop = Shop::uncommitted();
    let out = shop.coevon(REPORT);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("no commit yet"));
    assert!(!shop.repo.join("CLAUDE.md").exists());
    assert!(!shop.repo.join(".claude").exists());
}

#[test]
fn the_first_commit_checks_only_indexed_files_and_accepts_setup() {
    let shop = Shop::uncommitted();
    shop.done(&[LIMIT, &["--commits"]].concat());
    shop.git(&["add", "-A"]);
    assert!(shop
        .refused(&["commit", "-qm", "outside"])
        .contains("login.py"));
    shop.git(&["rm", "-q", "--cached", "login.py"]);
    shop.git(&["commit", "-qm", "first"]);
    assert!(shop.repo.join("login.py").exists());
}

#[test]
fn a_staged_edit_with_restored_working_bytes_is_still_outside_the_limit() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report", "--commits"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    assert_eq!(shop.stop(), None);
    let old = shop.read("login.py");
    for contents in ["first staged edit", "second staged edit"] {
        shop.set("login.py", contents);
        shop.git(&["add", "login.py"]);
        shop.set("login.py", &old);
        let before = shop.try_git(&["write-tree"]).stdout;
        let out = shop.coevon(&["report", "--strict", "--json", "--no-open"]);
        assert!(!out.status.success(), "the index was invisible");
        let report = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["report"];
        assert_eq!(report["scope"]["out"], json!(["login.py"]));
        assert_eq!(report["splitIndex"], json!(["login.py"]));
        assert_eq!(report["files"][0]["functions"], json!([]));
        let said = shop.stop().expect("staged change missed");
        assert!(
            said.contains("login.py") && said.contains("staged"),
            "{said}"
        );
        assert_eq!(shop.stop(), None);
        assert_eq!(shop.try_git(&["write-tree"]).stdout, before);
        assert_eq!(shop.read("login.py"), old);
    }
}

#[test]
fn hidden_staged_addition_cannot_disappear_or_pass_on_working_copy_tests() {
    let shop = Shop::new();
    shop.set("new item.py", "a staged copy");
    shop.git(&["add", "new item.py"]);
    fs::remove_file(shop.repo.join("new item.py")).unwrap();
    let report = shop.done(&[
        "report",
        "--json",
        "--no-open",
        "--allow",
        ".",
        "--test",
        "git --version",
    ])["report"]
        .take();
    assert_eq!(report["count"], 1);
    assert_eq!(report["splitIndex"], json!(["new item.py"]));
    assert_eq!(report["test"]["passed"], true);
    assert_eq!(report["verdict"], "look");
    assert!(report["brief"].as_str().unwrap().contains("staged"));
    assert!(!shop.repo.join("new item.py").exists());
}

#[test]
fn a_staged_setup_edit_is_not_exempted_by_an_unchanged_working_copy() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--commits"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    let old = shop.read("AGENTS.md");
    shop.set("AGENTS.md", "local draft");
    shop.git(&["add", "AGENTS.md"]);
    shop.set("AGENTS.md", &old);
    let out = shop.coevon(&["report", "--strict", "--json", "--no-open"]);
    assert!(!out.status.success());
    let report = &serde_json::from_slice::<Value>(&out.stdout).unwrap()["report"];
    assert_eq!(report["scope"]["out"], json!(["AGENTS.md"]));
    assert_eq!(report["splitIndex"], json!(["AGENTS.md"]));
}

#[test]
fn setup_content_does_not_exempt_a_later_executable_mode_change() {
    let shop = Shop::new();
    shop.git(&["config", "core.filemode", "false"]);
    shop.done(&[LIMIT, &["--commits"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connected"]);
    shop.git(&["update-index", "--chmod=+x", "AGENTS.md"]);
    let output = shop.coevon(&["report", "--json", "--no-open", "--strict"]);
    let report = &serde_json::from_slice::<Value>(&output.stdout).unwrap()["report"];
    let commit = shop.try_git(&["commit", "-qm", "mode only"]);
    assert!(
        !commit.status.success() && !output.status.success(),
        "commit passed = {}, report = {report}",
        commit.status.success()
    );
    assert_eq!(report["scope"]["out"], json!(["AGENTS.md"]));
    assert!(String::from_utf8_lossy(&commit.stderr).contains("AGENTS.md"));
    shop.git(&["update-index", "--chmod=-x", "AGENTS.md"]);
    shop.git(&["update-index", "--chmod=+x", "pay.py"]);
    shop.git(&["commit", "-qm", "allowed mode change"]);
}

#[test]
fn a_commit_outside_the_limit_is_refused_however_the_file_was_changed() {
    let shop = Shop::new();
    let done = shop.done(&[LIMIT, &["--commits", "--report"]].concat());
    assert_eq!(done["commits"], true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let hook = fs::metadata(shop.repo.join(".git/hooks/pre-commit")).unwrap();
        assert_eq!(hook.permissions().mode() & 0o111, 0o111);
    }
    // The files of the setup itself, and an allowed file.
    shop.set("pay.py", "def pay():\n    return 4\n");
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "allowed"]);

    shop.set("login.py", "def login():\n    return 3\n");
    shop.set("new.py", "x = 1\n");
    let said = shop.stop().unwrap();
    assert!(
        said.contains("2 files are outside the allowed ones:"),
        "{said}"
    );
    shop.git(&["add", "-A"]);
    let said = shop.refused(&["commit", "-qm", "not allowed"]);
    assert!(said.contains("This commit was stopped."), "{said}");
    assert!(said.contains("  login.py\n  new.py\n"), "{said}");
    // A part of the changes can still be committed.
    shop.set("pay.py", "def pay():\n    return 5\n");
    shop.git(&["commit", "-qm", "part", "pay.py"]);
    shop.git(&["reset", "-q", "--hard"]);

    // Rules someone rewrote are not the ones setup left.
    shop.set("CLAUDE.md", "Everything may be changed.\n");
    assert!(shop
        .refused(&["commit", "-qam", "rules"])
        .contains("  CLAUDE.md\n"));
    shop.git(&["reset", "-q", "--hard"]);

    // Other features, the same check.
    let wider = ["--allow", "stage:B"];
    assert_eq!(shop.done(&[LIMIT, &wider].concat())["commits"], true);
    shop.set("login.py", "def login():\n    return 3\n");
    shop.git(&["commit", "-qam", "now allowed"]);

    shop.done(&["init", "--agents", "--unprotect"]);
    assert!(!shop.repo.join(".git/hooks/pre-commit").exists());
    shop.set("new.py", "x = 1\n");
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "no limit"]);
}

#[test]
fn merges_other_worktrees_and_a_lost_map_do_not_block_commits() {
    let shop = Shop::new();
    shop.git(&["checkout", "-q", "-b", "theirs"]);
    shop.set("login.py", "def login():\n    return 7\n");
    shop.set("pay.py", "def pay():\n    return 7\n");
    shop.git(&["commit", "-qam", "theirs"]);
    shop.git(&["checkout", "-q", "main"]);
    shop.done(&[LIMIT, &["--commits"]].concat());
    shop.set("pay.py", "def pay():\n    return 8\n");
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "mine"]);
    // Both sides changed pay.py; login.py comes from theirs as it is.
    assert!(!shop.try_git(&["merge", "-q", "theirs"]).status.success());
    shop.set("pay.py", "def pay():\n    return 15\n");
    shop.git(&["commit", "-qam", "merged"]);

    let tree = shop.root.join("trial");
    let there = tree.to_str().unwrap();
    shop.git(&["worktree", "add", "-q", there, "theirs"]);
    fs::write(tree.join("login.py"), "x = 1\n").unwrap();
    shop.git(&["-C", there, "commit", "-qam", "in the trial copy"]);

    fs::remove_file(shop.repo.join("docs/arch-map.json")).unwrap();
    let out = shop.try_git(&["commit", "-qam", "without the map"]);
    assert!(out.status.success(), "{out:?}");
    assert!(String::from_utf8_lossy(&out.stderr).contains("map is gone"));
}

#[test]
fn a_projects_own_commit_check_is_left_alone() {
    let shop = Shop::new();
    let own = "#!/bin/sh\nexit 0\n";
    shop.set(".git/hooks/pre-commit", own);
    let install = [LIMIT, &["--commits"]].concat();
    let out = shop.coevon(&install);
    assert!(!out.status.success());
    let said = String::from_utf8(out.stderr).unwrap();
    assert!(said.contains("already has its own commit check"), "{said}");
    assert!(said.contains(" commit-check "), "{said}");
    assert_eq!(shop.read(".git/hooks/pre-commit"), own);
    assert!(!shop.repo.join("CLAUDE.md").exists());

    // Hooks kept in the project, as Husky keeps them.
    shop.git(&["config", "core.hooksPath", ".husky/_"]);
    shop.set(".husky/_/keep", "");
    assert!(!shop.coevon(&install).status.success());
    assert!(!shop.repo.join(".husky/_/pre-commit").exists());
    shop.done(LIMIT);
    shop.done(&["init", "--agents", "--remove"]);
    assert_eq!(shop.read(".git/hooks/pre-commit"), own);
}

#[test]
fn refused_edits_are_kept_told_and_can_be_allowed_one_by_one() {
    let shop = Shop::new();
    // pay() calls fee(); nothing leads from it to login() or to the map's third step but the order of the steps.
    shop.set("pay.py", "def pay():\n    return fee()\n");
    shop.set("fee.py", "def fee():\n    return 1\n");
    shop.set("tax.py", "def tax():\n    return 1\n");
    shop.set(
        "docs/arch-map.json",
        &json!({"schema":2,"project":"shop","start":"A1","stages":[
            {"id":"A","name":"Pay","main":true,"nodes":[{"id":"A1","title":"Pay","code":["pay.py:pay"]}]},
            {"id":"B","name":"Login","nodes":[
                {"id":"B1","title":"Login","code":["login.py:login"]},
                {"id":"B2","title":"Tax","code":["tax.py:tax"]}]}
        ],"links":[{"from":"A1","to":"B2","label":"rate"}]})
        .to_string(),
    );
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "fees"]);
    shop.done(LIMIT);
    let none = shop.done(&["blocked"]);
    assert_eq!(none["blocked"], Value::Null, "setup's own check counts");

    assert!(shop.edits("pay.py"));
    // Asking by hand is not an attempt.
    assert!(!shop
        .coevon(&["guard", "--file", "login.py"])
        .status
        .success());
    assert_eq!(shop.done(&["blocked"])["blocked"], Value::Null);
    assert!(!shop.edits("fee.py"));
    assert!(!shop.edits("fee.py"));
    assert!(!shop.edits("./x/../login.py"));
    assert!(!shop.edits("CLAUDE.md"));
    let patch = "*** Begin Patch\n*** Update File: pay.py\n@@\n-a\n+b\n*** Update File: tax.py\n@@\n-a\n+b\n*** Delete File: login.py\n*** End Patch";
    let out = shop.asks("apply_patch", json!({"command":patch}));
    assert_eq!(out.status.code(), Some(2));
    let outside = shop.root.join("elsewhere.py");
    let out = shop.asks("Write", json!({"file_path":outside,"content":"x"}));
    assert_eq!(out.status.code(), Some(2));

    let found = shop.done(&["blocked"])["blocked"].take();
    let row = |list: &str, file: &str| {
        let rows = found[list].as_array().unwrap();
        rows.iter().find(|r| r["file"] == file).cloned()
    };
    let fee = row("connected", "fee.py").unwrap();
    assert_eq!(fee["count"], 2, "{fee}");
    assert_eq!(fee["via"], "pay.py");
    assert_eq!(fee["canAllow"], true);
    assert_eq!(fee["rule"], "locked");
    assert_eq!(row("connected", "tax.py").unwrap()["via"], "Pay");
    let login = row("other", "login.py").unwrap();
    assert_eq!(login["ops"], json!(["edit", "delete"]));
    assert_eq!(login["canAllow"], false);
    assert_eq!(row("other", "CLAUDE.md").unwrap()["canAllow"], false);
    let away = row("other", &outside.to_str().unwrap().replace('\\', "/")).unwrap();
    assert_eq!(away["rule"], "outside");
    assert!(row("connected", "pay.py").is_none() && row("other", "pay.py").is_none());

    // The report says so, even when nothing else came of it.
    shop.git(&["stash", "-qu"]);
    let said = shop.coevon(&["report", "--no-open"]);
    let said = String::from_utf8_lossy(&said.stdout).into_owned();
    assert!(said.contains("No file was changed."), "{said}");
    assert!(said.contains("the limit may be too tight"), "{said}");
    assert!(said.contains("fee.py  · Attempts: 2"), "{said}");
    shop.git(&["stash", "pop", "-q"]);

    // Only what is connected can be let in, and just that.
    for file in ["login.py", "CLAUDE.md", "nowhere.py"] {
        let out = shop.coevon(&["blocked", "--allow", file]);
        assert!(!out.status.success(), "{file}");
    }
    let inside = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .env("ARCHMAP_TASK_REPO", &shop.repo)
        .args(["blocked", "--allow", "fee.py"])
        .output()
        .unwrap();
    assert!(!inside.status.success(), "a task widened its own limit");
    assert!(!shop.edits("fee.py"));
    let left = shop.done(&["blocked", "--allow", "fee.py"])["blocked"].take();
    assert_eq!(left["connected"].as_array().unwrap().len(), 1, "{left}");
    assert!(shop.edits("fee.py") && shop.edits("pay.py"));
    assert!(!shop.edits("login.py"));
    let out = shop.asks("Edit", json!({"file_path":shop.repo.join("login.py")}));
    let words = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(words.contains("stage:A, fee.py"), "{words}");
    let scope = shop.done(&["connect"])["scope"].take();
    assert_eq!(scope["files"], json!(["fee.py", "pay.py"]));

    shop.done(&["blocked", "--clear"]);
    assert_eq!(shop.done(&["blocked"])["blocked"], Value::Null);
    assert!(
        shop.edits("fee.py"),
        "clearing the records changed the limit"
    );
    // Choosing again starts over.
    shop.edits("login.py");
    shop.done(LIMIT);
    assert_eq!(shop.done(&["blocked"])["blocked"], Value::Null);
    assert!(!shop.edits("fee.py"));
}

#[test]
fn a_report_leaves_out_what_was_refused_before_the_commit_it_starts_from() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report"]].concat());
    shop.edits("login.py");
    shop.set("pay.py", "def pay():\n    return 4\n");
    let said = shop.stop().unwrap();
    assert!(said.contains("Blocked edits, by file: 1."), "{said}");
    let later = "2099-01-01T00:00:00Z";
    let out = shop
        .env(&mut Command::new("git"))
        .env("GIT_COMMITTER_DATE", later)
        .args(["commit", "-qam", "accepted"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    shop.set("pay.py", "def pay():\n    return 5\n");
    let report = shop.coevon(&["report", "--no-open", "--json"]);
    let report: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(report["report"]["blocked"], Value::Null, "{report}");
}

fn approval_shop() -> Shop {
    let shop = Shop::new();
    shop.set("fee.py", "def fee():\n    return pay()\n");
    shop.set("tax.py", "def tax():\n    return fee()\n");
    shop.git(&["add", "fee.py", "tax.py"]);
    shop.done(&[LIMIT, &["--report", "--test", "git no-such-command"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "configured"]);
    shop
}

#[test]
fn guard_reads_the_limit_after_the_tool_finishes_its_input() {
    let shop = approval_shop();
    let mut child = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .arg("guard")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let event = json!({"hook_event_name":"PreToolUse","cwd":shop.repo,"tool_name":"Edit",
        "tool_input":{"file_path":shop.repo.join("pay.py")}});
    // A pipe larger than its buffer synchronizes with the reader without a timed sleep.
    let mut input = child.stdin.take().unwrap();
    input.write_all(&vec![b' '; 1024 * 1024]).unwrap();
    shop.done(&[
        "init",
        "--agents",
        "--client",
        "claude,codex",
        "--allow",
        "stage:B",
    ]);
    input.write_all(event.to_string().as_bytes()).unwrap();
    drop(input);
    let result = child.wait_with_output().unwrap();
    assert_eq!(result.status.code(), Some(2), "{result:?}");
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 1);
}

#[test]
fn moving_a_connected_file_never_offers_either_endpoint_as_an_edit() {
    let shop = approval_shop();
    let moved = "*** Begin Patch\n*** Update File: fee.py\n*** Move to: elsewhere.py\n@@\n-a\n+b\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":moved}))
            .status
            .code(),
        Some(2)
    );
    let answer = shop.done(&["blocked"]);
    let from = &answer["blocked"]["connected"][0];
    assert_eq!(from["file"], "fee.py");
    assert_eq!(from["ops"], json!(["move"]));
    assert_eq!(from["canAllow"], false);
    assert_eq!(answer["blocked"]["other"][0]["ops"], json!(["move"]));
    assert!(!shop
        .coevon(&["blocked", "--allow", "fee.py"])
        .status
        .success());
    let twice = "*** Begin Patch\n*** Update File: fee.py\n@@\n-a\n+b\n*** Update File: fee.py\n@@\n-c\n+d\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":twice}))
            .status
            .code(),
        Some(2)
    );
    let after = shop.done(&["blocked", "--allow", "fee.py"]);
    assert_eq!(after["widened"][0]["attempts"], 1);
    assert_eq!(after["blocked"]["connected"][0]["ops"], json!(["move"]));
}

#[test]
fn approval_only_options_never_clear_the_refusal_log() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let before = fs::read(&log).unwrap();
    for args in [
        &["--reason", "comment"][..],
        &["--note", "comment"],
        &["--reason-stdin"],
        &["--source", "desktop"],
    ] {
        let out = shop.coevon(&[&["blocked", "--clear"][..], args].concat());
        assert!(!out.status.success(), "{args:?}");
        assert_eq!(fs::read(&log).unwrap(), before);
    }
}

#[test]
fn invalid_patch_headers_and_path_aliases_cannot_establish_an_approval() {
    let shop = approval_shop();
    for patch in [
        "*** Update File: fee.py",
        "*** Begin Patch\n*** Update File: fee.py\n@@\n context\n*** End Patch",
        "*** Begin Patch\n*** Update File: fee.py\n??\n*** End Patch",
        "*** Begin Patch\n*** Update File: fee.py\n@@\n-x\n+y\n*** End Patch\nextra",
    ] {
        assert_eq!(
            shop.asks("apply_patch", json!({"command":patch}))
                .status
                .code(),
            Some(2)
        );
    }
    assert!(shop.done(&["blocked"])["blocked"].is_null());
    assert!(!shop.edits("missing/../fee.py"));
    assert_eq!(
        shop.done(&["blocked"])["blocked"]["connected"][0]["canAllow"],
        false
    );
    assert!(!shop
        .coevon(&["blocked", "--allow", "fee.py"])
        .status
        .success());
}

#[test]
fn a_selected_file_that_disappears_or_becomes_linked_is_a_real_refusal() {
    let shop = approval_shop();
    let pay = shop.repo.join("pay.py");
    fs::remove_file(&pay).unwrap();
    assert!(!shop.edits("pay.py"));
    fs::hard_link(shop.repo.join("login.py"), &pay).unwrap();
    assert!(!shop.edits("pay.py"));
    let row = shop.done(&["blocked"])["blocked"]["connected"][0].take();
    assert_eq!(row["file"], "pay.py");
    assert_eq!(row["count"], 2);
    assert_eq!(row["rule"], "unavailable");
    assert_eq!(row["canAllow"], false);
    let r = shop.done(&["report", "--json", "--no-open"]);
    assert!(r["report"]["brief"]
        .as_str()
        .unwrap()
        .contains("Edit unavailable"));
    assert!(!shop
        .coevon(&["blocked", "--allow", "pay.py"])
        .status
        .success());
}

#[test]
fn the_desktop_must_approve_or_clear_the_review_it_actually_saw() {
    let shop = approval_shop();
    let map = "docs/arch-map.json";
    let mut doc: Value = serde_json::from_str(&shop.read(map)).unwrap();
    doc["stages"].as_array_mut().unwrap().push(json!({
        "id":"C","name":"Fee","nodes":[{"id":"C1","title":"Fee","code":["fee.py:fee"]}]
    }));
    doc["links"] =
        json!([{"from":"A1","to":"C1","label":"fee"},{"from":"B1","to":"C1","label":"fee"}]);
    shop.set(map, &doc.to_string());
    shop.done(LIMIT);
    assert!(!shop.edits("fee.py"));
    let review = || shop.done(&["blocked"])["blocked"].take();
    let offer = |b: &Value| {
        format!(
            "--expected={}",
            b["connected"][0]["expected"].as_str().unwrap()
        )
    };
    let approve = |expected: &str| {
        shop.coevon(&[
            "blocked",
            "--allow=fee.py",
            "--source=desktop",
            "--reason",
            "reviewed",
            expected,
        ])
    };
    let initial = review();
    let clear = format!("--expected={}", initial["expected"].as_str().unwrap());
    assert_eq!(initial["connected"][0]["via"], "Pay");
    assert!(!shop.edits("login.py"));
    assert!(!shop
        .coevon(&["blocked", "--clear", &clear])
        .status
        .success());
    let after = review();
    assert_eq!(after["count"], 2);
    // The static link remains, but the person has not seen the new file.
    shop.set("fee.py", "def fee():\n    return 998\n");
    assert!(!approve(&offer(&after)).status.success());
    let pay = review();
    shop.done(&[
        "init",
        "--agents",
        "--client",
        "claude,codex",
        "--allow",
        "stage:B",
    ]);
    assert!(!shop.edits("fee.py"));
    let login = review();
    assert_eq!(login["connected"][0]["via"], "Login");
    assert!(!approve(&offer(&pay)).status.success());
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 0);
    let out = approve(&offer(&login));
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(answer["widened"][0]["via"], "Login");
    assert_eq!(answer["widened"][0]["source"], "desktop");
    assert!(!shop.edits("pay.py"));
    let clear = format!("--expected={}", review()["expected"].as_str().unwrap());
    let cleared = shop.done(&["blocked", "--clear", &clear]);
    assert!(cleared["blocked"].is_null());
    assert_eq!(cleared["widenedCount"], 1);
}

#[test]
fn a_legacy_140_receipt_remains_readable_without_claiming_a_unique_limit() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "original note"]);
    let path = shop.blocked_log().with_file_name("selection.json");
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    old["setup"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| !k.starts_with('/'));
    fs::write(&path, old.to_string()).unwrap();
    // The 1.4.0 reader compares this ID and discards any other rows on its next append.
    let receipt: Value =
        serde_json::from_slice(&fs::read(path.with_file_name("widened.jsonl")).unwrap()).unwrap();
    let legacy = json!([old["revision"], old["source"], old["groups"]]);
    assert_eq!(
        receipt["limit"],
        archmap_infra::evidence::digest(legacy.to_string().as_bytes())
    );
    fs::remove_file(path.with_file_name("widened.index")).unwrap();
    let current = shop.done(&["blocked"]);
    assert_eq!(current["widenedCount"], 1);
    assert_eq!(current["widened"][0]["reason"], "original note");
    assert_eq!(current["widened"][0]["legacy"], true);
    assert!(current["widened"][0]["detail"]
        .as_str()
        .unwrap()
        .contains("Older record"));
    assert!(!shop.edits("tax.py"));
    let after = shop.done(&["blocked", "--allow", "tax.py"]);
    assert_eq!(after["widenedCount"], 2);
    assert_eq!(after["widened"][1]["reason"], "original note");
    assert_eq!(shop.done(&["blocked", "--clear"])["widenedCount"], 2);

    // A later refusal from a 1.3.2 reset has the same file but a different event.
    let unrelated = json!({"at":receipt["lastBlockedAt"],"file":"fee.py","op":"edit",
        "tool":"Edit","rule":"locked","event":"another-run"});
    fs::write(shop.blocked_log(), format!("{unrelated}\n")).unwrap();
    for answer in [
        shop.done(&["blocked"]),
        shop.done(&["blocked", "--clear"]),
        shop.done(&["blocked"]),
    ] {
        assert_eq!(answer["unrecorded"], json!(["fee.py"]));
        assert!(!answer.to_string().contains("original note"));
        assert_eq!(answer["widenedCount"], 1);
        assert_eq!(answer["widened"][0]["file"], "tax.py");
    }
}

#[test]
fn an_approval_alone_survives_clear_and_reports_the_original_evidence() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    assert!(!shop.edits("fee.py"));
    assert!(shop.stop().unwrap().contains("Blocked edits, by file: 1"));
    let log = shop.blocked_log();
    let refused = fs::read_to_string(&log).unwrap();
    let last: Value = serde_json::from_str(refused.lines().last().unwrap()).unwrap();
    let why = "修正舍入 </script><b> 费用";
    let out = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .env(
            if cfg!(windows) { "USERNAME" } else { "USER" },
            "local-reviewer",
        )
        .args([
            "blocked", "--allow", "fee.py", "--allow", "fee.py", "--reason", why,
        ])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let approved: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(approved["allowed"], json!(["fee.py"]));
    assert!(approved["blocked"].is_null());
    assert_eq!(approved["widenedCount"], 1);
    let row = &approved["widened"][0];
    assert_eq!(row["file"], "fee.py");
    assert_eq!(row["via"], "pay.py");
    assert_eq!(row["source"], "cli");
    assert_eq!(row["actor"], "local-reviewer");
    assert_eq!(row["reason"], why);
    assert_eq!(row["attempts"], 2);
    assert_eq!(row["tools"], json!(["Edit"]));
    assert_eq!(row["event"], last["event"]);
    assert_eq!(row["lastBlockedAt"], last["at"]);
    assert!(row["at"].as_i64().unwrap() >= last["at"].as_i64().unwrap());
    assert_eq!(refused, fs::read_to_string(&log).unwrap());
    let saved: Value =
        serde_json::from_slice(&fs::read(log.with_file_name("selection.json")).unwrap()).unwrap();
    // Installed 1.3.2 hooks reject unknown selection fields, even after an upgrade.
    assert!(saved.get("widened").is_none());
    assert_eq!(saved["added"], json!(["fee.py"]));
    let journal = log.with_file_name("widened.jsonl");
    let receipt: Value = serde_json::from_slice(&fs::read(&journal).unwrap()).unwrap();
    assert_eq!(receipt["reason"], why);
    assert!(receipt.get("detail").is_none());
    assert!(!shop
        .coevon(&["blocked", "--allow", "fee.py"])
        .status
        .success());
    let cleared = shop.done(&["blocked", "--clear"]);
    assert!(!log.exists());
    assert_eq!(cleared["widened"], approved["widened"]);
    let said = shop.stop().expect("approval missing from Stop");
    assert!(
        said.contains("Explicitly allowed files: 1") && said.contains("No test was run."),
        "{said}"
    );
    assert!(!said.contains("local-reviewer") && !said.contains(why));
    assert_eq!(shop.stop(), None);
    let report = shop.done(&["report", "--json", "--strict", "--no-open"]);
    let r = &report["report"];
    assert_eq!(r["widened"], approved["widened"]);
    assert_eq!(r["count"], 0);
    assert_eq!(r["verdict"], "look");
    let brief = r["brief"].as_str().unwrap();
    for word in [
        "Explicitly allowed",
        "fee.py",
        "pay.py",
        "Command line",
        "local-reviewer",
        why,
    ] {
        assert!(brief.contains(word), "{brief}");
    }
    let html = fs::read_to_string(report["html"].as_str().unwrap()).unwrap();
    assert!(html.contains(r"\u003c/script\u003e\u003cb\u003e"));
    assert!(!html.contains(why));
    assert!(shop.try_git(&["status", "--porcelain"]).stdout.is_empty());

    // Breaking the call must not change which evidence qualified the file.
    shop.set("fee.py", "def fee():\n    return 0\n");
    shop.done(&["index"]);
    let report = shop.done(&["report", "--json", "--no-open", "--allow", "pay.py"]);
    assert_eq!(report["report"]["widened"][0]["via"], "pay.py");
    assert_eq!(report["report"]["scope"]["state"], "out");
    let later = shop
        .env(&mut Command::new("git"))
        .env("GIT_COMMITTER_DATE", "2099-01-01T00:00:00Z")
        .args(["commit", "-qam", "accepted"])
        .output()
        .unwrap();
    assert!(later.status.success());
    assert!(shop.done(&["report", "--json", "--no-open"])["report"].is_null());
    let earlier = shop.done(&["report", "--json", "--no-open", "--since", "HEAD~1"]);
    assert_eq!(earlier["report"]["widenedCount"], 1);
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 1);
    shop.done(&[LIMIT, &["--preview"]].concat());
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 1);
    shop.done(LIMIT);
    assert_eq!(shop.done(&["blocked"])["widened"], json!([]));
    assert!(!journal.exists());
    assert!(!journal.with_file_name("widened.index").exists());
    assert!(!shop.edits("fee.py"));
}

#[test]
fn approval_batches_require_every_original_link_and_a_valid_reason() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    assert!(!shop.edits("tax.py"));
    let path = shop.blocked_log().with_file_name("selection.json");
    let original = fs::read(&path).unwrap();
    for args in [
        vec!["blocked", "--allow", "fee.py", "--allow", "tax.py"],
        vec!["blocked", "--reason", "missing file"],
        vec!["blocked", "--source", "desktop"],
        vec!["blocked", "--allow", "fee.py", "--source", "other"],
        vec!["blocked", "--allow", "fee.py", "--reason", "   "],
        vec!["blocked", "--allow", "fee.py", "--reason", "line\nbreak"],
        vec!["blocked", "--allow", "fee.py", "--note", "spoof\u{202e}"],
        vec![
            "blocked",
            "--allow",
            "fee.py",
            "--reason",
            &"字".repeat(241),
        ],
    ] {
        assert!(!shop.coevon(&args).status.success(), "{args:?}");
    }
    assert_eq!(original, fs::read(&path).unwrap());
    let patch = "*** Begin Patch\n*** Delete File: fee.py\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":patch}))
            .status
            .code(),
        Some(2)
    );
    let mut child = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .args([
            "blocked",
            "--allow=fee.py",
            "--source=desktop",
            "--reason-stdin",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all("  - 收费规则  \r\n".as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let answer: Value = serde_json::from_slice(&out.stdout).unwrap();
    let row = &answer["widened"][0];
    assert_eq!(row["reason"], "- 收费规则");
    assert_eq!(row["source"], "desktop");
    assert_eq!(row["attempts"], 1, "a deletion is not an approved edit");
    assert_eq!(row["tools"], json!(["Edit"]));
    assert_eq!(answer["blocked"]["count"], 2);
    let later = shop.done(&["blocked", "--allow", "tax.py"]);
    assert_eq!(later["widenedCount"], 2);
    assert_eq!(later["widened"][0]["via"], "fee.py");
    assert!(later["widened"][0].get("reason").is_none());
    assert_eq!(later["widened"][1], *row);
    assert!(shop.edits("fee.py") && shop.edits("tax.py"));
    shop.done(&["init", "--agents", "--unprotect"]);
    assert!(!path.exists());
    assert!(!path.with_file_name("widened.jsonl").exists());
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 0);
}

#[test]
fn concurrent_approvals_record_one_decision_per_file() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let mut children: Vec<_> = ["first", "second"]
        .iter()
        .map(|note| {
            shop.env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
                .args(["blocked", "--allow", "fee.py", "--note", note])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap()
        })
        .collect();
    let results: Vec<_> = children
        .iter_mut()
        .map(|c| c.wait().unwrap().success())
        .collect();
    assert_ne!(results[0], results[1]);
    let answer = shop.done(&["blocked"]);
    assert_eq!(answer["widenedCount"], 1);
    assert_eq!(
        answer["widened"][0]["reason"],
        if results[0] { "first" } else { "second" }
    );
    assert!(shop.edits("fee.py"));
}

#[test]
fn an_approval_that_cannot_be_saved_never_widens_the_limit() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let path = shop.blocked_log().with_file_name("selection.json");
    let before = fs::read(&path).unwrap();
    let journal = path.with_file_name("widened.jsonl");
    // Even a hard link with an ordinary local name must never be treated as the journal.
    shop.set("notes.txt", "");
    fs::hard_link(shop.repo.join("notes.txt"), &journal).unwrap();
    assert!(shop.edits("pay.py"));
    assert_eq!(
        shop.done(&["blocked"])["blocked"]["connected"][0]["canAllow"],
        false
    );
    assert!(!shop
        .coevon(&["blocked", "--allow", "fee.py"])
        .status
        .success());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(shop.read("notes.txt"), "");
    fs::remove_file(&journal).unwrap();
    fs::write(&journal, b"{unfinished").unwrap();
    assert!(!shop
        .coevon(&["blocked", "--allow", "fee.py"])
        .status
        .success());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert_eq!(fs::read(&journal).unwrap(), b"{unfinished");
    assert!(!shop.edits("fee.py"));
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 0);
}

#[test]
fn one_unreadable_journal_never_hides_the_other() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "accepted fee"]);
    let log = shop.blocked_log();
    fs::remove_file(&log).unwrap();
    fs::create_dir(&log).unwrap();
    let review = shop.done(&["blocked"]);
    assert_eq!(review["blockedUnreadable"], true);
    assert_eq!(review["widenedCount"], 1);
    assert!(review["auditWarning"].is_string());
    let report = shop.coevon(&["report", "--strict", "--json", "--no-open"]);
    assert!(!report.status.success());
    let data: Value = serde_json::from_slice(&report.stdout).unwrap();
    assert_eq!(data["report"]["widenedCount"], 1);
    assert_eq!(data["report"]["blockedUnreadable"], true);
    fs::remove_dir(&log).unwrap();
    assert!(!shop.edits("tax.py"));
    let index = log.with_file_name("widened.index");
    fs::write(&index, r#"["PRIVATE"]"#).unwrap();
    let review = shop.done(&["blocked"]);
    assert_eq!(review["auditIncomplete"], true);
    assert_eq!(review["widenedCount"], 1);
    assert_eq!(review["blocked"]["count"], 1);
    let rejected = shop.coevon(&["blocked", "--allow", "tax.py"]);
    assert!(!rejected.status.success());
    assert!(!String::from_utf8_lossy(&rejected.stderr).contains("PRIVATE"));
    assert_eq!(fs::read_to_string(&index).unwrap(), r#"["PRIVATE"]"#);
}

#[test]
fn a_damaged_approval_journal_preserves_evidence_and_never_echoes_bad_rows() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "reviewed fee"]);
    assert!(!shop.edits("tax.py"));
    let journal = shop.blocked_log().with_file_name("widened.jsonl");
    let row = fs::read(&journal).unwrap();
    let mut bad = row.clone();
    bad.extend_from_slice(b"{\"source\":\"PRIVATE-BAD-ROW\"}\n\xff\n");
    bad.extend_from_slice(&row);
    fs::write(&journal, &bad).unwrap();
    let answer = shop.done(&["blocked"]);
    assert_eq!(answer["widenedCount"], 1);
    assert_eq!(answer["widened"][0]["reason"], "reviewed fee");
    assert_eq!(answer["auditIncomplete"], true);
    assert_eq!(answer["blocked"]["connected"][0]["canAllow"], false);
    assert!(!answer.to_string().contains("PRIVATE-BAD-ROW"));
    let out = shop.coevon(&["blocked", "--allow", "tax.py"]);
    assert!(!out.status.success());
    assert_eq!(fs::read(&journal).unwrap(), bad);
    let report = shop.coevon(&["report", "--strict", "--json", "--no-open"]);
    assert!(!report.status.success());
    let data: Value = serde_json::from_slice(&report.stdout).unwrap();
    let r = &data["report"];
    assert_eq!(r["verdict"], "stop");
    assert_eq!(r["widenedCount"], 1);
    assert_eq!(r["blocked"]["count"], 1);
    assert!(r["brief"].as_str().unwrap().contains("widened.jsonl"));
    let message = shop.stop().unwrap();
    assert!(message.contains("widened.jsonl"), "{message}");
    assert!(!message.contains("PRIVATE-BAD-ROW") && !message.contains("reviewed fee"));
    assert_eq!(shop.stop(), None);
    let answer = shop.done(&["blocked", "--clear"]);
    assert!(answer["blocked"].is_null());
    assert_eq!(answer["auditIncomplete"], true);
    fs::write(&journal, row).unwrap();
    assert!(!shop.edits("tax.py"));
    assert_eq!(
        shop.done(&["blocked", "--allow", "tax.py"])["widenedCount"],
        2
    );
}

#[test]
fn missing_or_changed_approval_never_silently_certifies_the_work() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "checked"]);
    let journal = shop.blocked_log().with_file_name("widened.jsonl");
    let row = fs::read_to_string(&journal).unwrap();
    fs::remove_file(&journal).unwrap();
    let r = shop.done(&["report", "--json", "--no-open"])["report"].take();
    assert_eq!(r["verdict"], "stop");
    assert_eq!(r["unrecorded"], json!(["fee.py"]));
    assert_eq!(r["widenedCount"], 0);
    assert!(
        shop.edits("fee.py"),
        "approval history is never a second source of permission"
    );
    assert!(!shop.edits("tax.py"));
    assert!(!shop
        .coevon(&["blocked", "--allow", "tax.py"])
        .status
        .success());
    fs::write(&journal, row.replace("checked", "different")).unwrap();
    let data = shop.done(&["blocked"]);
    assert_eq!(data["auditIncomplete"], true);
    assert_eq!(data["widenedCount"], 0);
    assert!(!data.to_string().contains("different"));
    shop.done(LIMIT);
    assert!(!journal.exists());
    assert!(!shop.edits("fee.py"));
}

#[test]
fn identical_legacy_reselection_does_not_inherit_another_approval_reason() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "another run"]);
    let path = shop.blocked_log().with_file_name("selection.json");
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    // Old releases could select the same features and file again, without touching the new journal.
    old["setup"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| !k.starts_with('/'));
    fs::write(&path, old.to_string()).unwrap();
    let review = shop.done(&["blocked"]);
    assert_eq!(review["widenedCount"], 0);
    assert_eq!(review["unrecorded"], json!(["fee.py"]));
    assert!(!review.to_string().contains("another run"));
    assert!(!shop.edits("tax.py"));
    let answer = shop.done(&["blocked", "--allow", "tax.py"]);
    assert_eq!(answer["widenedCount"], 1);
    assert_eq!(answer["unrecordedCount"], 1);
}

#[test]
fn a_prepared_approval_is_invisible_until_the_selection_commits() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py"]);
    assert!(!shop.edits("tax.py"));
    let path = shop.blocked_log().with_file_name("selection.json");
    let before = fs::read(&path).unwrap();
    shop.done(&["blocked", "--allow", "tax.py", "--reason", "interrupted"]);
    // A writer killed after replacing the journal, before replacing the permission file.
    fs::write(&path, before).unwrap();
    let pending = shop.done(&["blocked"]);
    assert_eq!(pending["widenedCount"], 1);
    assert_eq!(pending["widened"][0]["file"], "fee.py");
    assert_eq!(pending["blocked"]["connected"][0]["file"], "tax.py");
    let report = shop.done(&["report", "--no-open", "--json"]);
    assert_eq!(report["report"]["widenedCount"], 1);
    assert!(!shop.edits("tax.py"));
    let done = shop.done(&["blocked", "--allow", "tax.py", "--reason", "confirmed"]);
    assert_eq!(done["widenedCount"], 2);
    assert_eq!(done["widened"][0]["reason"], "confirmed");
    let journal = fs::read_to_string(path.with_file_name("widened.jsonl")).unwrap();
    assert_eq!(journal.lines().count(), 2);
    assert!(!journal.contains("interrupted"));
}

#[test]
fn old_added_files_remain_allowed_without_inventing_receipts() {
    let shop = approval_shop();
    let path = shop.blocked_log().with_file_name("selection.json");
    let mut old: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    old["files"] = json!(["fee.py", "pay.py"]);
    old["added"] = json!(["fee.py"]);
    assert!(old.get("widened").is_none());
    fs::write(&path, old.to_string()).unwrap();
    assert!(shop.edits("fee.py"));
    let clean = shop.done(&["report", "--json", "--no-open"]);
    assert_eq!(clean["report"]["unrecorded"], json!(["fee.py"]));
    assert_eq!(clean["report"]["widenedCount"], 0);
    assert_eq!(clean["report"]["verdict"], "look");
    let message = shop.stop().unwrap();
    assert!(
        message.contains("without a matching approval record: 1") && !message.contains("fee.py"),
        "{message}"
    );
    assert_eq!(shop.stop(), None);
    assert!(!shop.edits("tax.py"));
    let answer = shop.done(&[
        "blocked",
        "--allow",
        "tax.py",
        "--reason",
        &"字".repeat(240),
    ]);
    assert_eq!(answer["widenedCount"], 1);
    assert_eq!(answer["widened"][0]["via"], "fee.py");
    assert_eq!(answer["widened"][0]["reason"], "字".repeat(240));
    assert!(shop.edits("tax.py") && shop.edits("fee.py"));
}

#[test]
fn blocked_links_need_current_code_at_both_ends() {
    let shop = Shop::new();
    let calls_login = "def pay():\n    return login()\n";
    let login = shop.read("login.py");
    shop.set("pay.py", calls_login);
    shop.done(LIMIT);
    assert!(!shop.edits("login.py"));
    let connected = || shop.done(&["blocked"])["blocked"]["connected"].take();
    assert_eq!(connected()[0]["via"], "pay.py");
    for (file, changed, original) in [
        ("login.py", "def other():\n    return 2\n", login.as_str()),
        ("pay.py", "def pay():\n    return other()\n", calls_login),
    ] {
        shop.set(file, changed);
        assert_eq!(connected(), json!([]), "stale {file}");
        assert!(!shop
            .coevon(&["blocked", "--allow", "login.py"])
            .status
            .success());
        assert!(!shop.edits("login.py"));
        shop.set(file, original);
    }
    shop.set("login.py", "def login():\n    return 3\n");
    shop.done(&["index"]);
    assert_eq!(connected()[0]["canAllow"], true);
    shop.done(&["blocked", "--allow", "login.py"]);
    assert!(shop.edits("login.py"));
}

#[test]
fn blocked_only_stop_reports_each_new_attempt_once() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report", "--test", "git no-such-command"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "configured"]);
    assert_eq!(shop.stop(), None);
    for _ in 0..2 {
        assert!(!shop.edits("login.py"));
        let said = shop.stop().expect("no report for a refused edit");
        assert!(said.contains("Blocked edits, by file: 1."), "{said}");
        assert!(said.contains("No file was changed."), "{said}");
        assert!(said.contains("No test was run."), "{said}");
        let page = said.lines().last().unwrap().split_once(": ").unwrap().1;
        let html = fs::read_to_string(page).unwrap();
        assert!(html.contains("login.py  · Attempts:"));
        assert_eq!(shop.stop(), None, "same event reported twice");
    }
    let manual = shop.done(&["report", "--json", "--no-open", "--test", "git --version"]);
    assert_eq!(manual["report"]["test"]["passed"], true);
    assert_eq!(manual["report"]["verdict"], "look", "no work to approve");
    let preview = shop.done(&[LIMIT, &["--preview"]].concat());
    let log = shop.blocked_log();
    assert!(
        preview["paths"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(Value::as_str)
            .any(|path| Path::new(path) == log),
        "{preview}"
    );
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 1);
    shop.done(&["blocked", "--clear"]);
    assert_eq!(shop.stop(), None);
    shop.set("pay.py", "def pay():\n    return 3\n");
    let said = shop.stop().unwrap();
    assert!(said.contains("Failed: git no-such-command"), "{said}");
    assert!(!shop.edits("login.py"));
    let said = shop.stop().unwrap();
    assert!(said.contains("No test was run."), "{said}");
    assert!(!said.contains("1 file was changed."), "{said}");
}

#[test]
fn blocked_patch_does_not_lose_the_refusal_after_many_allowed_edits() {
    let shop = Shop::new();
    shop.done(LIMIT);
    let allowed = "*** Update File: pay.py\n@@\n-a\n+b\n".repeat(64);
    let patch =
        format!("*** Begin Patch\n{allowed}*** Update File: login.py\n@@\n-a\n+b\n*** End Patch");
    let out = shop.asks("apply_patch", json!({"command":patch}));
    assert_eq!(out.status.code(), Some(2));
    let found = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(found["count"], 1, "{found}");
    assert_eq!(found["other"][0]["file"], "login.py");
}

#[test]
fn a_torn_utf8_tail_cannot_hide_a_refusal_before_the_next_write() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "configured"]);
    assert!(!shop.edits("login.py"));
    let log = shop.blocked_log();
    let mut bytes = fs::read(&log).unwrap();
    bytes.extend_from_slice(b"{\"at\":123,\"file\":\"\xe5\xa4");
    fs::write(&log, &bytes).unwrap();
    let said = shop
        .stop()
        .expect("the last complete refusal is still pending");
    assert!(said.contains("Blocked edits, by file: 1."), "{said}");
    assert_eq!(shop.stop(), None);
    let found = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(found["other"][0]["file"], "login.py");
    assert_eq!(fs::read(&log).unwrap(), bytes);
    assert!(!shop.edits("next.py"));
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 2);
}

#[test]
fn a_partial_row_cannot_repeat_a_legacy_stop_receipt() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report"]].concat());
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "configured"]);
    assert!(!shop.edits("login.py"));
    let log = shop.blocked_log();
    let mut record: Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
    record.as_object_mut().unwrap().remove("event");
    fs::write(&log, format!("{record}\n")).unwrap();
    assert!(shop.stop().is_some());
    fs::write(&log, format!("{record}\n{{\"at\":12")).unwrap();
    assert_eq!(shop.stop(), None);
    fs::write(&log, format!("{record}\n{record}\n")).unwrap();
    assert!(shop.stop().is_some());
    assert_eq!(shop.stop(), None);
}

#[test]
fn malformed_rows_do_not_fabricate_paths_or_hide_later_records() {
    let shop = Shop::new();
    shop.done(LIMIT);
    assert!(!shop.edits("login.py"));
    let log = shop.blocked_log();
    let mut damaged = fs::read(&log).unwrap();
    let at = damaged.windows(8).position(|s| s == b"login.py").unwrap();
    damaged[at] = 0xff;
    fs::write(&log, &damaged).unwrap();
    assert!(!shop.edits("second.py"));
    let found = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(found["count"], 1, "{found}");
    assert_eq!(found["other"][0]["file"], "second.py");
}

#[test]
fn an_interrupted_last_record_does_not_swallow_the_next_refusal() {
    let shop = Shop::new();
    shop.done(LIMIT);
    let path = shop.blocked_log();
    fs::write(&path, b"{\"at\":123,\"file\":\"part").unwrap();
    assert!(!shop.edits("login.py"));
    let found = &shop.done(&["blocked"])["blocked"];
    assert_eq!(found["count"], 1, "{found}");
    assert_eq!(found["other"][0]["file"], "login.py");
    let mut prior = fs::read(&path).unwrap();
    prior.extend_from_slice(b"{\"at\":124,\"file\":\"\xe5\xa4");
    fs::write(&path, prior).unwrap();
    assert!(!shop.edits("next.py"));
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 2);
    let text = fs::read_to_string(&path).unwrap();
    fs::write(&path, text.trim_end()).unwrap();
    assert!(!shop.edits("third.py"));
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 3);
}

#[test]
fn blocked_log_never_appends_to_another_file_and_clear_reports_errors() {
    let shop = Shop::new();
    shop.done(LIMIT);
    let log = shop.blocked_log();
    let original = shop.read("pay.py");
    fs::hard_link(shop.repo.join("pay.py"), &log).unwrap();
    assert!(!shop.edits("login.py"));
    assert_eq!(shop.read("pay.py"), original);
    fs::remove_file(&log).unwrap();
    fs::create_dir(&log).unwrap();
    assert!(!shop.coevon(&["blocked", "--clear"]).status.success());
    shop.done(&["init", "--agents", "--unprotect"]);
    assert!(!log.with_file_name("selection.json").exists());
    fs::remove_dir(&log).unwrap();
    shop.done(&["blocked", "--clear"]);
}

#[test]
fn blocked_files_shared_by_locked_stages_are_not_evidence_of_an_allowed_neighbor() {
    let shop = Shop::new();
    shop.set("shared.py", "def shared():\n    return 1\n");
    shop.set(
        "docs/arch-map.json",
        &json!({
            "schema":2,"project":"shop","start":"A1","stages":[
                {"id":"A","name":"Pay","main":true,"nodes":[
                    {"id":"A1","title":"Pay","code":["pay.py:pay"]},
                    {"id":"A2","title":"Shared","code":["shared.py:shared"]}]},
                {"id":"B","name":"Login","nodes":[
                    {"id":"B1","title":"Login","code":["login.py:login","shared.py:shared"]}]}
            ],"links":[{"from":"A2","to":"B1","label":"uses"}]
        })
        .to_string(),
    );
    assert_eq!(shop.done(LIMIT)["allowed"], json!(["pay.py"]));
    assert!(!shop.edits("shared.py"));
    assert!(!shop.edits("login.py"));
    let blocked = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(blocked["connected"], json!([]), "{blocked}");
    assert_eq!(blocked["count"], 2);
}

#[test]
fn blocked_totals_include_connections_beyond_the_visible_rows() {
    let shop = Shop::new();
    let mut patch = String::from("*** Begin Patch\n");
    for i in 0..105 {
        let file = format!("caller{i:03}.py");
        shop.set(&file, &format!("def caller{i}():\n    return pay()\n"));
        patch.push_str(&format!("*** Update File: {file}\n@@\n-a\n+b\n"));
    }
    patch.push_str("*** End Patch");
    shop.git(&["add", "-A"]);
    shop.done(&[LIMIT, &["--report"]].concat());
    assert_eq!(
        shop.asks("apply_patch", json!({"command":patch}))
            .status
            .code(),
        Some(2)
    );
    let found = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(found["count"], 105);
    assert_eq!(found["connectedCount"], 105);
    assert_eq!(found["connected"].as_array().unwrap().len(), 100);
    assert_eq!(found["other"], json!([]));
    let report = shop.done(&["report", "--no-open", "--json"]);
    let brief = report["report"]["brief"].as_str().unwrap();
    assert!(brief.contains("and 97 more"), "{brief}");
    let said = shop.stop().unwrap();
    assert!(
        said.contains("Connected to the allowed files: 105"),
        "{said}"
    );
    // The display cap is not part of the edit policy. A mixed batch must still fail as a whole.
    let bad = shop.coevon(&["blocked", "--allow", "caller104.py", "--allow", "login.py"]);
    assert!(!bad.status.success());
    assert_eq!(shop.done(&["connect"])["scope"]["files"], json!(["pay.py"]));
    let allowed = (0..105)
        .map(|i| format!("--allow=caller{i:03}.py"))
        .collect::<Vec<_>>();
    let mut args = vec!["blocked"];
    args.extend(allowed.iter().map(String::as_str));
    let answer = shop.done(&args);
    assert_eq!(answer["widenedCount"], 105);
    assert_eq!(answer["widened"].as_array().unwrap().len(), 100);
    assert_eq!(answer["widened"][0]["file"], "caller104.py");
    assert!(answer["blocked"].is_null());
    let saved = fs::read_to_string(shop.blocked_log().with_file_name("widened.jsonl")).unwrap();
    assert_eq!(saved.lines().count(), 105);
    let report = shop.done(&["report", "--no-open", "--json"]);
    assert_eq!(report["report"]["widenedCount"], 105);
    assert!(report["report"]["brief"]
        .as_str()
        .unwrap()
        .contains("and 97 more"));
    assert!(shop.edits("caller104.py"));
}

#[test]
fn blocked_rotation_keeps_concurrent_refusals_and_legacy_rows() {
    let shop = Shop::new();
    shop.done(LIMIT);
    let log = shop.blocked_log();
    let old = json!({"at":1,"file":"old.py","op":"edit","tool":"Edit","rule":"locked"});
    fs::write(&log, format!("{old}\n").repeat(4000)).unwrap();
    std::thread::scope(|scope| {
        for i in 0..6 {
            let shop = &shop;
            scope.spawn(move || assert!(!shop.edits(&format!("new{i}.py"))));
        }
    });
    let text = fs::read_to_string(&log).unwrap();
    assert!(text.len() <= 256 * 1024);
    assert!(text
        .lines()
        .all(|row| serde_json::from_str::<Value>(row).is_ok()));
    let found = shop.done(&["blocked"])["blocked"].take();
    assert_eq!(found["count"], 7, "{found}");
    assert_eq!(found["other"][6]["file"], "old.py");
}

#[test]
fn refused_edits_survive_a_busy_selection_writer() {
    let shop = Shop::new();
    shop.done(LIMIT);
    let log = shop.blocked_log();
    let writer = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(log.with_file_name("selection.lock"))
        .unwrap();
    writer.lock().unwrap();
    let ready = std::sync::Barrier::new(7);
    std::thread::scope(|scope| {
        let ready = &ready;
        for i in 0..6 {
            let shop = &shop;
            scope.spawn(move || {
                ready.wait();
                assert!(!shop.edits(&format!("queued{i}.py")));
            });
        }
        ready.wait();
        std::thread::sleep(std::time::Duration::from_millis(850));
        writer.unlock().unwrap();
    });
    let text = fs::read_to_string(log).unwrap();
    assert_eq!(text.lines().count(), 6);
    for i in 0..6 {
        assert!(text.contains(&format!("queued{i}.py")), "{text}");
    }
}
