//! Refusals and decisions persisted by different versions of the installed hooks.
use super::approval_shop;
use serde_json::{json, Value};
use std::fs;

#[test]
fn a_refused_path_cannot_add_lines_to_the_report_or_reorder_the_summary() {
    let shop = approval_shop();
    let file = "requested\nEXTRA-LINE\u{2028}text\u{202e}.py";
    let result = shop.asks("Edit", json!({"file_path":file}));
    assert_eq!(result.status.code(), Some(2));
    let data = shop.done(&["report", "--json", "--no-open"]);
    let report = &data["report"];
    assert_eq!(report["blocked"]["other"][0]["file"], file);
    let brief = report["brief"].as_str().unwrap();
    assert!(brief.contains("requested EXTRA-LINE text .py"), "{brief}");
    assert!(!brief.contains(['\u{2028}', '\u{202e}']));
}

#[test]
fn an_explicit_reset_retires_even_non_text_logs_but_only_after_path_checks() {
    let shop = approval_shop();
    let log = shop.blocked_log();
    let journal = log.with_file_name("widened.jsonl");
    let index = log.with_file_name("widened.index");
    let chosen = log.with_file_name("selection.json");
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py"]);
    for path in [&log, &journal, &index] {
        fs::write(path, b"\0\xff").unwrap();
    }
    assert!(shop.done(&["blocked"])["auditWarning"].is_string());
    let before = fs::read(&chosen).unwrap();
    let alias = shop.root.join("other-file");
    fs::hard_link(&index, &alias).unwrap();
    assert!(!shop.coevon(super::LIMIT).status.success());
    assert_eq!(fs::read(&chosen).unwrap(), before);
    for path in [&log, &journal, &index, &alias] {
        assert_eq!(fs::read(path).unwrap(), b"\0\xff");
    }
    fs::remove_file(alias).unwrap();
    shop.done(super::LIMIT);
    assert!(!log.exists() && !journal.exists() && !index.exists());
    let clean = shop.done(&["blocked"]);
    assert!(clean["auditWarning"].is_null());
    assert_eq!(clean["widenedCount"], 0);
    assert!(!shop.edits("fee.py"));
}

#[test]
fn valid_selection_formatting_and_omitted_defaults_do_not_block_the_reviewed_action() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let path = shop.blocked_log().with_file_name("selection.json");
    let mut saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let offered = shop.done(&["blocked"]);
    let id = offered["blocked"]["connected"][0]["expected"]
        .as_str()
        .unwrap();
    saved.as_object_mut().unwrap().remove("commits");
    fs::write(&path, format!("{saved:#}\r\n")).unwrap();
    let granted = shop.done(&["blocked", "--allow=fee.py", &format!("--expected={id}")]);
    assert_eq!(granted["widenedCount"], 1);
    assert!(shop.edits("fee.py"));
}

#[test]
fn old_patch_move_headers_are_not_edit_evidence_even_when_requesting_only_the_source() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let mut from: Value = serde_json::from_slice(&fs::read(&log).unwrap()).unwrap();
    from["tool"] = json!("apply_patch");
    let mut to = from.clone();
    to["file"] = json!("elsewhere.py");
    to["op"] = json!("move");
    to["rule"] = json!("only-edit");
    fs::write(&log, format!("{from}\n{to}\n")).unwrap();
    let found = shop.done(&["blocked"]);
    let row = &found["blocked"]["connected"][0];
    assert_eq!(row["ops"], json!(["move"]));
    assert_eq!(row["canAllow"], false);
    assert!(!shop.coevon(&["blocked", "--allow=fee.py"]).status.success());
    // A second move with a previously allowed source left only its target.
    let mut second_target = to.clone();
    second_target["file"] = json!("moved-pay.py");
    fs::write(&log, format!("{from}\n{to}\n{second_target}\n")).unwrap();
    assert!(!shop.coevon(&["blocked", "--allow=fee.py"]).status.success());
    shop.done(&["blocked", "--clear"]);
    // The real update in a current mixed patch still qualifies regardless
    // of its position in the patch.
    let mixed = "*** Begin Patch\n*** Update File: fee.py\n@@\n-a\n+b\n*** Update File: login.py\n*** Move to: elsewhere.py\n@@\n-a\n+b\n*** End Patch";
    assert_eq!(
        shop.asks("apply_patch", json!({"command":mixed}))
            .status
            .code(),
        Some(2)
    );
    let granted = shop.done(&["blocked", "--allow=fee.py"]);
    assert_eq!(granted["widened"][0]["attempts"], 1);
    assert_eq!(granted["blocked"]["count"], 2);
}

#[test]
fn impossible_but_parseable_refusals_are_never_evidence_or_displayed_as_real_edits() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    let log = shop.blocked_log();
    let original = fs::read_to_string(&log).unwrap();
    for (key, value) in [
        ("event", json!("PRIVATE\ninvalid")),
        ("at", json!(i64::MAX)),
        ("tool", json!("PRIVATE-tool")),
        ("file", json!(" ")),
        ("rule", json!("only-edit")),
    ] {
        let mut bad: Value = serde_json::from_str(&original).unwrap();
        bad[key] = value;
        fs::write(&log, format!("{original}{bad}\n")).unwrap();
        let result = shop.done(&["blocked"]);
        assert_eq!(result["blockedUnreadable"], true, "{key}");
        assert_eq!(result["blocked"]["count"], 1);
        assert_eq!(result["blocked"]["connected"][0]["canAllow"], false);
        assert!(!result.to_string().contains("PRIVATE"));
        assert!(!shop.coevon(&["blocked", "--allow=fee.py"]).status.success());
    }
}

#[test]
fn an_unbound_legacy_journal_still_has_to_match_the_receipt_schema() {
    let shop = approval_shop();
    assert!(!shop.edits("fee.py"));
    shop.done(&["blocked", "--allow=fee.py", "--reason", "original"]);
    let path = shop.blocked_log().with_file_name("selection.json");
    let mut selection: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    selection["setup"]
        .as_object_mut()
        .unwrap()
        .retain(|k, _| !k.starts_with('/'));
    fs::write(&path, selection.to_string()).unwrap();
    fs::remove_file(path.with_file_name("widened.index")).unwrap();
    let journal = path.with_file_name("widened.jsonl");
    let original = fs::read_to_string(&journal).unwrap();
    for (key, value) in [
        ("attempts", json!(0)),
        ("event", json!("PRIVATE\ninvalid")),
        ("actor", json!("PRIVATE\ninvalid")),
        ("reason", json!("PRIVATE\ninvalid")),
        ("at", json!(-1)),
        ("tools", json!([])),
    ] {
        let mut bad: Value = serde_json::from_str(&original).unwrap();
        bad[key] = value;
        fs::write(&journal, format!("{bad}\n")).unwrap();
        let result = shop.done(&["blocked"]);
        assert_eq!(result["auditIncomplete"], true, "{key}");
        assert_eq!(result["widenedCount"], 0);
        assert!(!result.to_string().contains("PRIVATE"));
    }
    fs::write(journal, original).unwrap();
    assert_eq!(shop.done(&["blocked"])["widened"][0]["legacy"], true);
}
