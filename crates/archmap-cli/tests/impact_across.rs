use archmap_infra::repo_group::{
    links::{End, Link},
    system::{compose, Part},
};
use serde_json::json;
use std::{fs, path::Path, process::Command};

fn repo(dir: &Path, map: serde_json::Value) {
    fs::create_dir_all(dir.join("docs")).unwrap();
    fs::write(dir.join("docs/arch-map.json"), map.to_string()).unwrap();
}

/// A change to the service's refund endpoint reaches the web page that calls it, and what follows it there; a step
/// with no connection reaches no other repository, even though it ends the service's main path.
#[test]
fn impact_follows_the_connections_between_a_groups_repositories() {
    let tmp = tempfile::tempdir().unwrap();
    let root = dunce::canonicalize(tmp.path()).unwrap();
    let service_map = json!({"schema": 2, "project": "service", "root": ".", "stages": [
        {"id": "A", "name": "退款", "main": true, "nodes": [
            {"id": "A1", "title": "退款接口", "what": "收退款请求", "code": ["api.py"]},
            {"id": "A2", "title": "记账", "what": "记一笔", "code": ["ledger.py"]},
        ]}], "modules": [], "history": []});
    let web_map = json!({"schema": 2, "project": "web", "root": ".", "stages": [
        {"id": "B", "name": "页面", "main": true, "nodes": [
            {"id": "B1", "title": "退款页", "what": "发起退款", "code": ["page.ts"]},
            {"id": "B2", "title": "结果页", "what": "显示结果", "code": ["done.ts"]},
        ]}], "modules": [], "history": []});
    let (service, web, alone) = (root.join("service"), root.join("web"), root.join("alone"));
    repo(&service, service_map.clone());
    repo(&web, web_map.clone());
    repo(&alone, service_map.clone());

    // The group, where its repositories are, and its system map (as the window makes it).
    let settings = root.join("app/workspace.json");
    fs::create_dir_all(settings.parent().unwrap()).unwrap();
    fs::write(
        settings.with_file_name("repo-group.json"),
        json!({"name": "店", "repos": [
            {"name": "service", "short": "SVC", "color": "blue"},
            {"name": "web", "short": "WEB", "color": "green"},
        ]})
        .to_string(),
    )
    .unwrap();
    fs::write(
        settings.with_file_name("repo-group-places.json"),
        json!({"service": service, "web": web}).to_string(),
    )
    .unwrap();
    let end = |repo: &str, file: &str| End {
        repo: repo.into(),
        file: file.into(),
        line: 1,
    };
    let link = Link {
        kind: "网络接口",
        key: "/refunds".into(),
        from: end("service", "api.py"),
        to: end("web", "page.ts"),
        sure: true,
    };
    let parts = [
        Part {
            name: "service",
            short: "SVC",
            map: &service_map,
        },
        Part {
            name: "web",
            short: "WEB",
            map: &web_map,
        },
    ];
    let (system, lost) = compose("店", &parts, &[link]);
    assert_eq!(lost, 0);
    fs::create_dir_all(settings.with_file_name("system-map")).unwrap();
    fs::write(
        settings.with_file_name("system-map").join("arch-map.json"),
        system.to_string(),
    )
    .unwrap();

    let impact = |dir: &Path, id: &str| -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_coevon"))
            .env("ARCHMAP_DESKTOP_STATE", &settings)
            .env("ARCHMAP_ACTIVITY_ROOT", root.join("activity"))
            .arg("--map")
            .arg(dir)
            .arg("impact")
            .arg(id)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    let refund = impact(&service, "A1");
    assert!(refund.contains("A2 记账"), "{refund}");
    assert!(refund.contains("别的仓库里还会影响到 2 处"), "{refund}");
    assert!(refund.contains("WEB-B1 退款页（仓库 web）"), "{refund}");
    assert!(refund.contains("WEB-B2 结果页（仓库 web）"), "{refund}");
    let ledger = impact(&service, "A2");
    assert!(ledger.contains("没有连到别的仓库"), "{ledger}");
    // A repository outside the group hears nothing about other repositories.
    assert!(!impact(&alone, "A1").contains("别的仓库"));
    // Test a stamped map as written by the current desktop, including a
    // same-sized change that leaves repository names and prefixes intact.
    use archmap_infra::repo_group::{
        file::{group_files, Group, Places},
        system,
    };
    let (group_file, places_file) = group_files(&settings);
    let group = Group::read(&group_file).unwrap();
    let places = Places::read(&places_file).unwrap();
    let inputs = system::sources(&group, &places, &settings);
    let mut stamped = system.clone();
    stamped["group_revision"] = json!(system::current_revision(&inputs).unwrap());
    let output = settings.with_file_name("system-map").join("arch-map.json");
    fs::write(&output, stamped.to_string()).unwrap();
    assert!(impact(&service, "A1").contains("WEB-B1"));
    // A separate map in the same checkout can have unrelated steps with
    // the same IDs. It must not inherit the default map's cross-repo links.
    let alternate = service.join("docs/alternate.json");
    let mut alt = service_map.clone();
    alt["stages"][0]["nodes"][0]["title"] = json!("仓储操作");
    fs::write(&alternate, alt.to_string()).unwrap();
    let independent = impact(&alternate, "A1");
    assert!(
        !independent.contains("WEB-B1") && independent.contains("当前地图"),
        "{independent}"
    );
    // Only the endpoint code changes. A same-length edit and deletion
    // invalidate the connection even though neither map was edited.
    let route = service.join("api.py");
    let code = "@app.get(\"/refunds\")\ndef refund():\n    return {}\n";
    fs::write(&route, code).unwrap();
    let mut proof = system::Evidence::default();
    for part in &inputs {
        proof.scan(part).unwrap();
    }
    stamped["connection_sources"] = json!(&proof);
    fs::write(&output, stamped.to_string()).unwrap();
    assert!(impact(&service, "A1").contains("WEB-B1"));
    fs::write(&route, code.replace("/refunds", "/payment")).unwrap();
    let stale = impact(&service, "A1");
    assert!(
        stale.contains("重新生成系统图") && !stale.contains("WEB-B1"),
        "{stale}"
    );
    fs::remove_file(&route).unwrap();
    assert!(!impact(&service, "A1").contains("WEB-B1"));
    fs::write(&route, code).unwrap();
    assert!(impact(&service, "A1").contains("WEB-B1"));
    let extra = web.join("other.js");
    fs::write(&extra, "print('/refunds');").unwrap();
    assert!(impact(&service, "A1").contains("WEB-B1"));
    fs::write(&extra, "fetch('/refunds');").unwrap();
    assert!(impact(&service, "A1").contains("重新生成系统图"));
    fs::remove_file(extra).unwrap();
    assert!(impact(&service, "A1").contains("WEB-B1"));
    let changed = web.join("docs/arch-map.json");
    let original = fs::read_to_string(&changed).unwrap();
    fs::write(&changed, original.replace("退款页", "收款页")).unwrap();
    let stale = impact(&service, "A1");
    assert!(
        !stale.contains("WEB-B1") && stale.contains("重新生成系统图"),
        "{stale}"
    );
    fs::write(changed, original).unwrap();
    fs::write(&output, system.to_string()).unwrap();
    // A module reaches the interface through a local use. A different
    // module with the same ID on the consumer side must stay separate.
    let mut provider = service_map.clone();
    provider["modules"] = json!([{"id":"refunds","name":"provider"}]);
    provider["stages"][0]["nodes"][0]["modules"] = json!(["refunds:读"]);
    let mut consumer = web_map.clone();
    consumer["modules"] =
        json!([{"id":"refunds","name":"unrelated"},{"id":"queue","name":"notifications"}]);
    consumer["stages"][0]["nodes"][0]["modules"] = json!(["queue:写"]);
    consumer["stages"].as_array_mut().unwrap().push(
        json!({"id":"C","name":"notifications","nodes":[
            {"id":"C1","title":"通知","modules":["queue:读"]},
        ]}),
    );
    consumer["stages"]
        .as_array_mut()
        .unwrap()
        .push(json!({"id":"D","name":"independent","nodes":[
            {"id":"D1","title":"独立","modules":["refunds:读"]}
        ]}));
    repo(&service, provider.clone());
    repo(&web, consumer.clone());
    let parts = [
        Part {
            name: "service",
            short: "SVC",
            map: &provider,
        },
        Part {
            name: "web",
            short: "WEB",
            map: &consumer,
        },
    ];
    let (mut connected, _) = compose(
        "店",
        &parts,
        &[Link {
            kind: "网络接口",
            key: "/refunds".into(),
            from: end("service", "api.py"),
            to: end("web", "page.ts"),
            sure: true,
        }],
    );
    connected["group_revision"] = json!(system::current_revision(&inputs).unwrap());
    fs::write(&output, connected.to_string()).unwrap();
    let result = impact(&service, "refunds");
    assert!(
        result.contains("A1 退款接口") && result.contains("WEB-B1") && result.contains("WEB-C1"),
        "{result}"
    );
    assert!(!result.contains("WEB-D1"), "{result}");
    assert!(impact(&service, "A1").contains("WEB-C1"));
    assert!(!impact(&service, "A2").contains("WEB-B1"));

    repo(&service, service_map);
    repo(&web, web_map);
    fs::write(&output, system.to_string()).unwrap();
    // Reuse the old prefix for a different member. A stale link must not
    // attribute the former web page to the replacement repository.
    let file = settings.with_file_name("repo-group.json");
    fs::write(
        &file,
        fs::read_to_string(&file).unwrap().replace("web", "new-ui"),
    )
    .unwrap();
    let stale = impact(&service, "A1");
    assert!(
        !stale.contains("WEB-B1") && stale.contains("系统图"),
        "{stale}"
    );
}
