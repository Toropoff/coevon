//! Interactions between concurrent edits, the review a person saw, and the saved receipts.
use super::{approval_shop, Shop, LIMIT};
use serde_json::{json, Value};
use std::fs;

#[cfg(windows)]
fn hold_for_reading(path: &std::path::Path) -> fs::File {
    use std::os::windows::fs::OpenOptionsExt;
    // FILE_SHARE_READ | FILE_SHARE_WRITE: allow validation but delay replacement.
    fs::OpenOptions::new()
        .read(true)
        .share_mode(3)
        .open(path)
        .unwrap()
}

#[cfg(windows)]
fn approving(shop: &Shop) -> std::process::Child {
    use std::process::{Command, Stdio};
    shop.env(&mut Command::new(env!("CARGO_BIN_EXE_coevon")))
        .args(["blocked", "--allow=fee.py", &offer(shop)])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
}

#[cfg(windows)]
fn wait_for_journal(child: &mut std::process::Child, journal: &std::path::Path) {
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while !journal.exists()
        && child.try_wait().unwrap().is_none()
        && std::time::Instant::now() < until
    {
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    assert!(journal.exists(), "journal was not prepared");
}

#[cfg(windows)]
#[test]
fn a_busy_refusal_journal_cannot_publish_a_replacement_selection() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let path = shop.blocked_log();
    let selection = path.with_file_name("selection.json");
    let original = fs::read(&selection).unwrap();
    let modified = fs::metadata(&selection).unwrap().modified().unwrap();
    let log = fs::read(&path).unwrap();
    let guard = hold_for_reading(&path);
    let args = [
        "init",
        "--agents",
        "--client",
        "claude,codex",
        "--allow",
        "stage:B",
    ];
    let result = shop.coevon(&args);
    drop(guard);
    assert!(!result.status.success());
    assert_eq!(fs::read(&selection).unwrap(), original);
    assert_eq!(
        fs::metadata(&selection).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(fs::read(&path).unwrap(), log);
    assert!(shop.edits("pay.py"));
    assert!(!shop.edits("login.py"));
    shop.done(&args);
    assert!(shop.edits("login.py"));
    assert!(shop.done(&["blocked"])["blocked"].is_null());
}

#[cfg(windows)]
#[test]
fn a_busy_index_never_exposes_the_uncommitted_reason_as_legacy() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let index = shop.blocked_log().with_file_name("widened.index");
    let journal = index.with_file_name("widened.jsonl");
    fs::write(&index, "[]").unwrap();
    let guard = hold_for_reading(&index);
    let mut child = approving(&shop);
    let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut exposed = false;
    while child.try_wait().unwrap().is_none() && std::time::Instant::now() < until {
        exposed |= journal.exists();
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    drop(guard);
    let out = child.wait_with_output().unwrap();
    assert!(
        !out.status.success() && !exposed && !journal.exists(),
        "{out:?}"
    );
    assert!(!shop.edits("fee.py"));
}

#[cfg(windows)]
#[test]
fn a_failed_journal_rollback_keeps_its_index_until_a_fresh_grant() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let selection = log.with_file_name("selection.json");
    let journal = log.with_file_name("widened.jsonl");
    let index = log.with_file_name("widened.index");
    let before = fs::read(&selection).unwrap();
    let guard = hold_for_reading(&selection);
    let mut child = approving(&shop);
    wait_for_journal(&mut child, &journal);
    let busy = hold_for_reading(&journal);
    let out = child.wait_with_output().unwrap();
    drop((busy, guard));
    assert!(!out.status.success());
    assert_eq!(fs::read(&selection).unwrap(), before);
    let abandoned = fs::read_to_string(&journal).unwrap();
    let receipt = archmap_infra::evidence::digest(abandoned.trim_end().as_bytes());
    let saved: Vec<String> = serde_json::from_slice(&fs::read(&index).unwrap()).unwrap();
    assert_eq!(saved, [receipt]);
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 0);
    let current = shop.done(&["blocked", "--allow=fee.py", "--reason", "confirmed"]);
    assert_eq!(current["widenedCount"], 1);
    assert_eq!(current["widened"][0]["reason"], "confirmed");
    assert_eq!(fs::read_to_string(journal).unwrap().lines().count(), 1);
}

#[cfg(windows)]
#[test]
fn a_delayed_permission_write_rechecks_the_file_and_both_audit_files() {
    for which in ["fee.py", "widened.jsonl", "widened.index"] {
        let shop = approval_shop();
        assert!(!shop.edits("fee.py"));
        let log = shop.blocked_log();
        let selection = log.with_file_name("selection.json");
        let before = fs::read(&selection).unwrap();
        let guard = hold_for_reading(&selection);
        let mut child = approving(&shop);
        let journal = log.with_file_name("widened.jsonl");
        wait_for_journal(&mut child, &journal);
        let target = if which == "fee.py" {
            shop.repo.join(which)
        } else {
            log.with_file_name(which)
        };
        fs::write(&target, "later user edit").unwrap();
        drop(guard);
        let out = child.wait_with_output().unwrap();
        assert!(!out.status.success(), "{which}: {out:?}");
        assert_eq!(fs::read(&selection).unwrap(), before);
        assert_eq!(fs::read_to_string(target).unwrap(), "later user edit");
        if which == "fee.py" {
            assert!(!journal.exists());
            assert!(!log.with_file_name("widened.index").exists());
        }
        assert!(!shop.edits("fee.py"));
    }
}

fn offer(shop: &Shop) -> String {
    let response = shop.done(&["blocked"]);
    let row = &response["blocked"]["connected"][0];
    assert_eq!(row["file"], "fee.py");
    format!("--expected={}", row["expected"].as_str().unwrap())
}

#[test]
fn losing_selection_metadata_cannot_hide_an_approval_on_a_clean_checkout() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py", "--reason", "real reason"]);
    let path = shop.blocked_log().with_file_name("selection.json");
    let saved = fs::read(&path).unwrap();
    fs::write(&path, r#"{"files":["PRIVATE-CONTENTS"]}"#).unwrap();
    let out = shop.coevon(&["report", "--json", "--no-open", "--strict"]);
    assert!(!out.status.success());
    let data: Value = serde_json::from_slice(&out.stdout).unwrap();
    let report = &data["report"];
    assert_eq!(report["count"], 0);
    assert_eq!(report["scope"]["state"], "stale");
    assert_eq!(report["verdict"], "stop");
    assert!(report["auditWarning"].is_string());
    assert!(!report.to_string().contains("PRIVATE-CONTENTS"));
    let message = shop.stop().unwrap();
    assert!(!message.contains("PRIVATE-CONTENTS") && !message.contains("real reason"));
    assert_eq!(shop.stop(), None);
    fs::write(path, saved).unwrap();
    assert!(shop.stop().unwrap().contains("Explicitly allowed files: 1"));
    assert_eq!(shop.stop(), None);
    assert_eq!(
        shop.done(&["blocked"])["widened"][0]["reason"],
        "real reason"
    );
}

#[test]
fn a_bad_stop_configuration_reports_without_running_or_acknowledging_pending_work() {
    let shop = Shop::new();
    shop.done(&[LIMIT, &["--report", "--test", "git --version >> ran.txt"]].concat());
    let watch = shop.blocked_log().with_file_name("finish.json");
    let saved = fs::read(&watch).unwrap();
    let mut corrupt: Value = serde_json::from_slice(&saved).unwrap();
    corrupt["PRIVATE-UNKNOWN"] = json!(true);
    let state = watch.with_file_name("finish-state.json");
    let before = fs::read(&state).unwrap();
    shop.set("login.py", "new work\n");
    for input in [corrupt.to_string().into_bytes(), vec![0xff]] {
        fs::write(&watch, &input).unwrap();
        let message = shop.stop().unwrap();
        assert!(message.contains("finish.json") && !message.contains("PRIVATE"));
        assert!(!shop.repo.join("ran.txt").exists());
        assert_eq!(fs::read(&state).unwrap(), before);
        assert_eq!(fs::read(&watch).unwrap(), input);
    }
    fs::write(&watch, saved).unwrap();
    assert!(shop.stop().unwrap().contains("login.py"));
    assert_eq!(shop.read("ran.txt").lines().count(), 1);
    fs::remove_file(watch).unwrap();
    assert_eq!(shop.stop(), None);
}

#[test]
fn a_large_mapped_file_must_still_match_the_bytes_reviewed() {
    let shop = Shop::new();
    let map = "docs/arch-map.json";
    let mut doc: Value = serde_json::from_str(&shop.read(map)).unwrap();
    doc["stages"][1]["nodes"][0]["code"] = json!(["fee.py"]);
    doc["links"] = json!([{"from":"A1","to":"B1","label":"fee"}]);
    shop.set(map, &doc.to_string());
    let path = shop.repo.join("fee.py");
    let mut content = vec![b'a'; 2 * 1024 * 1024 + 1];
    fs::write(&path, &content).unwrap();
    let modified = fs::metadata(&path).unwrap().modified().unwrap();
    shop.done(LIMIT);
    assert!(!shop.edits("fee.py"));
    let stale = offer(&shop);
    content[1024 * 1024] = b'b';
    fs::write(&path, &content).unwrap();
    fs::File::options()
        .write(true)
        .open(&path)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(modified, fs::metadata(path).unwrap().modified().unwrap());
    let result = shop.coevon(&["blocked", "--allow=fee.py", &stale]);
    assert!(!result.status.success());
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 0);
    let current = offer(&shop);
    assert_ne!(stale, current);
    shop.done(&["blocked", "--allow=fee.py", &current]);
    assert!(shop.edits("fee.py"));
}

#[test]
fn an_alias_that_the_guard_rejects_cannot_supply_a_file_offer() {
    let shop = Shop::new();
    shop.set("sub/fee.py", "def fee():\n    return pay()\n");
    shop.git(&["add", "-A"]);
    shop.done(LIMIT);
    for alias in ["sub//fee.py", "sub/./fee.py", "sub/fee.py/", "sub/fee.py/."] {
        let out = shop.asks("Edit", json!({"file_path":alias}));
        assert_eq!(out.status.code(), Some(2), "{alias}");
        let review = shop.done(&["blocked"]);
        let row = &review["blocked"]["connected"][0];
        assert_eq!(row["file"], "sub/fee.py");
        assert_eq!(row["rule"], "unavailable", "{alias}");
        assert_eq!(row["canAllow"], false);
        assert!(!shop
            .coevon(&["blocked", "--allow", "sub/fee.py"])
            .status
            .success());
        shop.done(&["blocked", "--clear"]);
    }
    assert!(!shop.edits("sub/fee.py"));
    shop.done(&["blocked", "--allow", "sub/fee.py"]);
    assert!(shop.edits("sub/fee.py"));
    assert!(!shop.edits("sub//fee.py"));
    assert_eq!(shop.done(&["blocked"])["blocked"]["count"], 1);
}

#[test]
fn a_single_file_review_is_independent_of_other_refusals_but_clear_is_not() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let initial = shop.done(&["blocked"]);
    let clear = format!(
        "--expected={}",
        initial["blocked"]["expected"].as_str().unwrap()
    );
    let reviewed = offer(&shop);
    assert!(!shop.edits("login.py"));
    assert_eq!(reviewed, offer(&shop));
    assert!(!shop
        .coevon(&["blocked", "--clear", &clear])
        .status
        .success());
    let changed = shop.done(&["blocked", "--allow=fee.py", &reviewed]);
    assert_eq!(changed["blocked"]["other"][0]["file"], "login.py");
    assert_eq!(changed["widened"][0]["attempts"], 1);
}

#[test]
fn an_unsent_reason_survives_an_unrelated_grant_but_the_old_button_does_not() {
    let shop = Shop::new();
    for filename in ["fee", "tax"] {
        shop.set(
            &format!("{filename}.py"),
            &format!("def {filename}():\n    return pay()\n"),
        );
    }
    shop.git(&["add", "-A"]);
    shop.done(LIMIT);
    assert!(!shop.edits("fee.py") && !shop.edits("tax.py"));
    let fee = || {
        shop.done(&["blocked"])["blocked"]["connected"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["file"] == "fee.py")
            .unwrap()
            .clone()
    };
    let before = fee();
    assert!(before["draftKey"].is_string());
    shop.done(&["blocked", "--allow=tax.py"]);
    let after = fee();
    assert_eq!(before["draftKey"], after["draftKey"]);
    assert_ne!(before["expected"], after["expected"]);
    for key in [&before["expected"], &after["draftKey"]] {
        let arg = format!("--expected={}", key.as_str().unwrap());
        assert!(!shop
            .coevon(&["blocked", "--allow=fee.py", &arg])
            .status
            .success());
    }
    assert!(!shop.edits("fee.py"));
    assert_ne!(fee()["draftKey"], after["draftKey"]);
}

#[test]
fn mixed_operations_describe_the_edit_that_can_actually_be_approved() {
    let shop = approval_shop();
    let alias = || {
        assert_eq!(
            shop.asks("Edit", json!({"file_path":"fee.py/"}))
                .status
                .code(),
            Some(2)
        )
    };
    assert!(!shop.edits("fee.py"));
    alias();
    let review = shop.done(&["blocked"]);
    let row = &review["blocked"]["connected"][0];
    assert_eq!(row["count"], 2);
    assert_eq!(row["rule"], "locked");
    assert_eq!(row["canAllow"], true);
    let approved = shop.done(&["blocked", "--allow=fee.py"]);
    assert_eq!(approved["widened"][0]["attempts"], 1);
    assert_eq!(approved["blocked"]["connected"][0]["rule"], "unavailable");
    let deletion = "*** Begin Patch\n*** Delete File: fee.py\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":deletion}))
            .status
            .code(),
        Some(2)
    );
    let remaining = shop.done(&["blocked"]);
    let row = &remaining["blocked"]["connected"][0];
    assert_eq!(row["ops"], json!(["edit", "delete"]));
    assert_eq!(row["rule"], "unavailable");
    assert_eq!(row["canAllow"], false);
}

#[test]
fn the_same_file_must_be_reviewed_again_after_a_different_operation() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let stale = offer(&shop);
    let deletion = "*** Begin Patch\n*** Delete File: fee.py\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":deletion}))
            .status
            .code(),
        Some(2)
    );
    assert!(!shop
        .coevon(&["blocked", "--allow=fee.py", &stale])
        .status
        .success());
    let current = offer(&shop);
    let result = shop.done(&["blocked", "--allow=fee.py", &current]);
    assert_eq!(result["widened"][0]["attempts"], 1);
    assert_eq!(result["widened"][0]["tools"], json!(["Edit"]));
    assert_eq!(result["blocked"]["connected"][0]["ops"], json!(["delete"]));
}

#[test]
fn duplicate_event_rows_count_once_and_unidentified_legacy_calls_stay_distinct() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let original = fs::read_to_string(&log).unwrap();
    let mut old: Value = serde_json::from_str(&original).unwrap();
    old.as_object_mut().unwrap().remove("event");
    fs::write(&log, format!("{old}\n{old}\n{}", original.repeat(3))).unwrap();
    let row = &shop.done(&["blocked"])["blocked"]["connected"][0];
    assert_eq!(row["count"], 3);
    let result = shop.done(&["blocked", "--allow=fee.py"]);
    assert_eq!(result["widened"][0]["attempts"], 3);
}

#[test]
fn contradictory_permission_fields_cannot_silently_lose_a_bound_receipt() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py", "--reason", "previous decision"]);
    assert!(!shop.edits("tax.py"));
    let path = shop.blocked_log().with_file_name("selection.json");
    let original = fs::read(&path).unwrap();
    let mut saved: Value = serde_json::from_slice(&original).unwrap();
    saved.as_object_mut().unwrap().remove("added");
    fs::write(&path, saved.to_string()).unwrap();
    assert!(shop.edits("fee.py"));
    let review = shop.done(&["blocked"]);
    assert_eq!(review["auditIncomplete"], true);
    assert_eq!(review["unrecorded"], json!(["fee.py"]));
    assert_eq!(review["widenedCount"], 0);
    assert!(!shop.coevon(&["blocked", "--allow=tax.py"]).status.success());
    assert!(!shop
        .coevon(&["report", "--strict", "--no-open"])
        .status
        .success());
    let mut revoked: Value = serde_json::from_slice(&original).unwrap();
    revoked["files"]
        .as_array_mut()
        .unwrap()
        .retain(|f| f != "fee.py");
    fs::write(&path, revoked.to_string()).unwrap();
    assert!(!shop.edits("fee.py"));
    let review = shop.done(&["blocked"]);
    assert_eq!(review["auditIncomplete"], true);
    assert!(review["unrecorded"].is_null());
    assert_eq!(review["widenedCount"], 0);
    fs::write(path, original).unwrap();
    assert_eq!(shop.done(&["blocked"])["widenedCount"], 1);
}

#[test]
fn a_missing_index_entry_keeps_verified_evidence_and_stops_further_approvals() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py", "--reason", "verified"]);
    assert!(!shop.edits("tax.py"));
    let index = shop.blocked_log().with_file_name("widened.index");
    let original = fs::read(&index).unwrap();
    fs::write(&index, "[]").unwrap();
    let result = shop.done(&["blocked"]);
    assert_eq!(result["auditIncomplete"], true);
    assert_eq!(result["widened"][0]["reason"], "verified");
    assert!(!shop.coevon(&["blocked", "--allow=tax.py"]).status.success());
    assert!(!shop.edits("tax.py"));
    fs::write(index, original).unwrap();
    assert_eq!(shop.done(&["blocked", "--allow=tax.py"])["widenedCount"], 2);
}

#[test]
fn recovering_a_torn_append_or_rotating_cannot_silently_repair_a_bad_record() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let valid = fs::read_to_string(&log).unwrap();
    for bytes in [
        format!("{valid}corrupt\n{{\"at\":"),
        format!("{}corrupt\n{valid}", valid.repeat(4000)),
    ] {
        fs::write(&log, bytes).unwrap();
        assert!(!shop.edits("tax.py"));
        let result = shop.done(&["blocked"]);
        assert_eq!(result["blocked"]["count"], 2);
        assert_eq!(result["blocked"]["incomplete"], true);
        assert!(!shop.coevon(&["blocked", "--allow=fee.py"]).status.success());
        let retained = fs::read_to_string(&log).unwrap();
        assert!(retained.len() <= 256 * 1024);
        assert!(retained.lines().any(|s| s == "corrupt"));
        assert!(!retained.contains("{\"at\":\n"));
    }
    shop.done(&["blocked", "--clear"]);
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py"]);
}

#[test]
fn broken_complete_refusals_warn_once_keep_valid_neighbors_and_can_be_cleared() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let mut bytes = fs::read(&log).unwrap();
    bytes.extend_from_slice(b"{\"file\":\"PRIVATE-BAD-LINE\"}\n");
    fs::write(&log, &bytes).unwrap();
    let result = shop.done(&["blocked"]);
    assert_eq!(result["blockedUnreadable"], true);
    assert_eq!(result["blocked"]["count"], 1);
    assert_eq!(result["blocked"]["connected"][0]["canAllow"], false);
    assert!(!result.to_string().contains("PRIVATE-BAD-LINE"));
    assert!(!shop.coevon(&["blocked", "--allow=fee.py"]).status.success());
    assert_eq!(fs::read(&log).unwrap(), bytes);
    let said = shop.stop().unwrap();
    assert!(said.contains("blocked.jsonl") && !said.contains("PRIVATE-BAD-LINE"));
    assert_eq!(shop.stop(), None);
    fs::write(&log, b"corrupt\n").unwrap();
    let strict = shop.coevon(&["report", "--strict", "--no-open", "--json"]);
    assert!(!strict.status.success());
    let report: Value = serde_json::from_slice(&strict.stdout).unwrap();
    assert_eq!(report["report"]["blocked"]["count"], 0);
    assert_eq!(report["report"]["verdict"], "stop");
    let current = shop.done(&["blocked"]);
    let expected = format!(
        "--expected={}",
        current["blocked"]["expected"].as_str().unwrap()
    );
    let cleared = shop.done(&["blocked", "--clear", &expected]);
    assert!(cleared["blocked"].is_null() && cleared["auditWarning"].is_null());
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py"]);
}
