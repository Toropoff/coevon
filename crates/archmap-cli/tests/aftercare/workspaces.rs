//! Limits, hooks and Stop state have to agree on the project within a checkout.
use super::{Shop, LIMIT};
use serde_json::{json, Value};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
};

#[test]
fn init_checks_the_default_directory_but_keeps_explicit_external_maps_available() {
    let shop = Shop::new();
    let folder = shop.root.join("selected");
    let outside = shop.root.join("elsewhere");
    fs::create_dir(&folder).unwrap();
    fs::create_dir(&outside).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&outside, folder.join("docs")).unwrap();
    #[cfg(windows)]
    assert!(Command::new("cmd.exe")
        .current_dir(&shop.root)
        .args(["/d", "/c", "mklink", "/j", r"selected\docs", "elsewhere"])
        .output()
        .unwrap()
        .status
        .success());
    let run = |args: &[&str]| {
        shop.env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
            .current_dir(&folder)
            .args(args)
            .output()
            .unwrap()
    };
    assert!(!run(&["init"]).status.success());
    assert!(!run(&["--map", ".", "init"]).status.success());
    assert!(!outside.join("arch-map.json").exists());
    let external = outside.join("chosen.json");
    let command = ["--map", external.to_str().unwrap(), "init"];
    assert!(run(&command).status.success());
    let original = fs::read(&external).unwrap();
    assert!(!run(&command).status.success());
    assert_eq!(fs::read(external).unwrap(), original);
}

#[test]
fn a_second_checkout_cannot_replace_the_first_checkouts_pre_commit() {
    let shop = Shop::new();
    let hooks = shop.repo.join(".git/hooks");
    shop.git(&["config", "core.hooksPath", hooks.to_str().unwrap()]);
    let other = shop.root.join("second");
    shop.git(&[
        "worktree",
        "add",
        "-q",
        "--detach",
        other.to_str().unwrap(),
        "HEAD",
    ]);
    let install = [LIMIT, &["--commits"]].concat();
    shop.done(&install);
    let original = shop.read(".git/hooks/pre-commit");
    let other_setup = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .current_dir(&other)
        .args(&install)
        .output()
        .unwrap();
    assert!(!other_setup.status.success(), "{other_setup:?}");
    assert!(!other.join("CLAUDE.md").exists());
    assert_eq!(shop.read(".git/hooks/pre-commit"), original);
    shop.set("login.py", "changed\n");
    assert!(shop
        .refused(&["commit", "-qam", "outside"])
        .contains("login.py"));
    fs::write(other.join("login.py"), "in the other tree\n").unwrap();
    shop.git(&["-C", other.to_str().unwrap(), "commit", "-qam", "elsewhere"]);
}

#[test]
fn editing_a_managed_commit_hook_preserves_it_on_both_reconfiguration_and_removal() {
    let shop = Shop::new();
    let install = [LIMIT, &["--commits"]].concat();
    shop.done(&install);
    let file = ".git/hooks/pre-commit";
    let custom = shop.read(file).replace("exec ", "echo checking\nexec ");
    shop.set(file, &custom);
    assert!(!shop.coevon(&install).status.success());
    assert_eq!(shop.read(file), custom);
    shop.done(&["init", "--agents", "--unprotect"]);
    assert_eq!(shop.read(file), custom);
}

#[test]
fn a_missing_custom_hooks_folder_does_not_fall_back_to_an_unused_hook() {
    let shop = Shop::new();
    shop.git(&["config", "core.hooksPath", ".custom-hooks/missing"]);
    let out = shop.coevon(&[LIMIT, &["--commits"]].concat());
    assert!(!out.status.success(), "{out:?}");
    assert!(!shop.repo.join(".git/hooks/pre-commit").exists());
    assert!(!shop.repo.join(".custom-hooks").exists());
    assert!(!shop.repo.join("CLAUDE.md").exists());
}

fn package() -> Shop {
    let mut shop = Shop::new();
    for name in ["pay.py", "login.py", "docs/arch-map.json"] {
        shop.set(&format!("packages/cart/{name}"), &shop.read(name));
    }
    shop.set("packages/cart/fee.py", "def fee():\n    return pay()\n");
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "package"]);
    shop.repo = shop.repo.join("packages/cart");
    shop
}

#[test]
fn package_reports_never_read_or_remember_siblings_or_expand_directory_globs() {
    let mut shop = package();
    let root = shop.repo.ancestors().nth(2).unwrap().to_owned();
    let selected = root.join("packages/c[ar]t");
    fs::rename(&shop.repo, &selected).unwrap();
    shop.repo = selected;
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "literal package name"]);
    let other = root.join("packages/cat/pay.py");
    fs::create_dir_all(other.parent().unwrap()).unwrap();
    fs::write(&other, "unrelated project").unwrap();
    shop.done(&[LIMIT, &["--report"]].concat());
    let state = shop.blocked_log().with_file_name("finish-state.json");
    let baseline = fs::read_to_string(&state).unwrap();
    assert!(!baseline.contains("packages/cat/"));
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "setup"]);
    fs::write(&other, "different project").unwrap();
    shop.git(&["add", "-A"]);
    shop.set("pay.py", "def pay():\n    return 17\n");
    #[cfg(windows)]
    let _held = {
        use std::os::windows::fs::OpenOptionsExt;
        fs::File::options()
            .read(true)
            .share_mode(0)
            .open(&other)
            .unwrap()
    };
    let report = shop.done(&["report", "--strict", "--no-open", "--json"]);
    assert_eq!(report["report"]["count"], 1, "{report}");
    assert_eq!(report["report"]["scope"]["state"], "in");
    assert!(shop.stop().unwrap().contains("1 file was changed."));
    assert_eq!(shop.stop(), None);
    let seen: Value = serde_json::from_slice(&fs::read(state).unwrap()).unwrap();
    let files = seen["files"].as_object().unwrap();
    assert_eq!(files.len(), 1);
    assert!(files.contains_key("packages/c[ar]t/pay.py"));
}

#[test]
fn package_paths_are_converted_once_for_guard_report_stop_and_commit() {
    let shop = package();
    shop.done(&[LIMIT, &["--commits", "--report"]].concat());
    let source = shop.coevon(&["slice", "fee.py:1-2"]);
    assert!(source.status.success(), "{source:?}");
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "connect"]);
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow", "fee.py", "--reason", "fee adjustment"]);
    let report = || shop.done(&["report", "--no-open", "--json"])["report"].take();
    assert_eq!(report()["widened"][0]["file"], "fee.py");
    assert!(shop.stop().unwrap().contains("Explicitly allowed files: 1"));
    shop.set("fee.py", "def fee():\n    return pay() * 2\n");
    assert_eq!(report()["scope"]["state"], "in");
    assert!(shop.stop().unwrap().contains("1 file was changed."));
    assert_eq!(shop.stop(), None);
    shop.git(&["commit", "-qam", "fee"]);
    shop.set("login.py", "outside\n");
    let out = shop.coevon(&["report", "--strict", "--no-open", "--json"]);
    assert!(!out.status.success());
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(data["report"]["scope"]["out"], json!(["login.py"]));
    assert!(shop.stop().unwrap().contains("login.py"));
    assert!(shop
        .refused(&["commit", "-qam", "outside"])
        .contains("packages/cart/login.py"));
    shop.git(&["restore", "login.py"]);
    // A same-named file outside the package is not the one reviewed.
    let checkout = shop.repo.ancestors().nth(2).unwrap();
    fs::write(checkout.join("pay.py"), "outside\n").unwrap();
    assert!(shop
        .refused(&["commit", "-qam", "outside root"])
        .contains("pay.py"));
}

#[test]
fn copied_and_external_maps_keep_the_package_limit_in_clean_and_dirty_reports() {
    for external in [false, true] {
        let shop = package();
        let map = if external {
            shop.root.join("external.json")
        } else {
            shop.repo.join("docs/arch-map.json")
        };
        let mut doc: Value = serde_json::from_str(&shop.read("docs/arch-map.json")).unwrap();
        if !external {
            doc["repo"] = json!(shop.root.join("a previous clone"));
        }
        fs::write(&map, doc.to_string()).unwrap();
        let args = [
            "--repo",
            shop.repo.to_str().unwrap(),
            "--map",
            map.to_str().unwrap(),
        ];
        shop.done(&[&args[..], LIMIT, &["--report"]].concat());
        shop.git(&["add", "-A"]);
        shop.git(&["commit", "-qm", "guard"]);
        let event = |hook: &str, input: Value| {
            let mut child = shop
                .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
                .args(args)
                .arg(hook)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            child
                .stdin
                .take()
                .unwrap()
                .write_all(input.to_string().as_bytes())
                .unwrap();
            child.wait_with_output().unwrap()
        };
        assert_eq!(
            event(
                "guard",
                json!({"hook_event_name":"PreToolUse","cwd":shop.repo,
            "tool_name":"Edit","tool_input":{"file_path":shop.repo.join("fee.py")}})
            )
            .status
            .code(),
            Some(2)
        );
        let report = || {
            shop.done(&[&args[..], &["report", "--no-open", "--json"]].concat())["report"].take()
        };
        assert_eq!(report()["blocked"]["count"], 1);
        shop.done(&[&args[..], &["blocked", "--allow", "fee.py"]].concat());
        assert_eq!(report()["widenedCount"], 1);
        let from_project = shop.done(&[
            "--map",
            map.to_str().unwrap(),
            "report",
            "--no-open",
            "--json",
        ]);
        assert_eq!(from_project["report"]["widenedCount"], 1);
        shop.set("login.py", "out of bounds\n");
        assert_eq!(report()["scope"]["state"], "out");
        let stop = event("finish", json!({"cwd":shop.repo, "hook_event_name":"Stop"}));
        let said = String::from_utf8_lossy(&stop.stdout);
        assert!(
            said.contains("login.py") && said.contains("Explicitly allowed files: 1"),
            "{stop:?}"
        );
    }
}

#[test]
fn a_package_cannot_put_audit_files_in_the_parent_checkout() {
    let shop = package();
    let state = shop.repo.parent().unwrap().join("local audit");
    let out = shop
        .env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .env("ARCHMAP_ACTIVITY_ROOT", &state)
        .args(LIMIT)
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    assert!(!state.exists());
    assert!(!shop.repo.join(".claude").exists());
}

#[test]
fn a_map_with_a_code_root_reports_guard_activity_on_a_clean_tree() {
    let shop = Shop::new();
    let mut doc: Value = serde_json::from_str(&shop.read("docs/arch-map.json")).unwrap();
    doc["root"] = "src".into();
    shop.set("docs/arch-map.json", &doc.to_string());
    shop.set("src/pay.py", &shop.read("pay.py"));
    shop.set("src/login.py", &shop.read("login.py"));
    shop.set("src/fee.py", "def fee():\n    return pay()\n");
    shop.git(&["add", "-A"]);
    shop.done(LIMIT);
    shop.git(&["add", "-A"]);
    shop.git(&["commit", "-qm", "scoped"]);
    assert!(!shop.edits("src/fee.py"));
    let report = || shop.done(&["report", "--json", "--no-open"])["report"].take();
    assert_eq!(report()["blocked"]["connected"][0]["file"], "fee.py");
    shop.done(&["blocked", "--allow", "src/fee.py"]);
    let approved = report();
    assert_eq!(approved["widened"][0]["file"], "fee.py");
    assert_eq!(approved["count"], 0);
    assert!(approved["blocked"].is_null());
}

#[test]
fn large_stop_state_is_read_back_and_corruption_does_not_relaunch_tests() {
    let shop = Shop::new();
    shop.done(
        &[
            LIMIT,
            &["--report", "--test", "git --version >> marker.txt"],
        ]
        .concat(),
    );
    shop.set("pay.py", "changed\n");
    assert!(shop.stop().is_some());
    let first = shop.read("marker.txt");
    let file = shop.blocked_log().with_file_name("finish-state.json");
    let mut bytes = fs::read(&file).unwrap();
    bytes.resize(4 * 1024 * 1024 + 1, b' ');
    fs::write(&file, bytes).unwrap();
    // First acknowledge the test's own output, once, without another test.
    let _ = shop.stop();
    assert_eq!(shop.stop(), None);
    assert_eq!(shop.read("marker.txt"), first);
    fs::write(&file, b"{\"PRIVATE-TEXT\":").unwrap();
    let message = shop.stop().unwrap();
    assert!(message.contains("finish-state.json") && !message.contains("PRIVATE-TEXT"));
    assert_eq!(shop.read("marker.txt"), first);
}
