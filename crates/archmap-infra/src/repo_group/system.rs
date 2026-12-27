//! The system map: the maps of a group's repositories as one read-only map, drawn by the window's usual views. Each
//! repository is a system (a group on the map); its stages and steps keep their names, with ids prefixed by the
//! repository's short name. Code locations are left to each repository's own map, where going below a step happens.
//! The connections between repositories become links between the steps that own the files at either end.
use super::{
    file::{map_of, Group, Places},
    links::{self, Link, Name, CONNECTION_RULES, EVENT_RULES, SYNTAX_RULES},
};
use crate::i18n::say;
use crate::map_code::in_repo;
use archmap_core::anchor_text::split_anchor;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

/// A source binding for the local system map. Only its digest, not these
/// checkout paths, is embedded in the resulting map.
#[derive(serde::Serialize)]
pub struct Source {
    pub name: String,
    pub short: String,
    pub repo: PathBuf,
    pub map: PathBuf,
    pub map_only: bool,
}

pub fn sources(group: &Group, places: &Places, settings: &Path) -> Vec<Source> {
    group
        .repos
        .iter()
        .filter_map(|r| {
            let repo = places.0.get(&r.name).filter(|p| p.is_dir())?;
            Some(Source {
                name: r.name.clone(),
                short: r.short.clone(),
                repo: repo.clone(),
                map: map_of(repo, settings)?,
                map_only: r.map_only,
            })
        })
        .collect()
}

/// Hash exactly the bytes used for composition. Re-read one map at a time
/// when verifying publication or a later cross-repository query.
pub fn revision(
    parts: &[Source],
    mut read: impl FnMut(&Source) -> Result<Vec<u8>, String>,
) -> Result<String, String> {
    let mut h = Sha256::new();
    for part in parts {
        serde_json::to_writer(&mut h, part).map_err(|e| e.to_string())?;
        h.update(Sha256::digest(read(part)?));
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn current_revision(parts: &[Source]) -> Result<String, String> {
    revision(parts, |part| {
        std::fs::read(&part.map).map_err(|e| e.to_string())
    })
}

/// Only positive matches include relative paths. For the other files retain a
/// fingerprint of the path and contents so we can skip repeat parsing without
/// publishing their names. Older maps have only the positive matches.
#[derive(Default, serde::Serialize, serde::Deserialize)]
pub struct Evidence(BTreeMap<String, MemberEvidence>);

type FileHashes = BTreeMap<String, String>;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum MemberEvidence {
    Scanned {
        files: FileHashes,
        other: std::collections::BTreeSet<String>,
        #[serde(default)]
        rules: u8,
        // Earlier readers reject higher scan versions, even when the
        // result hasn't changed. Let them use the minimum "rules" instead.
        #[serde(
            default,
            rename = "reader_version",
            alias = "verified_with",
            alias = "checked",
            alias = "scanned_with"
        )]
        verified_with: u8,
    },
    Earlier(FileHashes),
}

fn names_in(file: &Path, bytes: &[u8], prior: Option<u8>) -> Result<(Vec<Name>, u8), String> {
    let text = crate::source_code::normalize_standalone_cr(String::from_utf8_lossy(bytes));
    let (scan, hits) = crate::scanner::Scan::system_file(file, &text)?;
    let name = file.to_string_lossy().replace('\\', "/");
    Ok(links::names_in_file(&scan, &name, &hits, &text, prior))
}

fn fingerprint(file: &Path, bytes: &[u8]) -> String {
    let mut hash = Sha256::new();
    hash.update(file.to_string_lossy().replace('\\', "/"));
    hash.update([0]);
    hash.update(bytes);
    format!("{:x}", hash.finalize())
}

impl Evidence {
    pub fn scan(&mut self, part: &Source) -> Result<Vec<Name>, String> {
        if part.map_only {
            return Ok(Vec::new());
        }
        let mut files = FileHashes::new();
        let mut other = std::collections::BTreeSet::new();
        let mut names = Vec::new();
        // Keep v1 readers usable when they would have produced exactly the
        // same routes, including for files that ended up without a match.
        let mut rules = 1;
        let inputs = crate::scanner::Scan::for_system(&part.repo, |file, bytes| {
            let (found, minimum) = names_in(file, bytes, None)?;
            let hash = if found.is_empty() {
                fingerprint(file, bytes)
            } else {
                format!("sha256:{:x}", Sha256::digest(bytes))
            };
            Ok((found, hash, minimum))
        })?;
        for (found, hash, minimum) in inputs {
            rules = rules.max(minimum);
            if let Some(first) = found.first() {
                files.insert(first.file.clone(), hash);
                names.extend(found);
            } else {
                other.insert(hash);
            }
        }
        self.0.insert(
            part.short.clone(),
            MemberEvidence::Scanned {
                files,
                other,
                rules,
                verified_with: CONNECTION_RULES,
            },
        );
        Ok(names)
    }

    pub fn matches(&self, sources: &[Source]) -> bool {
        let mut scanned = sources.iter().filter(|part| !part.map_only);
        self.0.len() == scanned.clone().count()
            && scanned.all(|part| {
                self.0
                    .get(&part.short)
                    .is_some_and(|member| member.matches(&part.repo))
            })
    }
}

impl MemberEvidence {
    fn files(&self) -> &FileHashes {
        match self {
            Self::Scanned { files, .. } | Self::Earlier(files) => files,
        }
    }

    fn matches(&self, repo: &Path) -> bool {
        // Walk exactly the scanner's inputs, never a path supplied by the
        // system map. A removed or now excluded endpoint must also fail.
        let files = self.files();
        let prior = match self {
            Self::Earlier(_) => 0,
            Self::Scanned {
                rules,
                verified_with,
                ..
            } if *rules <= CONNECTION_RULES && *verified_with <= CONNECTION_RULES => {
                (*rules).max(*verified_with)
            }
            _ => return false,
        };
        let checked = crate::scanner::Scan::for_system(repo, |file, bytes| {
            let name = file.to_string_lossy().replace('\\', "/");
            if let Some(expected) = files.get(&name) {
                if *expected != format!("sha256:{:x}", Sha256::digest(bytes))
                    || (prior < CONNECTION_RULES && names_in(file, bytes, Some(prior))?.1 > prior)
                {
                    return Err("connection source changed".into());
                }
                return Ok(Some(name));
            }
            let unchanged = (prior >= SYNTAX_RULES || !bytes.windows(2).any(|pair| pair == b"*/"))
                && (prior >= EVENT_RULES || !crate::scanner::may_gain_messages(bytes))
                && (prior >= CONNECTION_RULES || !links::may_gain_calls(bytes))
                && (prior >= 1 || !links::may_gain_routes(bytes))
                && matches!(self, Self::Scanned {other,..} if other.contains(&fingerprint(file,bytes)));
            if !unchanged && !names_in(file, bytes, Some(prior))?.0.is_empty() {
                return Err("new connection source".into());
            }
            Ok(None)
        });
        checked.is_ok_and(|names| {
            let mut remaining: HashSet<_> = files.keys().map(String::as_str).collect();
            names
                .into_iter()
                .flatten()
                .all(|name| remaining.remove(name.as_str()))
                && remaining.is_empty()
        })
    }
}

/// One repository's part of the system map.
pub struct Part<'a> {
    pub name: &'a str,
    pub short: &'a str,
    /// Its map, as written.
    pub map: &'a Value,
}

/// The system map, and how many connections could not be put on any step.
pub fn compose(group: &str, parts: &[Part], links: &[Link]) -> (Value, usize) {
    let result = compose_with_counts(group, parts, links);
    (result.map, result.lost)
}

pub struct Composition {
    pub map: Value,
    pub lost: usize,
    /// Only inferred cross-repository links, excluding local branches.
    pub connections: usize,
    /// Uncertain connections among the distinct links actually drawn.
    pub maybe: usize,
}

pub fn compose_with_counts(group: &str, parts: &[Part], links: &[Link]) -> Composition {
    assemble(group, parts, Connections::Declared(links))
}

/// The desktop has the raw endpoints. Resolve ownership before expanding
/// a shared HTTP route or topic across two sets of files.
pub fn compose_scanned(group: &str, parts: &[Part], names: &[(String, Vec<Name>)]) -> Composition {
    assemble(group, parts, Connections::Scanned(names))
}

enum Connections<'a> {
    Declared(&'a [Link]),
    Scanned(&'a [(String, Vec<Name>)]),
}

fn assemble(group: &str, parts: &[Part], connections: Connections<'_>) -> Composition {
    let mut stages = Vec::new();
    let mut systems = Vec::new();
    let mut drawn = Vec::new();
    let mut loops = Vec::new();
    // Index only files used by a connection. The first step naming a file
    // owns it. A lookup must not scan every stage for each link endpoint.
    let mut owners: HashMap<&str, HashMap<&str, Option<String>>> = HashMap::new();
    match &connections {
        Connections::Declared(links) => {
            for end in links.iter().flat_map(|link| [&link.from, &link.to]) {
                owners.entry(&end.repo).or_default().insert(&end.file, None);
            }
        }
        Connections::Scanned(repos) => {
            for (repo, names) in *repos {
                let files = owners.entry(repo).or_default();
                for name in names {
                    files.insert(&name.file, None);
                }
            }
        }
    }
    for part in parts {
        let root = part.map["root"].as_str().unwrap_or(".");
        let mut wanted = owners.get_mut(part.name);
        // Scope declared branches and loops to this member. Never follow
        // an unknown endpoint into another member with a similar prefix.
        let mut local = HashSet::new();
        for stage in part.map["stages"].as_array().into_iter().flatten() {
            local.extend(stage["id"].as_str());
            local.extend(
                stage["nodes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|node| node["id"].as_str()),
            );
        }
        for (key, rows) in [("links", &mut drawn), ("loops", &mut loops)] {
            for link in part.map[key].as_array().into_iter().flatten() {
                let (Some(from), Some(to)) = (link["from"].as_str(), link["to"].as_str()) else {
                    continue;
                };
                if local.contains(from) && local.contains(to) {
                    rows.push(json!({
                        "from": format!("{}-{from}",part.short),
                        "to": format!("{}-{to}",part.short),
                        "label": link["label"].as_str().unwrap_or_default(),
                    }));
                }
            }
        }
        systems.push(json!({"id": part.short, "label": part.name}));
        for stage in part.map["stages"].as_array().into_iter().flatten() {
            let mut stage = stage.clone();
            let sid = format!(
                "{}-{}",
                part.short,
                stage["id"].as_str().unwrap_or_default()
            );
            stage["id"] = sid.into();
            stage["system"] = part.short.into();
            for node in stage["nodes"].as_array_mut().into_iter().flatten() {
                let id = format!("{}-{}", part.short, node["id"].as_str().unwrap_or_default());
                if let Some(files) = wanted.as_deref_mut() {
                    for anchor in node["code"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                    {
                        let file = in_repo(root, split_anchor(anchor).0);
                        if let Some(owner) = files.get_mut(file.as_str()) {
                            owner.get_or_insert_with(|| id.clone());
                        }
                    }
                }
                if let Some(n) = node.as_object_mut() {
                    n.insert("id".into(), id.into());
                    // Code locations, interfaces and states belong to the repository's own map.
                    for key in [
                        "code", "anchors", "modules", "settings", "tests", "criteria",
                    ] {
                        n.remove(key);
                    }
                }
            }
            if let Some(s) = stage.as_object_mut() {
                s.remove("lane");
            }
            stages.push(stage);
        }
    }
    let step_for = |repo: &str, file: &str| owners.get(repo)?.get(file)?.as_deref();
    let mut seen = HashSet::new();
    let expanded;
    let (links, mut lost) = match connections {
        Connections::Declared(links) => (links, 0),
        Connections::Scanned(repos) => {
            let (mapped, missing) = links::links_by_owner(repos, step_for);
            expanded = mapped;
            (expanded.as_slice(), missing)
        }
    };
    let mut maybe = 0;
    for link in links {
        let from = step_for(&link.from.repo, &link.from.file);
        let to = step_for(&link.to.repo, &link.to.file);
        let (Some(from), Some(to)) = (from, to) else {
            lost += 1;
            continue;
        };
        let label = if link.sure {
            format!("{} {}", link.kind, link.key)
        } else {
            say(
                "repo-group-system-maybe",
                &[("kind", &link.kind), ("key", &link.key)],
            )
        };
        if seen.insert((from, to, label.clone())) {
            maybe += usize::from(!link.sure);
            drawn.push(json!({"from": from, "to": to, "label": label}));
        }
    }
    let names: Vec<&str> = parts.iter().map(|p| p.name).collect();
    let map = json!({
        "schema": 2,
        "project": if group.is_empty() { say("repo-group-system-system-map", &[]) } else { group.to_owned() },
        "summary": say("repo-group-system-system-map-links-between", &[("parts_count", &parts.len()), ("join", &names.join(&say("list-sep", &[])))]),
        "version": say("repo-group-system-system-map", &[]),
        "root": ".",
        // Each repository keeps its own main path; only the connections join them.
        "main_per_system": true,
        "systems": systems,
        "stages": stages,
        "modules": [],
        "links": drawn,
        "loops": loops,
        "history": [],
    });
    Composition {
        map,
        lost,
        maybe,
        connections: seen.len(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo_group::links::End;

    #[test]
    fn equivalent_paths_keep_the_first_owner_and_duplicate_links_are_drawn_once() {
        let source = json!({"root":r".\src\","stages":[{"id":"A","nodes":[
            {"id":"A1","title":"first","code":["./api.py:get"]},
            {"id":"A2","title":"later","code":["api.py:put"]}]}]});
        let page = json!({"root":"./web","stages":[{"id":"B","nodes":[{"id":"B1","title":"target","code":["page.ts"]}]}]});
        let parts = [
            Part {
                name: "svc",
                short: "API",
                map: &source,
            },
            Part {
                name: "web",
                short: "WEB",
                map: &page,
            },
        ];
        let end = |repo: &str, file: &str| End {
            repo: repo.into(),
            file: file.into(),
            line: 1,
        };
        let link = Link {
            kind: "api",
            key: "orders".into(),
            from: end("svc", "src/api.py"),
            to: end("web", "web/page.ts"),
            sure: true,
        };
        let (map, lost) = compose("test", &parts, &[link.clone(), link]);
        assert_eq!(lost, 0);
        assert_eq!(
            map["links"],
            json!([{"from":"API-A1","to":"WEB-B1","label":"api orders"}])
        );
    }

    #[test]
    fn collapsing_repeated_endpoints_keeps_the_visible_graph_and_all_counts() {
        use links::Side;
        let provider = json!({"stages":[{"id":"A","nodes":[
            {"id":"A1","code":["z.py","a.py"]},{"id":"A2","code":["c.py"]}
        ]}]});
        let user = json!({"stages":[{"id":"B","nodes":[
            {"id":"B1","code":["one.js","two.js"]},{"id":"B2","code":["three.js"]}
        ]}]});
        let parts = [
            Part {
                name: "one",
                short: "P",
                map: &provider,
            },
            Part {
                name: "two",
                short: "Q",
                map: &provider,
            },
            Part {
                name: "web",
                short: "W",
                map: &user,
            },
        ];
        let endpoints = |files: &[&str], side| {
            files
                .iter()
                .map(|f| Name {
                    kind: "route",
                    key: "/items".into(),
                    side,
                    file: (*f).to_owned(),
                    line: 1,
                })
                .collect()
        };
        let names = vec![
            (
                "one".into(),
                endpoints(&["z.py", "a.py", "missing.py", "c.py", "a.py"], Side::Gives),
            ),
            ("two".into(), endpoints(&["other.py"], Side::Gives)),
            (
                "web".into(),
                endpoints(&["one.js", "two.js", "three.js", "absent.js"], Side::Takes),
            ),
        ];
        let full = compose_with_counts("g", &parts, &links::links(&names));
        let compact = compose_scanned("g", &parts, &names);
        assert_eq!(full.map, compact.map);
        assert_eq!(
            (compact.connections, compact.maybe, compact.lost),
            (4, 4, 11)
        );
        assert_eq!((full.connections, full.maybe, full.lost), (4, 4, 11));
    }

    #[test]
    fn parallel_scan_keeps_path_order_and_exclusions_across_batches() {
        let tmp = tempfile::tempdir().unwrap();
        let source = Source {
            name: "web".into(),
            short: "W".into(),
            map: tmp.path().join("map.json"),
            repo: tmp.path().to_owned(),
            map_only: false,
        };
        let paths: Vec<_> = (0..48).map(|i| format!("client{i:02}.js")).collect();
        for file in paths.iter().rev() {
            std::fs::write(source.repo.join(file), "fetch('/orders');").unwrap();
        }
        let mut evidence = Evidence::default();
        let names = evidence.scan(&source).unwrap();
        assert_eq!(names.into_iter().map(|n| n.file).collect::<Vec<_>>(), paths);
        for dir in [".private", "node_modules"] {
            std::fs::create_dir(source.repo.join(dir)).unwrap();
            std::fs::write(source.repo.join(dir).join("more.js"), "fetch('/refunds');").unwrap();
        }
        assert!(evidence.matches(std::slice::from_ref(&source)));
        std::fs::remove_file(source.repo.join("client47.js")).unwrap();
        assert!(!evidence.matches(&[source]));
    }

    #[test]
    fn each_call_uses_its_own_url_instead_of_the_first_path_on_its_line() {
        let tmp = tempfile::tempdir().unwrap();
        let source = Source {
            name: "web".into(),
            short: "W".into(),
            map: tmp.path().join("map.json"),
            repo: tmp.path().to_owned(),
            map_only: false,
        };
        std::fs::write(
            source.repo.join("web.js"),
            "const icon = '/icon'; fetch('/orders'); fetch('/refunds');",
        )
        .unwrap();
        let names = Evidence::default().scan(&source).unwrap();
        assert_eq!(
            names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            ["/orders", "/refunds"]
        );
    }

    #[test]
    fn route_examples_and_trailing_comments_are_not_connections() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: dir.path().into(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        std::fs::write(
            dir.path().join("page.js"),
            r#"
            const hint = "fetch('/example')"; fetch('https://api.test/live'); // fetch('/retired')
            /* A multiline example
               fetch('/sample')
            */ fetch('/next');
            const result = `value ${fetch('/real')}`;"#,
        )
        .unwrap();
        std::fs::write(
            dir.path().join("server.py"),
            "@app.get('/live') # app.get('/doc')\ndef show(): pass\n",
        )
        .unwrap();
        let mut ev = Evidence::default();
        let names = ev.scan(&part).unwrap();
        assert_eq!(
            names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            ["/live", "/next", "/real", "/live"]
        );
        assert!(ev.matches(&[part]));
    }

    #[test]
    fn python_method_first_requests_use_the_url_and_invalidate_old_results() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "api".into(),
            short: "A".into(),
            repo: dir.path().into(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        let file = dir.path().join("service.py");
        let src = r#"requests.request("GET", f"https://host/orders/{number}"); httpx.request('post', url='/refunds')"#;
        std::fs::write(&file, src).unwrap();
        let old: Evidence = serde_json::from_value(
            json!({"A":{"files":{},"other":[fingerprint(Path::new("service.py"),src.as_bytes())]}}),
        )
        .unwrap();
        assert!(!old.matches(std::slice::from_ref(&part)));
        let mut current = Evidence::default();
        let names = current.scan(&part).unwrap();
        assert_eq!(
            names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            ["/orders/{}", "/refunds"]
        );
        assert!(current.matches(&[part]));
    }

    #[test]
    fn route_evidence_distinguishes_jsx_text_from_code_even_with_mixed_case_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: dir.path().into(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        for (file, src, valid_v1) in [
            (
                "a.jsx",
                "const p = <p>fetch('/sample'){fetch('/live')}</p>",
                false,
            ),
            (
                "b.TsX",
                "const hint = \"fetch('/sample')\"; fetch('/live');",
                false,
            ),
            (
                "c.PY",
                "value = requests.get('/live') # requests.get('/sample')",
                false,
            ),
            ("d.js", "fetch('/live'); // fetch('/sample')", true),
            ("e.JS", "fetch('/live'); // fetch('/live')", true),
        ] {
            let path = dir.path().join(file);
            std::fs::write(&path, src).unwrap();
            let mut ev = Evidence::default();
            let names = ev.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                ["/live"],
                "{file}"
            );
            assert!(ev.matches(std::slice::from_ref(&part)));
            let files = json!({file:format!("sha256:{:x}", Sha256::digest(src.as_bytes()))});
            let previous: Evidence =
                serde_json::from_value(json!({"W":{"files": files, "other":[], "rules":1}}))
                    .unwrap();
            assert_eq!(
                previous.matches(std::slice::from_ref(&part)),
                valid_v1,
                "{file}"
            );
            std::fs::remove_file(path).unwrap();
        }
    }

    fn web_part(path: &Path) -> Source {
        Source {
            name: "web".into(),
            short: "W".into(),
            repo: path.into(),
            map: path.join("map.json"),
            map_only: false,
        }
    }

    #[test]
    fn message_examples_never_create_connections_or_remove_live_calls() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        for (file, src) in [
            (
                "a.jsx",
                r#"const p = <p>bus.emit('example'){bus.emit('live')}</p>; // bus.emit('old')"#,
            ),
            (
                "b.JS",
                r#"const note = "bus.emit('example')"; bus.emit('live'); // bus.emit('old')"#,
            ),
            (
                "c.py",
                r#"hint = "bus.publish('example')"; bus.publish('live') # bus.publish('old')"#,
            ),
        ] {
            let path = dir.path().join(file);
            std::fs::write(&path, src).unwrap();
            let mut ev = Evidence::default();
            let names = ev.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                ["live"],
                "{file}"
            );
            assert!(ev.matches(std::slice::from_ref(&part)));
            for prior in [0, 1, 2] {
                let files = json!({file:format!("sha256:{:x}", Sha256::digest(src.as_bytes()))});
                let old: Evidence =
                    serde_json::from_value(json!({"W":{"files":files, "other":[], "rules":prior}}))
                        .unwrap();
                assert!(!old.matches(std::slice::from_ref(&part)));
            }
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_block_comment_does_not_hide_the_live_calls_that_follow_it() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let file = Path::new("page.js");
        for src in [
            "/* fetch('/sample') */ fetch('/live'); bus.on('ready', run);",
            "/* Start\n * fetch('/sample') */ fetch('/live'); bus.on('ready', run);",
        ] {
            std::fs::write(dir.path().join(file), src).unwrap();
            let mut ev = Evidence::default();
            let names = ev.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                ["/live", "ready"]
            );
            assert!(ev.matches(std::slice::from_ref(&part)));
            for prior in [0, 1, 2] {
                let old: Evidence = serde_json::from_value(json!({"W":{"files":{}, "other":[fingerprint(file, src.as_bytes())], "rules":prior}})).unwrap();
                assert!(!old.matches(std::slice::from_ref(&part)));
            }
        }
    }

    #[test]
    fn event_names_must_be_complete_static_arguments_not_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        for (line, expected) in [
            (
                "bus.emit('paid now'); bus.on('paid now', handler);",
                vec!["paid now", "paid now"],
            ),
            (
                "bus.emit(`paid${status}`); bus.emit('paid' + suffix);",
                vec![],
            ),
            (
                "bus.emit('paid!'); bus.once('paid!', handler);",
                vec!["paid!", "paid!"],
            ),
            (
                "/* bus.emit('fake') */ bus.emit('真实 事件');",
                vec!["真实 事件"],
            ),
            (
                "bus.emit('paid now'); // bus.on('paid now', handler)",
                vec!["paid now"],
            ),
            ("bus.emit('paid'); bus.emit('paid' + suffix);", vec!["paid"]),
        ] {
            std::fs::write(dir.path().join("page.js"), line).unwrap();
            let mut ev = Evidence::default();
            let names = ev.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                expected,
                "{line}"
            );
            if names.len() == 2 {
                assert_ne!(names[0].side, names[1].side);
            }
            assert!(ev.matches(std::slice::from_ref(&part)));
        }
    }

    #[test]
    fn event_delimiters_can_follow_a_comment_or_line_break() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        for (src, expected) in [
            ("bus.emit('paid' /* details */, item);", vec!["paid"]),
            ("bus.emit('paid'\n);", vec!["paid"]),
            ("bus.on('paid now'\n, receive);", vec!["paid now"]),
            ("bus.emit('paid' /* computed */ + id);", vec![]),
            ("bus.emit('paid'\n+ id);", vec![]),
            ("ipcRenderer.send('paid' + id);", vec![]),
            ("ipcMain.on('paid', handler);", vec!["paid"]),
        ] {
            std::fs::write(dir.path().join("page.js"), src).unwrap();
            let names = Evidence::default().scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                expected,
                "{src}"
            );
        }
    }

    #[test]
    fn event_cache_checks_both_positive_and_negative_v3_results() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let file = Path::new("page.js");
        for (src, had_hit, compatible) in [
            ("bus.on('paid now', run);", false, false),
            ("bus.emit('paid now');", true, false),
            ("bus.emit(`paid${status}`);", true, false),
            ("bus.emit('paid');", true, true),
            ("bus.emit('paid'); bus.emit('paid' + suffix);", true, true),
            ("// bus.on('paid now', run);", false, true),
        ] {
            std::fs::write(dir.path().join(file), src).unwrap();
            let prior = if had_hit {
                json!({"files":{"page.js":format!("sha256:{:x}", Sha256::digest(src))},"other":[],"rules":1,"checked":3})
            } else {
                json!({"files":{},"other":[fingerprint(file,src.as_bytes())],"rules":1,"checked":3})
            };
            let old: Evidence = serde_json::from_value(json!({"W":prior})).unwrap();
            assert_eq!(
                old.matches(std::slice::from_ref(&part)),
                compatible,
                "{src}"
            );
            let mut ev = Evidence::default();
            ev.scan(&part).unwrap();
            let encoded = serde_json::to_value(&ev).unwrap();
            assert_eq!(
                encoded["W"]["rules"],
                if compatible { 1 } else { 4 },
                "{src}"
            );
            let saved: Evidence = serde_json::from_value(encoded).unwrap();
            assert!(saved.matches(std::slice::from_ref(&part)));
        }
    }

    #[test]
    fn typed_calls_and_multiline_declarations_use_real_argument_lists() {
        use links::Side::{Gives, Takes};
        for (file, src, line, key, side) in [
            (
                "client.ts",
                "axios.get<Array<Item>>('/items/12')",
                1,
                "/items/{}",
                Takes,
            ),
            ("app.tsx", "fetch /* note */ ('/books')", 1, "/books", Takes),
            ("bus.ts", "bus.emit?.('paid', order);", 1, "paid", Gives),
            (
                "bus.TS",
                "bus.on<Handler>(\n 'paid', fn);",
                1,
                "paid",
                Takes,
            ),
            (
                "api.ts",
                "router.get(\n '/items/:id', show)",
                1,
                "/items/{}",
                Gives,
            ),
            (
                "api.py",
                "# Endpoint\n@app.get(\n name='ship', path='/ship/{id}')\ndef ship(): pass",
                2,
                "/ship/{}",
                Gives,
            ),
            (
                "api.py",
                "@app.route(rule='/pay')\ndef pay(): pass",
                1,
                "/pay",
                Gives,
            ),
        ] {
            let (names, rules) = names_in(Path::new(file), src.as_bytes(), None).unwrap();
            assert_eq!(names.len(), 1, "{src} {names:?}");
            assert_eq!(
                (names[0].line, names[0].key.as_str(), names[0].side),
                (line, key, side),
                "{src}"
            );
            assert_eq!(rules, CONNECTION_RULES, "{src}");
        }
        for (file, src) in [
            ("api.ts", "app.get('/users' + action, show)"),
            ("api.py", "@app.get('/items' + part)\ndef items(): pass"),
            ("client.ts", "const f = axios.get; other('/books')"),
            ("client.ts", "const s = \"axios.get<T>('/books')\""),
            (
                "client.ts",
                "bus.on<Handler>('paid'); bus.emit<T>('start' + id);",
            ),
            ("client.tsx", "const sample = <p>app.get('/orders', f)</p>"),
        ] {
            let (names, _) = names_in(Path::new(file), src.as_bytes(), None).unwrap();
            assert!(names.is_empty(), "{src} {names:?}");
        }
    }

    #[test]
    fn v5_evidence_is_reused_exactly_when_the_connections_still_agree() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let file = Path::new("page.ts");
        for (src, hit, agrees) in [
            ("app.get('/shops', fn);", true, true),
            ("app.get('/shops' + id, fn);", true, false),
            (
                "app.get('/shops', fn); app.get('/shops' + id, fn);",
                true,
                true,
            ),
            ("axios.get<T>('/shops');", false, false),
            ("fetch('/shops'); axios.get<T>('/shops');", true, true),
            ("fetch('/shops');\naxios.get<T>('/shops');", true, false),
            ("bus.emit('paid'); bus.emit<T>('paid');", true, true),
            ("bus.on<T>('paid', fn);", false, false),
            ("// bus.on<T>('paid', fn);", false, true),
            ("router.get(\n '/shops', fn);", false, false),
            ("router.get(\n '/shops' + suffix, fn);", false, true),
        ] {
            std::fs::write(dir.path().join(file), src).unwrap();
            let mut prior = if hit {
                json!({"files":{"page.ts":format!("sha256:{:x}",Sha256::digest(src))},"other":[]})
            } else {
                json!({"files":{},"other":[fingerprint(file,src.as_bytes())]})
            };
            prior["verified_with"] = json!(5);
            let old: Evidence = serde_json::from_value(json!({"W":prior})).unwrap();
            assert_eq!(old.matches(std::slice::from_ref(&part)), agrees, "{src}");
            let mut fresh = Evidence::default();
            fresh.scan(&part).unwrap();
            let data = serde_json::to_value(&fresh).unwrap();
            assert_eq!(data["W"]["rules"].as_u64().unwrap() <= 5, agrees, "{src}");
            assert!(fresh.matches(std::slice::from_ref(&part)), "{src}");
        }
    }

    #[test]
    fn static_event_arguments_survive_typescript_wrappers_and_line_breaks() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let cases = [
            ("bus.emit('paid' as const, value);", vec!["paid"]),
            ("bus.on(\n /* channel */ 'paid now', fn);", vec!["paid now"]),
            ("bus.publish(('paid') satisfies string);", vec!["paid"]),
            ("bus.emit('paid' + name as string);", vec![]),
            ("bus.emit(('paid' as string) + name);", vec![]),
            ("bus.on('paid' /* no callback */);", vec![]),
            (
                "bus.emit(\n 'paid' as const);bus.emit('paid' as const);",
                vec!["paid", "paid"],
            ),
        ];
        for (src, expected) in cases {
            std::fs::write(dir.path().join("events.TS"), src).unwrap();
            let mut evidence = Evidence::default();
            let names = evidence.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                expected,
                "{src}"
            );
            assert!(evidence.matches(std::slice::from_ref(&part)));
        }
    }

    #[test]
    fn computed_http_prefixes_do_not_point_to_a_different_static_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        for (file, src, expected) in [
            (
                "page.js",
                "fetch('/orders' + action); axios.get('/real')",
                vec!["/real"],
            ),
            (
                "page.ts",
                "fetch(\n /* order */ '/orders/7' as const\n);",
                vec!["/orders/{}"],
            ),
            (
                "page.ts",
                "const doc = \"fetch('/fake')\"; fetch(\"/books/o'brien\");",
                vec!["/books/o'brien"],
            ),
            (
                "page.py",
                "requests.get(url='/orders/7')",
                vec!["/orders/{}"],
            ),
            (
                "page.py",
                "httpx.request(\n method='GET', url=f'/orders/{ident}')",
                vec!["/orders/{}"],
            ),
            (
                "page.py",
                "requests.request('GET', '/orders' + path)",
                vec![],
            ),
            (
                "page.py",
                "requests.get('/orders', params={'url': '/ignored'})",
                vec!["/orders"],
            ),
        ] {
            let path = dir.path().join(file);
            std::fs::write(&path, src).unwrap();
            let mut ev = Evidence::default();
            let names = ev.scan(&part).unwrap();
            assert_eq!(
                names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
                expected,
                "{src}"
            );
            assert!(ev.matches(std::slice::from_ref(&part)));
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn a_recoverable_error_above_a_request_cannot_hide_it_from_old_map_checks() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let file = Path::new("unused.js");
        let src = "import requests\nrequests.request(\"GET\", \"https://api/orders/27\")";
        std::fs::write(dir.path().join(file), src).unwrap();
        let mut ev = Evidence::default();
        let names = ev.scan(&part).unwrap();
        assert_eq!(
            names
                .iter()
                .map(|n| (n.key.as_str(), n.line))
                .collect::<Vec<_>>(),
            [("/orders/{}", 2)],
            "{}",
            crate::guide::route_tree("unused.js", src)
                .unwrap()
                .root_node()
                .to_sexp()
        );
        let earlier: Evidence = serde_json::from_value(
            json!({"W":{"files":{},"other":[fingerprint(file,src.as_bytes())]}}),
        )
        .unwrap();
        assert!(!earlier.matches(std::slice::from_ref(&part)));
        assert!(ev.matches(std::slice::from_ref(&part)));
    }

    #[test]
    fn constructing_a_url_or_request_is_not_a_network_call() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        for (file, src, expected) in [
            ("web.py", "a = httpx.URL('/hypothetical')\nb = requests.Request(url='/draft')\nhttpx.post(url='/sent')", vec!["/sent"]),
            ("web.py", "urlopen(url='/open'); httpx.stream('GET', '/stream')", vec!["/open","/stream"]),
            ("web.js", "axios.getUri('/preview'); axios.postForm('/sent', form);", vec!["/sent"]),
        ] {
            let path=dir.path().join(file);
            std::fs::write(&path, src).unwrap();
            let names=Evidence::default().scan(&part).unwrap();
            assert_eq!(names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),expected,"{src}");
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn python_event_decorators_do_not_require_an_inline_callback() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let src = "@bus.on('paid')\ndef receive(data): pass\nbus.on('no callback')\n";
        std::fs::write(dir.path().join("events.py"), src).unwrap();
        let names = Evidence::default().scan(&part).unwrap();
        assert_eq!(
            names
                .iter()
                .map(|n| (n.key.as_str(), n.line, n.side))
                .collect::<Vec<_>>(),
            [("paid", 1, links::Side::Takes)]
        );
    }

    #[test]
    fn an_older_map_may_agree_even_if_a_later_reader_lost_the_event() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let code = "bus.emit('paid' as const, value);";
        std::fs::write(dir.path().join("page.ts"), code).unwrap();
        let files = json!({"page.ts":format!("sha256:{:x}",Sha256::digest(code))});
        let old: Evidence = serde_json::from_value(json!({"W":{
            "files":files,"other":[],"checked":3,"rules":1
        }}))
        .unwrap();
        assert!(old.matches(std::slice::from_ref(&part)));
        let mut published = Evidence::default();
        published.scan(&part).unwrap();
        // A new map cannot advertise support for v4 readers, which lost this literal.
        assert_eq!(serde_json::to_value(&published).unwrap()["W"]["rules"], 5);
    }

    #[test]
    fn a_v4_cache_is_rechecked_only_when_complete_arguments_change_the_result() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let file = Path::new("page.ts");
        for (src, had_hit, compatible) in [
            ("bus.emit('paid' as const);", false, false),
            ("bus.emit('paid'); bus.emit('paid' as const);", true, true),
            ("bus.emit('paid'); bus.emit('other' as const);", true, false),
            ("fetch('/orders' + suffix)", true, false),
            ("fetch(\n '/orders')", false, false),
            ("fetch('/orders'); fetch('/orders' + suffix)", true, true),
            ("// bus.emit('paid' as const);", false, true),
        ] {
            std::fs::write(dir.path().join(file), src).unwrap();
            let prior = if had_hit {
                json!({"files":{"page.ts":format!("sha256:{:x}", Sha256::digest(src))},"other":[],"rules":1,"scanned_with":4})
            } else {
                json!({"files":{},"other":[fingerprint(file,src.as_bytes())],"rules":4,"scanned_with":4})
            };
            let old: Evidence = serde_json::from_value(json!({"W":prior})).unwrap();
            assert_eq!(
                old.matches(std::slice::from_ref(&part)),
                compatible,
                "{src}"
            );
            let mut ev = Evidence::default();
            ev.scan(&part).unwrap();
            assert_eq!(
                serde_json::to_value(&ev).unwrap()["W"]["rules"]
                    .as_u64()
                    .unwrap()
                    <= 4,
                compatible,
                "{src}"
            );
        }
    }

    #[test]
    fn each_queue_call_on_one_line_uses_its_own_argument() {
        let dir = tempfile::tempdir().unwrap();
        let part = web_part(dir.path());
        let src = "void send(void) { xQueueSend(first, &a, 0); xQueueSend(second, &b, 0); }";
        std::fs::write(dir.path().join("queues.c"), src).unwrap();
        let mut ev = Evidence::default();
        let names = ev.scan(&part).unwrap();
        assert_eq!(
            names.iter().map(|n| n.key.as_str()).collect::<Vec<_>>(),
            ["first", "second"]
        );
        assert!(ev.matches(std::slice::from_ref(&part)));
        assert_eq!(serde_json::to_value(ev).unwrap()["W"]["rules"], 4);
    }

    #[test]
    fn only_repositories_with_different_routes_need_the_newer_reader() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: dir.path().into(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        let path = dir.path().join("page.jsx");
        std::fs::write(dir.path().join("service.py"), "requests.get('/users')").unwrap();
        for (src, expected) in [
            ("fetch('/orders');", 1),
            ("const view = <p>{fetch('/orders')}</p>", 1),
            (
                "const view = <p>fetch('/orders/1'){fetch('/orders/2')}</p>",
                1,
            ),
            ("const view = <p>fetch('/sample')</p>", 2),
            ("const view = <p>fetch('/sample'){fetch('/orders')}</p>", 2),
        ] {
            std::fs::write(&path, src).unwrap();
            let mut ev = Evidence::default();
            ev.scan(&part).unwrap();
            let data = serde_json::to_value(&ev).unwrap();
            assert_eq!(data["W"]["rules"], expected, "{src}");
            assert!(ev.matches(std::slice::from_ref(&part)));
        }
    }

    #[test]
    fn older_positive_evidence_is_rechecked_if_the_route_interpretation_changed() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: dir.path().into(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        for (line, valid) in [
            ("fetch('/orders');", true),
            ("fetch('/orders/2'); // fetch('/orders/1');", true),
            ("fetch('/orders'); // fetch('/orders');", true),
            ("fetch('/orders'); // fetch('/gone');", false),
        ] {
            std::fs::write(dir.path().join("web.js"), line).unwrap();
            let files = json!({"web.js":format!("sha256:{:x}", Sha256::digest(line.as_bytes()))});
            for legacy in [json!({"W":files}), json!({"W":{"files":files,"other":[]}})] {
                let earlier: Evidence = serde_json::from_value(legacy).unwrap();
                assert_eq!(
                    earlier.matches(std::slice::from_ref(&part)),
                    valid,
                    "{line}"
                );
            }
        }
    }

    #[test]
    fn a_new_route_in_an_unmatched_or_new_file_invalidates_the_system_map() {
        let dir = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: dir.path().to_owned(),
            map: dir.path().join("map.json"),
            map_only: false,
        };
        let path = dir.path().join("unrelated.js");
        std::fs::write(&path, "print('/orders');").unwrap();
        let mut evidence = Evidence::default();
        assert!(evidence.scan(&part).unwrap().is_empty());
        let encoded = serde_json::to_string(&evidence).unwrap();
        assert!(!encoded.contains("unrelated.js"));
        let evidence: Evidence = serde_json::from_str(&encoded).unwrap();
        let valid = || evidence.matches(std::slice::from_ref(&part));
        assert!(valid());
        std::fs::write(&path, "alert('/orders');").unwrap();
        assert!(valid(), "a non-route edit should not require a redraw");
        std::fs::write(&path, "fetch('/orders');").unwrap();
        assert!(!valid(), "the existing file became a caller");
        std::fs::remove_file(path).unwrap();
        assert!(valid());
        std::fs::write(
            dir.path().join("new.py"),
            "@app.get('/orders')\ndef f(): pass",
        )
        .unwrap();
        assert!(!valid(), "a provider was added after the scan");
    }

    #[test]
    fn an_empty_proof_cannot_hide_a_missing_scanned_member() {
        let tmp = tempfile::tempdir().unwrap();
        let part = Source {
            name: "web".into(),
            short: "W".into(),
            repo: tmp.path().to_owned(),
            map: tmp.path().join("map.json"),
            map_only: false,
        };
        let mut evidence = Evidence::default();
        assert!(!evidence.matches(std::slice::from_ref(&part)));
        evidence.scan(&part).unwrap();
        assert!(evidence.matches(std::slice::from_ref(&part)));
        assert!(Evidence::default().matches(&[Source {
            map_only: true,
            ..part
        }]));
    }

    #[test]
    fn route_and_proof_use_the_same_input_even_with_standalone_carriage_returns() {
        let tmp = tempfile::tempdir().unwrap();
        let source = Source {
            name: "api".into(),
            short: "A".into(),
            map: tmp.path().join("map.json"),
            repo: tmp.path().to_owned(),
            map_only: false,
        };
        let endpoint = source.repo.join("api.py");
        std::fs::write(
            &endpoint,
            "# API\r@app.get('/orders')\rdef orders(): pass\r",
        )
        .unwrap();
        std::fs::write(source.repo.join("unused.py"), "pass").unwrap();
        let mut evidence = Evidence::default();
        let names = evidence.scan(&source).unwrap();
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].key, "/orders");
        assert_eq!(names[0].line, 2);
        assert_eq!(evidence.0["A"].files().len(), 1);
        assert!(evidence.matches(std::slice::from_ref(&source)));
        std::fs::write(
            &endpoint,
            "# API\r@app.get('/refund')\rdef orders(): pass\r",
        )
        .unwrap();
        assert!(!evidence.matches(&[source]));
    }

    #[test]
    fn connection_evidence_cannot_follow_a_different_root_or_map_only_binding() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("api");
        std::fs::create_dir(&repo).unwrap();
        let outside = tmp.path().join("other.py");
        std::fs::write(&outside, "pass").unwrap();
        let mut source = Source {
            name: "api".into(),
            short: "A".into(),
            map: repo.join("map.json"),
            repo,
            map_only: false,
        };
        let hash = crate::git::digest_file(&outside).unwrap();
        let proof: Evidence = serde_json::from_value(json!({"A":{"../other.py":hash}})).unwrap();
        assert!(!proof.matches(std::slice::from_ref(&source)));
        std::fs::write(source.repo.join("inside.py"), "pass").unwrap();
        let proof: Evidence = serde_json::from_value(json!({"A":{"inside.py":hash}})).unwrap();
        assert!(proof.matches(std::slice::from_ref(&source)));
        source.map_only = true;
        assert!(!proof.matches(&[source]));
    }

    #[test]
    fn local_branches_and_loops_are_scoped_to_their_own_member() {
        let local = json!({
            "stages":[{"id":"A","parallel":true,"nodes":[{"id":"A1","title":"1"},{"id":"A2","title":"2"}]},
                      {"id":"B","nodes":[{"id":"B1","title":"3"}]}],
            "links":[{"from":"A1","to":"B","label":"local"}, {"from":"missing","to":"B1"}],
            "loops":[{"from":"B1","to":"A2","label":"retry"}]
        });
        let parts = [
            Part {
                name: "web",
                short: "W",
                map: &local,
            },
            Part {
                name: "svc",
                short: "S",
                map: &local,
            },
        ];
        let (map, lost) = compose("demo", &parts, &[]);
        assert_eq!(lost, 0);
        let doc: archmap_core::MapDocument = serde_json::from_value(map).unwrap();
        let edges = doc.edges();
        assert_eq!(edges.len(), 4);
        assert!(edges
            .iter()
            .any(|e| e.source == "W-A1" && e.target == "W-B1" && e.label == "local"));
        assert!(edges
            .iter()
            .any(|e| e.source == "S-B1" && e.target == "S-A2" && e.kind == "loop"));
        assert!(edges.iter().all(|e| e.source[..1] == e.target[..1]));
    }

    #[test]
    fn repositories_become_systems_and_their_connections_link_steps() {
        let service = json!({"root": ".", "stages": [{"id": "A", "name": "接口", "main": true, "lane": "main", "nodes": [
            {"id": "A1", "title": "退款接口", "what": "收退款请求", "code": ["api.py:refund"]},
        ]}]});
        let web = json!({"root": "src", "stages": [{"id": "A", "name": "页面", "nodes": [
            {"id": "A1", "title": "退款页", "code": ["page.ts"]},
        ]}]});
        let parts = [
            Part {
                name: "service",
                short: "SVC",
                map: &service,
            },
            Part {
                name: "web",
                short: "WEB",
                map: &web,
            },
        ];
        let end = |repo: &str, file: &str| End {
            repo: repo.into(),
            file: file.into(),
            line: 1,
        };
        let links = [
            Link {
                kind: "网络接口",
                key: "/refunds/{}".into(),
                from: end("service", "api.py"),
                to: end("web", "src/page.ts"),
                sure: true,
            },
            Link {
                kind: "消息",
                key: "orders".into(),
                from: end("service", "other.py"),
                to: end("web", "src/page.ts"),
                sure: false,
            },
        ];
        let (map, lost) = compose("小店", &parts, &links);
        assert_eq!(
            map["systems"],
            json!([{"id": "SVC", "label": "service"}, {"id": "WEB", "label": "web"}])
        );
        assert_eq!(map["stages"][1]["id"], "WEB-A");
        assert_eq!(map["stages"][1]["system"], "WEB");
        assert_eq!(map["stages"][0]["nodes"][0]["id"], "SVC-A1");
        assert!(map["stages"][0]["nodes"][0].get("code").is_none());
        assert_eq!(
            map["links"],
            json!([{"from": "SVC-A1", "to": "WEB-A1", "label": "网络接口 /refunds/{}"}])
        );
        assert_eq!(lost, 1, "other.py is on no step");
        let doc: archmap_core::MapDocument = serde_json::from_value(map).unwrap();
        assert_eq!(doc.nodes().count(), 2);
    }
}
