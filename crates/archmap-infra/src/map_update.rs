//! A map update an agent hands in: a whole new version of the map, written next to the map instead of over it. It is
//! compared with the map and split into items a person can take or leave one by one: the arrangement (which stages there
//! are, which steps are in them and in what order, their code and the links between them) as one item, and the words
//! (names and descriptions) of the map, of each stage, of each step and of each interface as one item each.
//!
//! Only what is named here ever comes from the agent. Taking the arrangement starts from the map as it is and brings over
//! just the arrangement; everything else a place has (its acceptance criteria, tests, anchors, interface configuration,
//! and the person's own record: history, what was retired, the draft note, the division of work, the rules) stays as it
//! was. Steps are matched by code locations and stages by the steps they hold, so a step keeps its identity when
//! the agent renames, moves or renumbers it, and a stage keeps its own when the agent inserts another before it.
use crate::i18n::say;
use serde_json::{Map, Value};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::{Path, PathBuf},
};

/// The words of each kind of place.
const MAP_WORDS: [&str; 2] = ["project", "summary"];
const STAGE_WORDS: [&str; 7] = [
    "name",
    "where",
    "handoff",
    "handoff_note",
    "states",
    "tag",
    "exit",
];
const STEP_WORDS: [&str; 7] = [
    "title", "what", "state", "timing", "group", "records", "settings",
];
const MODULE_WORDS: [&str; 4] = ["name", "what", "kind", "group"];
/// The arrangement of each kind of place. Nothing else is taken from an update.
const MAP_ARRANGEMENT: [&str; 8] = [
    "stages", "modules", "lanes", "systems", "links", "loops", "exits", "start",
];
const STAGE_ARRANGEMENT: [&str; 6] = ["id", "lane", "main", "parallel", "system", "nodes"];
const STEP_ARRANGEMENT: [&str; 3] = ["id", "code", "modules"];
const MODULE_ARRANGEMENT: [&str; 4] = ["id", "via", "code", "match"];
/// Lines of detail an arrangement item shows at most.
const DETAIL: usize = 30;

/// Where an agent hands in an update for a map: beside it, named after it.
pub fn proposal_path(map: &Path) -> PathBuf {
    let stem = map
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("arch-map");
    map.with_file_name(format!("{stem}.update.json"))
}

/// One thing the person can take or leave.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub key: String,
    /// arrangement, map, stage, step or module
    pub kind: &'static str,
    pub title: String,
    pub before: Vec<String>,
    pub after: Vec<String>,
}

fn first_code(step: &Value) -> &str {
    step["code"][0].as_str().unwrap_or_default().trim()
}

/// A code location can belong to several steps. Use the same disambiguation
/// on both sides, even when a proposal adds or removes one of those steps.
struct StepKeys {
    shared: HashSet<String>,
    distinct: HashSet<String>,
    reordered: HashMap<String, String>,
    // For a key reused with a different list, only the proposed side
    // gets a provisional key. Existing word selections keep their keys.
    changed: HashMap<String, Value>,
    previous: HashMap<String, String>,
}

impl StepKeys {
    fn between(current: &Value, proposed: &Value) -> Self {
        let mut shared = HashSet::new();
        let mut has_empty = [false; 2];
        let mut multiple = [false; 2];
        for (side, map) in [current, proposed].into_iter().enumerate() {
            let mut seen = HashSet::new();
            for node in stages(map).iter().flat_map(nodes) {
                let list = &node["code"];
                multiple[side] |= list.get(1).is_some();
                let code = list[0].as_str().unwrap_or_default().trim();
                if code.is_empty() {
                    has_empty[side] = true;
                } else if !seen.insert(code) {
                    shared.insert(code.to_owned());
                }
            }
        }
        // A renumbering can reuse an old ID for its neighbour. A complete
        // code list that is unique on each side is stronger evidence.
        let mut distinct = HashSet::new();
        if !shared.is_empty() {
            let unique = |map: &Value| {
                let mut counts = HashMap::new();
                for node in stages(map).iter().flat_map(nodes) {
                    if shared.contains(first_code(node)) {
                        *counts.entry(node["code"].to_string()).or_insert(0usize) += 1;
                    }
                }
                counts
            };
            let next = unique(proposed);
            for (list, n) in unique(current) {
                if n == 1 && next.get(&list) == Some(&1) {
                    distinct.insert(list);
                }
            }
        }
        // Prefer a unique set of the same locations over a first location
        // that may now belong to a neighbour. If several lists differ only
        // by order, preserve exact ordered matches instead of guessing.
        fn by_locations(map: &Value) -> HashMap<Vec<&str>, Option<&Value>> {
            let mut groups = HashMap::new();
            for node in stages(map).iter().flat_map(nodes) {
                let Some(code) = node["code"].as_array().filter(|c| c.len() > 1) else {
                    continue;
                };
                let mut locations: Vec<_> = code.iter().filter_map(Value::as_str).collect();
                locations.sort_unstable();
                groups
                    .entry(locations)
                    .and_modify(|v| *v = None)
                    .or_insert(Some(node));
            }
            groups
        }
        let mut reordered = HashMap::new();
        if multiple == [true, true] {
            let old = by_locations(current);
            for (locations, node) in by_locations(proposed) {
                if let (Some(Some(before)), Some(after)) = (old.get(&locations), node) {
                    if before["code"] != after["code"] {
                        let common = format!("::{}", before["code"]);
                        reordered.insert(before["code"].to_string(), common.clone());
                        reordered.insert(after["code"].to_string(), common);
                    }
                }
            }
        }
        let mut keys = Self {
            shared,
            distinct,
            reordered,
            changed: HashMap::new(),
            previous: HashMap::new(),
        };
        if has_empty.contains(&true) || multiple.contains(&true) {
            keys.pair_remaining(current, proposed);
        }
        keys
    }

    // Never displace an existing match. A surviving location can follow
    // a step to a new ID, but a split or merge has no unique recipient.
    fn pair_remaining(&mut self, current: &Value, proposed: &Value) {
        fn bindings<'a>(map: &'a Value, keys: &StepKeys) -> HashMap<String, &'a Value> {
            stages(map)
                .iter()
                .flat_map(nodes)
                .map(|n| (keys.raw_key(n), n))
                .collect()
        }

        // Only locations with a single owner on both sides are evidence.
        fn owners<'a>(nodes: &'a HashMap<String, &Value>) -> HashMap<&'a str, Option<&'a str>> {
            let mut owners = HashMap::new();
            for (key, node) in nodes {
                for site in node["code"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    unique(&mut owners, site, key);
                }
            }
            owners
        }
        fn unique<'a>(table: &mut HashMap<&'a str, Option<&'a str>>, key: &'a str, value: &'a str) {
            let entry = table.entry(key).or_insert(Some(value));
            if *entry != Some(value) {
                *entry = None;
            }
        }

        let before = bindings(current, self);
        // Sharing the first site or reusing the same ID is weaker than a
        // unique match across the entire list. Reserve exact and reordered
        // lists first. Split the remaining collisions before pairing sites
        // so a split or merge is still visible if it kept the first site.
        let after: HashMap<_, _> = bindings(proposed, self)
            .into_iter()
            .map(|(key, node)| {
                if before
                    .get(&key)
                    .is_some_and(|old| old["code"] != node["code"])
                    && (self.reordered.is_empty()
                        || self.reordered.get(&node["code"].to_string()) != Some(&key))
                {
                    let provisional = format!("::pending:{key}");
                    self.changed.insert(key, node["code"].clone());
                    (provisional, node)
                } else {
                    (key, node)
                }
            })
            .collect();
        if before.keys().all(|key| after.contains_key(key)) {
            return;
        }
        let mut forward = HashMap::new();
        let mut reverse = HashMap::new();
        let old_sites = owners(&before);
        for (site, next) in owners(&after) {
            let (Some(&Some(old)), Some(next)) = (old_sites.get(site), next) else {
                continue;
            };
            if !after.contains_key(old) && !before.contains_key(next) {
                unique(&mut forward, old, next);
                unique(&mut reverse, next, old);
            }
        }
        for (&old, &next) in &forward {
            let Some(next) = next else { continue };
            if reverse.get(next) == Some(&Some(old)) {
                self.previous.insert(next.to_owned(), old.to_owned());
            }
        }
        // When there is no competing evidence, keep the old ID fallback
        // for a shared first site or for gaining/losing the first binding.
        let available: HashMap<_, _> = before
            .iter()
            .filter(|(key, _)| !after.contains_key(*key) && !forward.contains_key(key.as_str()))
            .map(|(key, node)| (text(node, "id"), (key, *node)))
            .collect();
        for (key, node) in &after {
            let id = text(node, "id");
            let Some((old, previous)) = available.get(id) else {
                continue;
            };
            if !id.is_empty()
                && !before.contains_key(key)
                && !reverse.contains_key(key.as_str())
                && (first_code(node).is_empty()
                    || first_code(previous).is_empty()
                    || first_code(node) == first_code(previous))
            {
                self.previous.insert(key.clone(), (*old).clone());
            }
        }
    }

    fn key(&self, node: &Value) -> String {
        let mut key = self.raw_key(node);
        if self.changed.get(&key) == Some(&node["code"]) {
            key = format!("::pending:{key}");
        }
        if self.previous.is_empty() {
            return key;
        }
        self.previous.get(&key).cloned().unwrap_or(key)
    }

    fn raw_key(&self, node: &Value) -> String {
        let code = first_code(node);
        if !self.reordered.is_empty() && node["code"].get(1).is_some() {
            if let Some(key) = self.reordered.get(&node["code"].to_string()) {
                return key.clone();
            }
        }
        if code.is_empty() || self.shared.contains(code) {
            // A real code location always starts with a nonempty file name.
            if !self.distinct.is_empty() && !code.is_empty() {
                let list = node["code"].to_string();
                if self.distinct.contains(&list) {
                    return format!("::{list}");
                }
            }
            format!(":{}:{code}", text(node, "id"))
        } else {
            code.to_owned()
        }
    }
}

fn stages(map: &Value) -> &[Value] {
    map.get("stages")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn nodes(stage: &Value) -> &[Value] {
    stage
        .get("nodes")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn modules(map: &Value) -> &[Value] {
    map.get("modules")
        .and_then(Value::as_array)
        .map_or(&[], Vec::as_slice)
}

fn text<'a>(place: &'a Value, key: &str) -> &'a str {
    place.get(key).and_then(Value::as_str).unwrap_or_default()
}

/// Steps by identity, with the id of the stage they are in.
fn steps<'a>(map: &'a Value, keys: &StepKeys) -> BTreeMap<String, (&'a Value, String)> {
    let mut out = BTreeMap::new();
    for stage in stages(map) {
        for node in nodes(stage) {
            out.insert(keys.key(node), (node, text(stage, "id").to_owned()));
        }
    }
    out
}

/// Pair stages by shared steps, then use matching IDs for empty stages
/// gaining or losing their first step. A move always wins over an empty
/// placeholder that happens to reuse an ID.
fn stage_pairs(current: &Value, proposed: &Value, keys: &StepKeys) -> HashMap<usize, usize> {
    let mut by_step: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_id = HashMap::new();
    for (c, stage) in stages(current).iter().enumerate() {
        by_id.insert(text(stage, "id"), c);
        for node in nodes(stage) {
            let owners = by_step.entry(keys.key(node)).or_default();
            if owners.last() != Some(&c) {
                owners.push(c);
            }
        }
    }
    let mut candidates: Vec<(usize, bool, usize, usize)> = Vec::new();
    for (p, stage) in stages(proposed).iter().enumerate() {
        let id = text(stage, "id");
        let mut counts = HashMap::new();
        let mut seen = HashSet::new();
        for node in nodes(stage) {
            let key = keys.key(node);
            if !seen.contains(&key) {
                let Some(owners) = by_step.get(&key) else {
                    continue;
                };
                seen.insert(key);
                for &c in owners {
                    *counts.entry(c).or_insert(0usize) += 1;
                }
            }
        }
        for (c, shared) in counts {
            candidates.push((shared, id == text(&stages(current)[c], "id"), p, c));
        }
        if let Some(&c) = by_id.get(id) {
            if nodes(stage).is_empty() || nodes(&stages(current)[c]).is_empty() {
                candidates.push((0, true, p, c));
            }
        }
    }
    candidates.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then(b.1.cmp(&a.1))
            .then(a.2.cmp(&b.2))
            .then(a.3.cmp(&b.3))
    });
    let (mut pairs, mut used) = (HashMap::new(), HashSet::new());
    for (_, _, p, c) in candidates {
        if !pairs.contains_key(&p) && used.insert(c) {
            pairs.insert(p, c);
        }
    }
    pairs
}

fn pick(place: &Value, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|k| place.get(*k).map(|v| ((*k).to_owned(), v.clone())))
        .collect()
}

/// Sets these fields of a place to what they are in another (taking away those the other does not have).
fn set_fields(place: &mut Value, from: &Value, fields: &[&str]) {
    let Some(map) = place.as_object_mut() else {
        return;
    };
    for k in fields {
        match from.get(*k) {
            Some(v) => {
                map.insert((*k).to_owned(), v.clone());
            }
            None => {
                map.remove(*k);
            }
        }
    }
}

/// Compare only the fields an arrangement can change. Do not clone either
/// tree just to discard the words, history and private settings.
fn same_arrangement(current: &Value, proposed: &Value) -> bool {
    fn same_list(a: Option<&Value>, b: Option<&Value>, same: fn(&Value, &Value) -> bool) -> bool {
        match (a, b) {
            (Some(Value::Array(left)), Some(Value::Array(right))) => {
                left.len() == right.len() && left.iter().zip(right).all(|(a, b)| same(a, b))
            }
            _ => a == b,
        }
    }
    fn same_stage(a: &Value, b: &Value) -> bool {
        STAGE_ARRANGEMENT.iter().all(|&field| match field {
            "nodes" => same_list(a.get(field), b.get(field), |s, t| {
                STEP_ARRANGEMENT.iter().all(|&k| s.get(k) == t.get(k))
            }),
            _ => a.get(field) == b.get(field),
        })
    }
    MAP_ARRANGEMENT.iter().all(|&field| {
        let (a, b) = (current.get(field), proposed.get(field));
        match field {
            "stages" => same_list(a, b, same_stage),
            "modules" => same_list(a, b, |s, t| {
                MODULE_ARRANGEMENT.iter().all(|&k| s.get(k) == t.get(k))
            }),
            _ => a == b,
        }
    })
}

/// An empty text or list is no different from none at all.
fn meaningful(v: Option<&Value>) -> Option<&Value> {
    v.filter(|v| match v {
        Value::Null => false,
        Value::String(s) => !s.trim().is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        _ => true,
    })
}

fn shown(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Array(a) => a
            .iter()
            .map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_owned))
            .collect::<Vec<_>>()
            .join(&say("list-sep", &[])),
        other => other.to_string(),
    }
}

/// Only what changes, side by side; a field the update empties says so.
fn changed(was: &Value, will: &Value, labels: &[(&str, String)]) -> (Vec<String>, Vec<String>) {
    let (mut before, mut after) = (Vec::new(), Vec::new());
    for (k, label) in labels {
        let (a, b) = (meaningful(was.get(*k)), meaningful(will.get(*k)));
        if a == b {
            continue;
        }
        if let Some(a) = a {
            before.push(say(
                "update-text",
                &[("label", &label), ("shown", &shown(a))],
            ));
        }
        match b {
            Some(b) => after.push(say(
                "update-text",
                &[("label", &label), ("shown", &shown(b))],
            )),
            None => after.push(say("update-cleared", &[("label", &label)])),
        }
    }
    (before, after)
}

fn words_differ(was: &Value, will: &Value, fields: &[&str]) -> bool {
    fields
        .iter()
        .any(|k| meaningful(was.get(*k)) != meaningful(will.get(*k)))
}

fn stage_labels() -> [(&'static str, String); 7] {
    [
        ("name", say("update-name", &[]).to_string()),
        ("where", say("update-where", &[]).to_string()),
        ("handoff", say("update-handoff", &[]).to_string()),
        ("handoff_note", say("update-handoff-note", &[]).to_string()),
        ("states", say("details-state", &[]).to_string()),
        ("tag", say("update-tag", &[]).to_string()),
        ("exit", say("graph-exit", &[]).to_string()),
    ]
}
fn step_labels() -> [(&'static str, String); 7] {
    [
        ("title", say("update-name", &[]).to_string()),
        ("what", say("update-what-does-now", &[]).to_string()),
        ("state", say("details-state", &[]).to_string()),
        ("timing", say("details-timing", &[]).to_string()),
        ("group", say("update-subheading", &[]).to_string()),
        ("records", say("details-records", &[]).to_string()),
        ("settings", say("details-settings-2", &[]).to_string()),
    ]
}
fn module_labels() -> [(&'static str, String); 4] {
    [
        ("name", say("update-name", &[]).to_string()),
        ("what", say("update-what-does", &[]).to_string()),
        ("kind", say("panels-kind", &[]).to_string()),
        ("group", say("update-group", &[]).to_string()),
    ]
}
fn map_labels() -> [(&'static str, String); 2] {
    [
        ("project", say("update-project-name", &[]).to_string()),
        ("summary", say("update-one-line-summary", &[]).to_string()),
    ]
}

/// The stages in a few lines, with how many steps each has.
fn outline(map: &Value) -> Vec<String> {
    let mut lines: Vec<String> = stages(map)
        .iter()
        .map(|s| {
            say(
                "update-text-2",
                &[
                    ("text", &text(s, "id")),
                    ("text2", &text(s, "name")),
                    ("steps", &(nodes(s).len())),
                    (
                        "as_bool",
                        &(if s["main"].as_bool() == Some(true) {
                            say("update-main-path", &[])
                        } else {
                            "".to_string()
                        }),
                    ),
                ],
            )
        })
        .collect();
    let count = |k: &str| map.get(k).and_then(Value::as_array).map_or(0, Vec::len);
    lines.push(say(
        "update-text-3",
        &[
            ("count", &count("links")),
            ("count2", &count("loops")),
            ("count3", &count("exits")),
            ("modules", &(modules(map).len())),
        ],
    ));
    lines
}

/// Everything the arrangement changes, place by place, in words: stages that came, went or were renumbered, steps that
/// moved, came, went or got other code, interfaces that came or went, and the links.
fn details(current: &Value, next: &Value) -> Vec<String> {
    let mut out = Vec::new();
    let keys = StepKeys::between(current, next);
    let pairs = stage_pairs(current, next, &keys);
    let matched: HashSet<usize> = pairs.values().copied().collect();
    for (p, stage) in stages(next).iter().enumerate() {
        match pairs.get(&p) {
            None => out.push(say(
                "update-new-stage",
                &[
                    ("text", &text(stage, "id")),
                    ("text2", &text(stage, "name")),
                ],
            )),
            Some(&c) => {
                let old = &stages(current)[c];
                if text(old, "id") != text(stage, "id") {
                    out.push(say(
                        "update-stage-renumbered-as",
                        &[
                            ("text", &text(old, "id")),
                            ("text2", &text(old, "name")),
                            ("text3", &text(stage, "id")),
                        ],
                    ));
                }
                let order = |s: &Value| {
                    nodes(s)
                        .iter()
                        .map(|node| keys.key(node))
                        .collect::<Vec<_>>()
                };
                let (was, now) = (order(old), order(stage));
                let old_keys: HashSet<_> = was.iter().collect();
                let new_keys: HashSet<_> = now.iter().collect();
                let kept = now.iter().filter(|k| old_keys.contains(k));
                let before = was.iter().filter(|k| new_keys.contains(k));
                if kept.ne(before) {
                    out.push(say(
                        "update-order-steps-in-stage",
                        &[("text", &text(stage, "id")), ("text2", &text(old, "name"))],
                    ));
                }
                for k in ["lane", "main", "parallel", "system"] {
                    if old.get(k) != stage.get(k) {
                        out.push(say(
                            "update-stage-changed",
                            &[
                                ("text", &text(stage, "id")),
                                ("text2", &text(old, "name")),
                                ("k", &k),
                            ],
                        ));
                    }
                }
            }
        }
    }
    for (c, old) in stages(current).iter().enumerate() {
        if !matched.contains(&c) {
            out.push(say(
                "update-stage-removed",
                &[("text", &text(old, "id")), ("text2", &text(old, "name"))],
            ));
        }
    }
    let (was, now) = (steps(current, &keys), steps(next, &keys));
    let stage_name = |map: &Value, id: &str| {
        stages(map)
            .iter()
            .find(|s| text(s, "id") == id)
            .map_or("", |s| text(s, "name"))
            .to_owned()
    };
    for (key, (node, sid)) in &now {
        match was.get(key) {
            None => out.push(say(
                "update-new-step-in-stage",
                &[
                    ("text", &text(node, "title")),
                    ("sid", &sid),
                    ("key", &first_code(node)),
                ],
            )),
            Some((old, was_sid)) => {
                let moved_stage = pairs
                    .iter()
                    .find(|(p, _)| text(&stages(next)[**p], "id") == sid)
                    .map(|(_, c)| text(&stages(current)[*c], "id"));
                if moved_stage != Some(was_sid.as_str()) {
                    out.push(say(
                        "update-step-moved-from-stage",
                        &[
                            ("text", &text(old, "title")),
                            ("was_sid", &was_sid),
                            ("stage_name", &stage_name(current, was_sid)),
                            ("sid", &sid),
                            ("stage_name2", &stage_name(next, sid)),
                        ],
                    ));
                }
                if old.get("code") != node.get("code") {
                    out.push(say(
                        "update-step-code-locations-changed",
                        &[("text", &text(old, "title"))],
                    ));
                }
                if meaningful(old.get("modules")) != meaningful(node.get("modules")) {
                    out.push(say(
                        "update-step-interfaces-used-changed",
                        &[("text", &text(old, "title"))],
                    ));
                }
            }
        }
    }
    for (key, (old, sid)) in &was {
        if !now.contains_key(key) {
            out.push(say(
                "update-step-removed-was-in",
                &[("text", &text(old, "title")), ("sid", &sid)],
            ));
        }
    }
    let ids = |map: &Value| -> BTreeMap<String, Value> {
        modules(map)
            .iter()
            .map(|m| (text(m, "id").to_owned(), m.clone()))
            .collect()
    };
    let (mods_was, mods_now) = (ids(current), ids(next));
    for (id, m) in &mods_now {
        match mods_was.get(id) {
            None => out.push(say("update-new-interface", &[("text", &text(m, "name"))])),
            Some(old) => {
                if pick(old, &MODULE_ARRANGEMENT) != pick(m, &MODULE_ARRANGEMENT) {
                    out.push(say(
                        "update-interface-how-s-recognized",
                        &[("text", &text(old, "name"))],
                    ));
                }
            }
        }
    }
    for (id, old) in &mods_was {
        if !mods_now.contains_key(id) {
            out.push(say(
                "update-interface-removed",
                &[("text", &text(old, "name"))],
            ));
        }
    }
    for (k, label) in [
        ("links", say("update-links", &[])),
        ("loops", say("update-loops", &[])),
        ("exits", say("update-exits", &[])),
        ("lanes", say("update-lanes", &[])),
        ("systems", say("update-systems", &[])),
        ("start", say("update-start", &[])),
    ] {
        if meaningful(current.get(k)) != meaningful(next.get(k)) {
            out.push(say("update-changed", &[("label", &label)]));
        }
    }
    if out.len() > DETAIL {
        let more = out.len() - DETAIL;
        out.truncate(DETAIL);
        out.push(say("update-text-4", &[("more", &more)]));
    }
    out
}

/// The items an update brings, against the map as it is now. Taking one changes the map, so the list is worked out again.
pub fn items(current: &Value, proposed: &Value) -> Vec<Item> {
    let mut out = Vec::new();
    let rearranged = !same_arrangement(current, proposed);
    if rearranged {
        // What the map would be, so the stages read as they would after taking it (their names stay until their own item).
        let mut next = current.clone();
        take_arrangement(&mut next, proposed);
        let mut after = outline(&next);
        after.push(String::new());
        after.extend(details(current, &next));
        out.push(Item {
            key: "arrangement".into(),
            kind: "arrangement",
            title: say("update-how-stages-steps-are", &[]),
            before: outline(current),
            after,
        });
    }
    if words_differ(current, proposed, &MAP_WORDS) {
        let (before, after) = changed(current, proposed, &map_labels());
        out.push(Item {
            key: "map".into(),
            kind: "map",
            title: say("update-map-s-name-summary", &[]),
            before,
            after,
        });
    }
    let keys = StepKeys::between(current, proposed);
    // Equal arrangements already have the same stages and steps in order.
    let pairs = rearranged.then(|| stage_pairs(current, proposed, &keys));
    for (p, stage) in stages(proposed).iter().enumerate() {
        let c = match &pairs {
            Some(pairs) => match pairs.get(&p) {
                Some(&c) => c,
                None => continue,
            },
            None => p,
        };
        let old = &stages(current)[c];
        if words_differ(old, stage, &STAGE_WORDS) {
            let (before, after) = changed(old, stage, &stage_labels());
            out.push(Item {
                key: format!("stage:{}", text(old, "id")),
                kind: "stage",
                title: say(
                    "update-stage-name-description",
                    &[("text", &text(old, "id")), ("text2", &text(old, "name"))],
                ),
                before,
                after,
            });
        }
    }
    let now_steps = steps(current, &keys);
    for stage in stages(proposed) {
        for node in nodes(stage) {
            let key = keys.key(node);
            let Some((old, _)) = now_steps.get(&key) else {
                continue;
            };
            if words_differ(old, node, &STEP_WORDS) {
                let (before, after) = changed(old, node, &step_labels());
                out.push(Item {
                    key: format!("step:{key}"),
                    kind: "step",
                    title: say(
                        "update-step-name-description",
                        &[("text", &text(old, "id")), ("text2", &text(old, "title"))],
                    ),
                    before,
                    after,
                });
            }
        }
    }
    let now_modules: HashMap<&str, &Value> = modules(current)
        .iter()
        .map(|m| (text(m, "id"), m))
        .collect();
    for module in modules(proposed) {
        let Some(old) = now_modules.get(text(module, "id")) else {
            continue;
        };
        if words_differ(old, module, &MODULE_WORDS) {
            let (before, after) = changed(old, module, &module_labels());
            out.push(Item {
                key: format!("module:{}", text(old, "id")),
                kind: "module",
                title: say(
                    "update-interface-name-description",
                    &[("text", &text(old, "name"))],
                ),
                before,
                after,
            });
        }
    }
    out
}

/// New places include their description with the arrangement, but cannot
/// silently introduce tests, acceptance rules, anchors or internal fields.
fn new_place(from: &Value, layout: &[&str], words: &[&str]) -> Value {
    let mut place = Value::Object(pick(from, layout));
    set_fields(&mut place, from, words);
    place
}

/// Existing places keep their metadata. A changed code list invalidates its
/// old anchors and the step is checked by name again.
fn take_arrangement(current: &mut Value, proposed: &Value) {
    let keys = StepKeys::between(current, proposed);
    let pairs = stage_pairs(current, proposed, &keys);
    let old_stages: Vec<Value> = stages(current).to_vec();
    let old_steps: HashMap<String, Value> = steps(current, &keys)
        .into_iter()
        .map(|(k, (n, _))| (k, n.clone()))
        .collect();
    let old_modules: HashMap<String, Value> = modules(current)
        .iter()
        .map(|m| (text(m, "id").to_owned(), m.clone()))
        .collect();
    let mut next_stages = Vec::new();
    for (p, stage) in stages(proposed).iter().enumerate() {
        let mut merged = match pairs.get(&p) {
            Some(&c) => {
                let mut kept = old_stages[c].clone();
                set_fields(&mut kept, stage, &STAGE_ARRANGEMENT);
                kept
            }
            None => new_place(stage, &STAGE_ARRANGEMENT, &STAGE_WORDS),
        };
        let mut steps_out = Vec::new();
        for node in nodes(stage) {
            let step = match old_steps.get(&keys.key(node)) {
                Some(old) => {
                    let mut kept = old.clone();
                    set_fields(&mut kept, node, &STEP_ARRANGEMENT);
                    if old.get("code") != node.get("code") {
                        if let Some(m) = kept.as_object_mut() {
                            m.remove("anchors");
                        }
                    }
                    kept
                }
                None => new_place(node, &STEP_ARRANGEMENT, &STEP_WORDS),
            };
            steps_out.push(step);
        }
        if stage["nodes"].is_array() {
            merged["nodes"] = Value::Array(steps_out);
        }
        next_stages.push(merged);
    }
    let next_modules: Vec<Value> = modules(proposed)
        .iter()
        .map(|module| match old_modules.get(text(module, "id")) {
            Some(old) => {
                let mut kept = old.clone();
                set_fields(&mut kept, module, &MODULE_ARRANGEMENT);
                if old.get("code") != module.get("code") {
                    if let Some(m) = kept.as_object_mut() {
                        m.remove("anchors");
                    }
                }
                kept
            }
            None => new_place(module, &MODULE_ARRANGEMENT, &MODULE_WORDS),
        })
        .collect();
    let ids: Vec<Value> = next_stages
        .iter()
        .map(|s| Value::String(text(s, "id").to_owned()))
        .collect();
    set_fields(current, proposed, &MAP_ARRANGEMENT);
    let Some(map) = current.as_object_mut() else {
        return;
    };
    map.insert("stages".into(), Value::Array(next_stages));
    if proposed["modules"].is_array() {
        map.insert("modules".into(), Value::Array(next_modules));
    }
    // An agent's arrangement is not a person's look: a first map stays unlooked at, stage by stage.
    if let Some(draft) = map.get_mut("draft").and_then(Value::as_object_mut) {
        draft.insert("unreviewed".into(), Value::Array(ids));
    }
}

/// Takes one item into the map: the arrangement, or the words of one place.
pub fn take(current: &mut Value, proposed: &Value, key: &str) -> Result<(), String> {
    match key {
        "arrangement" => {
            if !proposed.is_object() {
                return Err(say("update-map-update-isn-t", &[]));
            }
            take_arrangement(current, proposed);
            Ok(())
        }
        "map" => {
            set_fields(current, proposed, &MAP_WORDS);
            Ok(())
        }
        _ => {
            if let Some(id) = key.strip_prefix("stage:") {
                let c = stages(current)
                    .iter()
                    .position(|s| text(s, "id") == id)
                    .ok_or(say("update-stage-no-longer-on", &[]))?;
                let keys = StepKeys::between(current, proposed);
                let pairs = stage_pairs(current, proposed, &keys);
                let p = pairs
                    .iter()
                    .find(|(_, cc)| **cc == c)
                    .map(|(p, _)| *p)
                    .ok_or(say("update-stage-no-longer-in", &[]))?;
                let from = stages(proposed)[p].clone();
                let place = current
                    .get_mut("stages")
                    .and_then(Value::as_array_mut)
                    .and_then(|s| s.get_mut(c))
                    .ok_or(say("update-stage-no-longer-on", &[]))?;
                set_fields(place, &from, &STAGE_WORDS);
                Ok(())
            } else if let Some(code) = key.strip_prefix("step:") {
                let keys = StepKeys::between(current, proposed);
                let from = steps(proposed, &keys)
                    .get(code)
                    .map(|(n, _)| (*n).clone())
                    .ok_or(say("update-step-no-longer-in", &[]))?;
                let place = current
                    .get_mut("stages")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                    .flat_map(|s| {
                        s.get_mut("nodes")
                            .and_then(Value::as_array_mut)
                            .into_iter()
                            .flatten()
                    })
                    .find(|n| keys.key(n) == code)
                    .ok_or(say("update-step-no-longer-on", &[]))?;
                set_fields(place, &from, &STEP_WORDS);
                Ok(())
            } else if let Some(id) = key.strip_prefix("module:") {
                let from = modules(proposed)
                    .iter()
                    .find(|m| text(m, "id") == id)
                    .cloned()
                    .ok_or(say("update-interface-no-longer-in", &[]))?;
                let place = current
                    .get_mut("modules")
                    .and_then(Value::as_array_mut)
                    .into_iter()
                    .flatten()
                    .find(|m| text(m, "id") == id)
                    .ok_or(say("update-interface-no-longer-on", &[]))?;
                set_fields(place, &from, &MODULE_WORDS);
                Ok(())
            } else {
                Err(say("update-map-update-entry-isn", &[]))
            }
        }
    }
}

/// Prepare a single candidate for a whole-map check. Apply the selected
/// descriptions under their original keys first. The arrangement carries
/// them to their new locations, without cloning the map once per item.
/// A stale key returns None so the caller can check and report each item.
pub fn batch_candidate(current: &Value, proposed: &Value, keys: &[String]) -> Option<Value> {
    let mut wanted: HashSet<&str> = keys.iter().map(String::as_str).collect();
    let mut next = current.clone();
    if wanted.remove("map") {
        set_fields(&mut next, proposed, &MAP_WORDS);
    }
    let layout = wanted.remove("arrangement");
    if !wanted.is_empty() {
        let identity = StepKeys::between(current, proposed);
        if wanted.iter().any(|key| key.starts_with("stage:")) {
            for (p, c) in stage_pairs(current, proposed, &identity) {
                let stage = &mut next["stages"][c];
                if wanted.remove(format!("stage:{}", text(stage, "id")).as_str()) {
                    set_fields(stage, &stages(proposed)[p], &STAGE_WORDS);
                }
            }
        }
        let source = steps(proposed, &identity);
        // A step may move to a completely new stage.
        for stage in next
            .get_mut("stages")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            for node in stage
                .get_mut("nodes")
                .and_then(Value::as_array_mut)
                .into_iter()
                .flatten()
            {
                let id = identity.key(node);
                if wanted.remove(format!("step:{id}").as_str()) {
                    set_fields(node, source.get(&id)?.0, &STEP_WORDS);
                }
            }
        }
        let by_module: HashMap<_, _> = modules(proposed)
            .iter()
            .map(|m| (text(m, "id"), m))
            .collect();
        for module in next
            .get_mut("modules")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            let id = text(module, "id");
            if wanted.remove(format!("module:{id}").as_str()) {
                let from = by_module.get(id)?;
                set_fields(module, from, &MODULE_WORDS);
            }
        }
    }
    if !wanted.is_empty() {
        return None;
    }
    if layout {
        take_arrangement(&mut next, proposed);
    }
    Some(next)
}

/// Translate decisions made on the original map to keys after accepting
/// the arrangement. In particular, the old stage ID might now name a
/// different stage. A shared step can also become the only one at its site.
pub fn key_changes(current: &Value, proposed: &Value) -> BTreeMap<String, String> {
    let keys = StepKeys::between(current, proposed);
    let mut changes = BTreeMap::new();
    for (p, c) in stage_pairs(current, proposed, &keys) {
        let old = text(&stages(current)[c], "id");
        let new = text(&stages(proposed)[p], "id");
        if old != new {
            changes.insert(format!("stage:{old}"), format!("stage:{new}"));
        }
    }
    let after = StepKeys::between(proposed, proposed);
    for step in stages(proposed).iter().flat_map(nodes) {
        let old = keys.key(step);
        let new = after.key(step);
        if old != new {
            changes.insert(format!("step:{old}"), format!("step:{new}"));
        }
    }
    changes
}

/// Takes the items one after another, each only if the map still passes `check` with it; says which could not be taken
/// and why. With no keys named, takes all of them (the arrangement first, since the words follow it).
pub fn take_all(
    current: &mut Value,
    proposed: &Value,
    keys: &[String],
    check: &dyn Fn(&Value) -> Result<(), String>,
) -> Vec<(String, String)> {
    let mut wanted: Vec<String> = if keys.is_empty() {
        items(current, proposed)
            .into_iter()
            .map(|i| i.key)
            .collect()
    } else {
        keys.to_vec()
    };
    wanted.sort_by_key(|k| k != "arrangement");
    let mut refused = Vec::new();
    let mut changes = BTreeMap::new();
    for key in wanted {
        let effective = changes.get(&key).unwrap_or(&key);
        let mut next = current.clone();
        match take(&mut next, proposed, effective).and_then(|()| check(&next)) {
            Ok(()) => {
                if key == "arrangement" {
                    changes = key_changes(current, proposed);
                }
                *current = next;
            }
            Err(why) => refused.push((effective.clone(), why)),
        }
    }
    refused
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn draft() -> Value {
        json!({
            "schema": 2, "project": "shop", "repo": "R", "root": ".", "version": "草图",
            "summary": "由代码推出的草图：2 段、3 步，还没有人审过。",
            "team": {"roles": [{"id": "design", "owns": ["web/**"]}]}, "rules": "动手前先读 AGENTS.md",
            "stages": [
                {"id": "A", "name": "api", "lane": "main", "main": true, "nodes": [
                    {"id": "A1", "title": "handle", "what": "在 routes.py 第 1 行。", "code": ["src/api/routes.py:handle"],
                     "criteria": {"io": "收到订单"}},
                    {"id": "A2", "title": "reply", "what": "在 views.py 第 1 行。", "code": ["src/api/views.py:reply"]},
                ]},
                {"id": "B", "name": "core", "lane": "main", "main": true, "nodes": [
                    {"id": "B1", "title": "process", "what": "在 orders.py 第 1 行。", "code": ["src/core/orders.py:process"]},
                ]},
            ],
            "modules": [{"id": "sqlite3", "name": "sqlite3", "kind": "数据库", "group": "数据库", "what": "扫描认出它",
                         "config": {"file": "shop.db"}}],
            "lanes": [{"id": "main", "label": "主程序"}],
            "history": [], "draft": {"by": "code", "unreviewed": ["A", "B"]},
        })
    }

    /// What an agent hands back: Chinese names, descriptions, "reply" moved into a new third stage. It also drops the
    /// acceptance criteria, the interface's configuration, the team and the rules, and writes its own history and note.
    fn improved() -> Value {
        json!({
            "schema": 2, "project": "小店", "repo": "R", "root": ".", "version": "草图",
            "summary": "从下单到出结果。",
            "stages": [
                {"id": "A", "name": "接收请求", "lane": "main", "main": true, "nodes": [
                    {"id": "A1", "title": "解析请求", "what": "校验参数后交给订单处理。", "code": ["src/api/routes.py:handle"]},
                ]},
                {"id": "B", "name": "处理订单", "lane": "main", "main": true, "nodes": [
                    {"id": "B1", "title": "处理订单", "what": "算金额并保存。", "code": ["src/core/orders.py:process"]},
                ]},
                {"id": "C", "name": "回复", "lane": "main", "main": true, "nodes": [
                    {"id": "C1", "title": "生成回复", "what": "把结果写成页面。", "code": ["src/api/views.py:reply"]},
                ]},
            ],
            "modules": [{"id": "sqlite3", "name": "订单数据库", "kind": "数据库", "group": "数据", "what": "保存订单。"}],
            "lanes": [{"id": "main", "label": "主程序"}],
            "links": [{"from": "A1", "to": "B1", "label": "订单"}],
            "history": [{"at": "x", "ids": ["A1"]}], "draft": {"by": "agent", "unreviewed": []},
        })
    }

    fn keys(items: &[Item]) -> Vec<&str> {
        items.iter().map(|i| i.key.as_str()).collect()
    }

    #[test]
    fn an_update_comes_apart_into_the_arrangement_and_the_words_of_each_place() {
        let items = items(&draft(), &improved());
        assert_eq!(
            keys(&items),
            [
                "arrangement",
                "map",
                "stage:A",
                "stage:B",
                "step:src/api/routes.py:handle",
                "step:src/core/orders.py:process",
                "step:src/api/views.py:reply",
                "module:sqlite3",
            ]
        );
        let arrangement = &items[0];
        // The stages read as they would be: names stay until their own item is taken; the new stage comes with its own.
        assert!(
            arrangement
                .after
                .contains(&"A api：1 步（主路）".to_owned()),
            "{arrangement:?}"
        );
        assert!(
            arrangement
                .after
                .contains(&"C 回复：1 步（主路）".to_owned()),
            "{arrangement:?}"
        );
        assert!(
            arrangement.after.contains(&"新加 C 段「回复」".to_owned()),
            "{arrangement:?}"
        );
        assert!(
            arrangement
                .after
                .contains(&"步骤「reply」从 A 段「api」移到 C 段「回复」".to_owned()),
            "{arrangement:?}"
        );
        assert!(
            arrangement.after.contains(&"连接改了".to_owned()),
            "{arrangement:?}"
        );
        let step = &items[4];
        assert_eq!(step.title, "步骤 A1「handle」：名字和说明");
        assert_eq!(
            step.before,
            ["名字：handle", "现在怎么做：在 routes.py 第 1 行。"]
        );
        assert_eq!(
            step.after,
            ["名字：解析请求", "现在怎么做：校验参数后交给订单处理。"]
        );
    }

    #[test]
    fn words_alone_leave_the_arrangement_and_the_record_as_they_are() {
        let mut map = draft();
        take(&mut map, &improved(), "step:src/api/routes.py:handle").unwrap();
        take(&mut map, &improved(), "stage:B").unwrap();
        assert_eq!(map["stages"][0]["nodes"][0]["title"], "解析请求");
        assert_eq!(map["stages"][1]["name"], "处理订单");
        assert_eq!(
            map["stages"][0]["nodes"].as_array().unwrap().len(),
            2,
            "reply did not move"
        );
        assert_eq!(map["draft"]["by"], "code");
        let left = items(&map, &improved());
        assert!(!keys(&left).contains(&"step:src/api/routes.py:handle"));
        assert!(!keys(&left).contains(&"stage:B"));
        assert!(keys(&left).contains(&"arrangement"));
    }

    #[test]
    fn the_arrangement_brings_only_the_arrangement_and_keeps_everything_else_each_place_had() {
        let mut map = draft();
        take(&mut map, &improved(), "arrangement").unwrap();
        let stages: Vec<&str> = map["stages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        assert_eq!(stages, ["A", "B", "C"]);
        // The moved step keeps its words; the new stage, which had none, takes the agent's.
        assert_eq!(map["stages"][2]["nodes"][0]["title"], "reply");
        assert_eq!(map["stages"][2]["name"], "回复");
        assert_eq!(map["stages"][0]["name"], "api");
        assert_eq!(map["links"].as_array().unwrap().len(), 1);
        // What the agent left out or wrote for itself stays the person's.
        assert_eq!(
            map["stages"][0]["nodes"][0]["criteria"],
            json!({"io": "收到订单"})
        );
        assert_eq!(map["modules"][0]["config"], json!({"file": "shop.db"}));
        assert_eq!(map["team"], draft()["team"]);
        assert_eq!(map["rules"], "动手前先读 AGENTS.md");
        assert_eq!(map["history"], json!([]));
        assert_eq!(
            map["draft"],
            json!({"by": "code", "unreviewed": ["A", "B", "C"]})
        );
        assert_eq!(map["project"], "shop");
        let left = items(&map, &improved());
        assert!(!keys(&left).contains(&"arrangement"));
        assert!(keys(&left).contains(&"step:src/api/views.py:reply"));
    }

    #[test]
    fn a_stage_keeps_its_own_words_when_the_agent_puts_a_new_one_before_it() {
        let mut proposed = draft();
        // A new stage first, and the old A and B renumbered B and C, each renamed.
        let mut stages = proposed["stages"].as_array().unwrap().clone();
        stages[0]["id"] = json!("B");
        stages[0]["name"] = json!("接收请求");
        stages[1]["id"] = json!("C");
        stages[1]["name"] = json!("处理订单");
        stages.insert(
            0,
            json!({"id": "A", "name": "启动", "lane": "main", "main": true, "nodes": [
            {"id": "A1", "title": "main", "what": "入口。", "code": ["app.py:main"]}]}),
        );
        proposed["stages"] = json!(stages);
        let found = items(&draft(), &proposed);
        let titles: Vec<&str> = found.iter().map(|i| i.title.as_str()).collect();
        assert!(titles.contains(&"A 段「api」：名字和说明"), "{titles:?}");
        let api = found.iter().find(|i| i.key == "stage:A").unwrap();
        assert_eq!(
            api.after,
            ["名字：接收请求"],
            "the words for the old A are the renumbered B's"
        );
        let mut map = draft();
        take(&mut map, &proposed, "stage:A").unwrap();
        assert_eq!(map["stages"][0]["name"], "接收请求");
        // After the arrangement, the old A is B and still has its own name until its item is taken.
        let mut map = draft();
        take(&mut map, &proposed, "arrangement").unwrap();
        assert_eq!(map["stages"][1]["id"], "B");
        assert_eq!(map["stages"][1]["name"], "api");
        assert!(items(&map, &proposed)
            .iter()
            .any(|i| i.key == "stage:B" && i.after == ["名字：接收请求"]));
    }

    #[test]
    fn every_selection_including_a_move_matches_incremental_acceptance() {
        let mut map = draft();
        map["stages"][1]["nodes"][0]["code"] = map["stages"][0]["nodes"][1]["code"].clone();
        let mut proposal = improved();
        proposal["stages"][1]["nodes"][0]["code"] = map["stages"][1]["nodes"][0]["code"].clone();
        proposal["stages"][0]["id"] = json!("B");
        proposal["stages"][1]["id"] = json!("A");
        for current in [draft(), map] {
            for proposed in [improved(), proposal.clone()] {
                let all = items(&current, &proposed);
                for mask in 1..1usize << all.len() {
                    let selected: Vec<String> = all
                        .iter()
                        .enumerate()
                        .filter(|(i, _)| mask & (1 << i) != 0)
                        .map(|(_, i)| i.key.clone())
                        .collect();
                    let mut slow = current.clone();
                    assert!(take_all(&mut slow, &proposed, &selected, &|_| Ok(())).is_empty());
                    assert_eq!(
                        batch_candidate(&current, &proposed, &selected).unwrap(),
                        slow,
                        "{selected:?}"
                    );
                }
                assert!(batch_candidate(&current, &proposed, &["missing".into()]).is_none());
            }
        }
    }

    #[test]
    fn different_secondary_anchors_keep_shared_steps_distinct_across_renumbering() {
        let mut current = draft();
        let pair = &mut current["stages"][0]["nodes"];
        pair[0]["code"] = json!(["common.py:begin", "api.py:accept"]);
        pair[1]["code"] = json!(["common.py:begin", "api.py:reply"]);
        pair[1]["tests"] = json!(["keep reply"]);
        let mut proposed = current.clone();
        let next = &mut proposed["stages"][0]["nodes"];
        next.as_array_mut().unwrap().swap(0, 1);
        next[0]["id"] = json!("A1");
        next[1]["id"] = json!("A2");
        next[0].as_object_mut().unwrap().remove("tests");
        next[1].as_object_mut().unwrap().remove("criteria");
        take(&mut current, &proposed, "arrangement").unwrap();
        let nodes = &current["stages"][0]["nodes"];
        assert_eq!(nodes[0]["tests"], json!(["keep reply"]));
        assert!(nodes[0].get("criteria").is_none());
        assert_eq!(nodes[1]["criteria"]["io"], "收到订单");
        assert!(items(&current, &proposed).is_empty());
    }

    #[test]
    fn unreviewed_fields_are_not_imported_through_new_places() {
        let mut current = draft();
        let mut proposed = current.clone();
        proposed["stages"].as_array_mut().unwrap().push(json!({
            "id":"C","main":true,"name":"Shipping","private":"unlisted",
            "nodes":[{"id":"C1","title":"pack","what":"pack order","code":["pack.py:send"],
            "tests":["not in review"],"criteria":{"io":"unreviewed"},"anchors":[{"id":"foreign"}]}]
        }));
        proposed["modules"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"cache","kind":"db","name":"cache","config":{"key":"unreviewed"}}));
        take(&mut current, &proposed, "arrangement").unwrap();
        let stage = &current["stages"][2];
        let node = &stage["nodes"][0];
        assert_eq!(node["title"], "pack");
        assert!(
            node.get("tests").is_none()
                && node.get("criteria").is_none()
                && node.get("anchors").is_none()
        );
        assert!(stage.get("private").is_none());
        assert!(current["modules"][1].get("config").is_none());
        assert!(items(&current, &proposed).is_empty());
    }

    #[test]
    fn a_nullable_module_list_is_settled_after_one_acceptance() {
        let mut current = draft();
        let mut next = current.clone();
        next["modules"] = Value::Null;
        assert!(serde_json::from_value::<archmap_core::MapDocument>(next.clone()).is_ok());
        take(&mut current, &next, "arrangement").unwrap();
        assert!(items(&current, &next).is_empty());
    }

    #[test]
    fn a_stage_without_nodes_does_not_offer_the_same_arrangement_forever() {
        let mut current = draft();
        let mut proposed = current.clone();
        proposed["stages"]
            .as_array_mut()
            .unwrap()
            .push(json!({"id":"C","name":"Later","main":true}));
        take(&mut current, &proposed, "arrangement").unwrap();
        assert!(items(&current, &proposed).is_empty());
    }

    #[test]
    fn a_shared_code_location_cannot_move_criteria_or_hide_a_word_change() {
        let mut current = draft();
        current["stages"][0]["nodes"][1]["code"] = current["stages"][0]["nodes"][0]["code"].clone();
        current["stages"][0]["nodes"][1]["criteria"] = json!({"io":"keep second"});
        let mut proposed = current.clone();
        proposed["stages"][0]["nodes"][1]["title"] = json!("updated second");
        proposed["stages"][0]["nodes"][0]["title"] = json!("updated first");
        proposed["stages"][0]["nodes"]
            .as_array_mut()
            .unwrap()
            .reverse();
        let changes = items(&current, &proposed);
        let keys: HashSet<_> = changes
            .iter()
            .filter(|i| i.kind == "step")
            .map(|i| i.key.clone())
            .collect();
        assert_eq!(keys.len(), 2, "{changes:?}");
        take(&mut current, &proposed, "arrangement").unwrap();
        assert_eq!(
            current["stages"][0]["nodes"][0]["criteria"]["io"],
            "keep second"
        );
        assert_eq!(current["stages"][0]["nodes"][0]["title"], "reply");
        assert!(take_all(&mut current, &proposed, &[], &|_| Ok(())).is_empty());
        assert_eq!(
            current["stages"][0]["nodes"],
            proposed["stages"][0]["nodes"]
        );
    }

    #[test]
    fn a_refusal_is_reported_with_the_remaining_steps_new_key() {
        let mut map = draft();
        map["stages"][0]["nodes"][1]["code"] = map["stages"][0]["nodes"][0]["code"].clone();
        let mut next = map.clone();
        next["stages"][0]["nodes"].as_array_mut().unwrap().remove(0);
        next["stages"][0]["nodes"][0]["title"] = json!("refused");
        let refused = take_all(&mut map, &next, &[], &|v| {
            if v["stages"][0]["nodes"][0]["title"] == "refused" {
                Err("no".into())
            } else {
                Ok(())
            }
        });
        assert_eq!(items(&map, &next).len(), 1);
        assert_eq!(refused, [(items(&map, &next)[0].key.clone(), "no".into())]);
        assert_eq!(map["stages"][0]["nodes"][0]["title"], "reply");
    }

    #[test]
    fn reordering_code_locations_does_not_move_the_record_or_accept_unselected_words() {
        let mut original = draft();
        let node = &mut original["stages"][0]["nodes"][0];
        node["code"] = json!(["one.rs:go", "two.rs:send"]);
        node["tests"] = json!(["keep original"]);
        node["anchors"] = json!(["old"]);
        let mut proposal = original.clone();
        let next = &mut proposal["stages"][0]["nodes"][0];
        next["code"] = json!(["two.rs:send", "one.rs:go"]);
        next["title"] = json!("new title");
        next["tests"] = json!(["replacement"]);
        let mut layout = original.clone();
        take(&mut layout, &proposal, "arrangement").unwrap();
        let kept = &layout["stages"][0]["nodes"][0];
        assert_eq!(kept["tests"], json!(["keep original"]));
        assert_eq!(kept["title"], "handle");
        assert!(kept.get("anchors").is_none());
        let offered = items(&original, &proposal);
        assert_eq!(offered.len(), 2);
        let mut sequential = original.clone();
        assert!(take_all(&mut sequential, &proposal, &[], &|_| Ok(())).is_empty());
        let all: Vec<_> = offered.into_iter().map(|i| i.key).collect();
        assert_eq!(
            batch_candidate(&original, &proposal, &all).unwrap(),
            sequential
        );
        assert_eq!(sequential["stages"][0]["nodes"][0]["title"], "new title");
        assert!(items(&sequential, &proposal).is_empty());
    }

    #[test]
    fn word_only_updates_preserve_order_and_detect_changes_in_nested_references() {
        let map = json!({
            "stages":[{"id":"A","name":"one","nodes":[
                {"id":"A1","modules":["m"],"code":["one.rs"]},
                {"id":"A2","modules":["n"],"code":["two.rs"]}
            ]},{"id":"B","name":"two","nodes":[]}],
            "modules":[{"id":"m","name":"first"},{"id":"n","name":"second"}]
        });
        let mut words = map.clone();
        words["stages"][1]["name"] = json!("renamed");
        words["stages"][0]["nodes"][1]["criteria"] = json!(["private"]);
        words["modules"][0]["name"] = json!("new name");
        assert!(same_arrangement(&map, &words));
        let keys: Vec<_> = items(&map, &words).into_iter().map(|i| i.key).collect();
        assert_eq!(keys, ["stage:B", "module:m"]);
        let applied = batch_candidate(&map, &words, &keys).unwrap();
        assert_eq!(applied["stages"][1]["name"], "renamed");
        assert_eq!(applied["stages"][0], map["stages"][0]);
        assert_eq!(applied["modules"], words["modules"]);
        for path in ["/stages", "/stages/0/nodes", "/modules"] {
            let mut other = words.clone();
            other
                .pointer_mut(path)
                .unwrap()
                .as_array_mut()
                .unwrap()
                .reverse();
            assert!(!same_arrangement(&map, &other), "{path}");
        }
        words["stages"][0]["nodes"][0]["modules"] = json!(["n"]);
        assert!(!same_arrangement(&map, &words));
        assert!(!same_arrangement(
            &map,
            &json!({"stages":map["stages"],"modules":null})
        ));
        assert!(!same_arrangement(&json!({}), &json!({"modules":null})));
    }

    #[test]
    fn a_surviving_unique_location_keeps_the_record_when_the_first_location_changes() {
        for (before, after) in [
            (json!(["a.py:a", "b.py:b"]), json!(["b.py:b"])),
            (json!(["b.py:b"]), json!(["c.py:c", "b.py:b"])),
            (json!(["a.py:a", "b.py:b"]), json!(["c.py:c", "b.py:b"])),
        ] {
            let mut map = draft();
            let old = &mut map["stages"][0]["nodes"][0];
            old["code"] = before;
            old["anchors"] = json!(["old"]);
            let mut proposed = map.clone();
            let updated = &mut proposed["stages"][0]["nodes"][0];
            updated["code"] = after;
            updated["title"] = json!("different");
            updated["criteria"] = json!({"io":"ignore"});
            let mut layout = batch_candidate(&map, &proposed, &["arrangement".into()]).unwrap();
            let saved = &layout["stages"][0]["nodes"][0];
            assert_eq!(saved["criteria"]["io"], "收到订单");
            assert_eq!(saved["title"], "handle");
            assert!(saved.get("anchors").is_none());
            let changes = items(&map, &proposed);
            assert_eq!(changes.len(), 2);
            let chosen: Vec<_> = changes.iter().map(|c| c.key.clone()).collect();
            let all = batch_candidate(&map, &proposed, &chosen).unwrap();
            assert!(take_all(&mut map, &proposed, &chosen, &|_| Ok(())).is_empty());
            assert_eq!(map, all);
            assert!(take_all(&mut layout, &proposed, &[], &|_| Ok(())).is_empty());
            assert_eq!(layout, all);
        }
    }

    #[test]
    fn a_unique_remaining_site_outweighs_a_placeholder_reusing_the_old_id() {
        let mut map = draft();
        let old = &mut map["stages"][0]["nodes"][0];
        old["code"] = json!(["a.py:a", "b.py:b"]);
        old["private"] = json!("mine");
        let mut proposed = map.clone();
        let nodes = proposed["stages"][0]["nodes"].as_array_mut().unwrap();
        nodes[0]["code"] = json!(["b.py:b"]);
        nodes[0]["id"] = json!("A3");
        nodes[0]["title"] = json!("later");
        nodes[0]["private"] = json!("not accepted");
        nodes.insert(0, json!({"id":"A1","title":"new","code":[]}));
        let layout = batch_candidate(&map, &proposed, &["arrangement".into()]).unwrap();
        let applied = &layout["stages"][0]["nodes"];
        assert!(applied[0].get("private").is_none(), "{applied}");
        assert_eq!(applied[1]["private"], "mine");
        assert_eq!(applied[1]["title"], "handle");
        let keys: Vec<_> = items(&map, &proposed)
            .into_iter()
            .map(|it| it.key)
            .collect();
        let all = batch_candidate(&map, &proposed, &keys).unwrap();
        assert_eq!(all["stages"][0]["nodes"][1]["title"], "later");
        assert!(take_all(&mut map, &proposed, &keys, &|_| Ok(())).is_empty());
        assert_eq!(map, all);
    }

    #[test]
    fn a_shared_first_site_must_not_override_unique_sites_when_lists_change() {
        let mut current = draft();
        let old = &mut current["stages"][0]["nodes"];
        old[0]["code"] = json!(["common.py", "api.py:accept", "log.py:write"]);
        old[1]["code"] = json!(["common.py", "api.py:reply", "log.py:read"]);
        old[1]["tests"] = json!(["verify reply"]);
        let mut proposed = current.clone();
        let next = &mut proposed["stages"][0]["nodes"];
        next.as_array_mut().unwrap().swap(0, 1);
        for (i, node) in next.as_array_mut().unwrap().iter_mut().enumerate() {
            node["id"] = json!(format!("A{}", i + 1));
            node["code"].as_array_mut().unwrap().pop();
            node.as_object_mut().unwrap().remove("criteria");
            node.as_object_mut().unwrap().remove("tests");
        }
        next[0]["title"] = json!("updated reply");
        let changes = items(&current, &proposed);
        assert_eq!(changes.len(), 2, "{changes:?}");
        let chosen: Vec<_> = changes.iter().map(|c| c.key.clone()).collect();
        let combined = batch_candidate(&current, &proposed, &chosen).unwrap();
        let layout = batch_candidate(&current, &proposed, &["arrangement".into()]).unwrap();
        let nodes = &layout["stages"][0]["nodes"];
        assert_eq!(nodes[0]["tests"], json!(["verify reply"]));
        assert_eq!(nodes[0]["title"], "reply");
        assert_eq!(nodes[1]["criteria"]["io"], "收到订单");
        assert!(take_all(&mut current, &proposed, &chosen, &|_| Ok(())).is_empty());
        assert_eq!(current, combined);
        assert!(items(&current, &proposed).is_empty());
    }

    #[test]
    fn retaining_the_first_site_does_not_disambiguate_a_split_or_merge() {
        let mut one = draft();
        let nodes = one["stages"][0]["nodes"].as_array_mut().unwrap();
        nodes.truncate(1);
        nodes[0]["code"] = json!(["a.py:a", "b.py:b"]);
        let mut two = draft();
        let pair = &mut two["stages"][0]["nodes"];
        pair[0]["code"] = json!(["a.py:a"]);
        pair[1]["code"] = json!(["b.py:b"]);
        for (mut current, proposed) in [(one.clone(), two.clone()), (two, one)] {
            take(&mut current, &proposed, "arrangement").unwrap();
            for step in current["stages"][0]["nodes"].as_array().unwrap() {
                assert!(step.get("criteria").is_none(), "{step}");
            }
        }
    }

    #[test]
    fn splitting_a_steps_remaining_sites_cannot_assign_private_fields_by_id() {
        let mut map = draft();
        let old = &mut map["stages"][0]["nodes"][0];
        old["code"] = json!(["a.py:a", "b.py:b", "c.py:c"]);
        let mut proposed = map.clone();
        let nodes = &mut proposed["stages"][0]["nodes"];
        nodes[0]["code"] = json!(["b.py:b"]);
        nodes[1]["code"] = json!(["c.py:c"]);
        take(&mut map, &proposed, "arrangement").unwrap();
        for node in map["stages"][0]["nodes"].as_array().unwrap() {
            assert!(node.get("criteria").is_none(), "{node}");
        }
    }

    #[test]
    fn matching_a_remaining_location_never_steals_an_existing_binding() {
        let mut map = draft();
        let first = &mut map["stages"][0]["nodes"][0];
        first["code"] = json!(["a.py:a", "b.py:b"]);
        let mut proposed = map.clone();
        let pair = &mut proposed["stages"][0]["nodes"];
        pair[0]["code"] = json!(["b.py:b"]);
        pair[1]["code"] = json!(["a.py:a", "b.py:b"]);
        take(&mut map, &proposed, "arrangement").unwrap();
        let result = &map["stages"][0]["nodes"];
        assert!(result[0].get("criteria").is_none());
        assert_eq!(result[1]["criteria"]["io"], "收到订单");
    }

    #[test]
    fn a_stage_gaining_or_losing_its_only_step_keeps_unselected_words() {
        for insert in [true, false] {
            let mut map = draft();
            map["stages"][1]["private"] = json!("keep");
            let mut proposed = map.clone();
            if insert {
                map["stages"][1]["nodes"] = json!([]);
            } else {
                proposed["stages"][1]["nodes"] = json!([]);
            }
            proposed["stages"][1]["name"] = json!("renamed");
            proposed["stages"][1]["private"] = json!("reject");
            take(&mut map, &proposed, "arrangement").unwrap();
            assert_eq!(map["stages"][1]["private"], "keep");
            assert_eq!(map["stages"][1]["name"], "core");
            assert_eq!(keys(&items(&map, &proposed)), ["stage:B"]);
        }
    }

    #[test]
    fn a_step_gaining_or_losing_its_first_anchor_preserves_its_tests() {
        for (before, after) in [
            (json!([]), json!(["file.rs:f"])),
            (json!(["file.rs:f"]), json!([])),
        ] {
            let mut map = draft();
            map["stages"][0]["nodes"][0]["code"] = before;
            map["stages"][0]["nodes"][0]["tests"] = json!(["keep"]);
            let mut next = map.clone();
            next["stages"][0]["nodes"][0]["code"] = after;
            next["stages"][0]["nodes"][0]["title"] = json!("new");
            let mut layout = map.clone();
            take(&mut layout, &next, "arrangement").unwrap();
            assert_eq!(layout["stages"][0]["nodes"][0]["tests"], json!(["keep"]));
            assert_eq!(layout["stages"][0]["nodes"][0]["title"], "handle");
            assert_eq!(items(&layout, &next).len(), 1);
        }
    }

    #[test]
    fn renumbering_with_reordered_code_keeps_the_strongest_match() {
        let mut current = draft();
        let old = &mut current["stages"][0]["nodes"];
        old[0]["code"] = json!(["a.rs:x", "b.rs:y"]);
        old[1]["code"] = json!(["b.rs:y", "c.rs:z"]);
        old[0]["tests"] = json!(["one"]);
        old[1]["tests"] = json!(["two"]);
        let mut next = current.clone();
        let changed = &mut next["stages"][0]["nodes"];
        changed.as_array_mut().unwrap().reverse();
        changed[0]["id"] = json!("A1");
        changed[1]["id"] = json!("A2");
        changed[0]["code"] = json!(["c.rs:z", "b.rs:y"]);
        changed[1]["code"] = json!(["b.rs:y", "a.rs:x"]);
        take(&mut current, &next, "arrangement").unwrap();
        assert_eq!(current["stages"][0]["nodes"][0]["tests"], json!(["two"]));
        assert_eq!(current["stages"][0]["nodes"][1]["tests"], json!(["one"]));
        assert!(items(&current, &next).is_empty());
    }

    #[test]
    fn an_unanchored_step_keeps_its_own_tests_on_rearrangement() {
        let mut current = draft();
        current["stages"][0]["nodes"][0]["code"] = json!([]);
        current["stages"][0]["nodes"][0]["tests"] = json!(["keep"]);
        let mut proposed = current.clone();
        proposed["stages"][0]["nodes"][0]["tests"] = json!([]);
        proposed["stages"][0]["nodes"][0]["title"] = json!("new");
        proposed["stages"][0]["nodes"]
            .as_array_mut()
            .unwrap()
            .reverse();
        take(&mut current, &proposed, "arrangement").unwrap();
        assert_eq!(current["stages"][0]["nodes"][1]["tests"], json!(["keep"]));
        assert_eq!(current["stages"][0]["nodes"][1]["title"], "handle");
        assert_eq!(items(&current, &proposed).len(), 1);
    }

    #[test]
    fn selected_stage_words_follow_the_original_stage_through_renumbering() {
        let mut map = draft();
        let mut update = map.clone();
        update["stages"][0]["id"] = json!("B");
        update["stages"][0]["name"] = json!("new api");
        update["stages"][1]["id"] = json!("A");
        update["stages"][1]["name"] = json!("unselected");
        let keys = ["arrangement".into(), "stage:A".into()];
        assert!(take_all(&mut map, &update, &keys, &|_| Ok(())).is_empty());
        assert_eq!(map["stages"][0]["name"], "new api");
        assert_eq!(map["stages"][1]["name"], "core");
    }

    #[test]
    fn a_step_whose_code_changes_loses_anchors_that_no_longer_match() {
        let mut map = draft();
        map["stages"][1]["nodes"][0]["anchors"] = json!([{"id": "a1", "kind": "symbol", "file": "src/core/orders.py", "symbol": "process"}]);
        let mut proposed = map.clone();
        proposed["stages"][1]["nodes"][0]["code"] =
            json!(["src/core/orders.py:process", "src/core/orders.py:total"]);
        take(&mut map, &proposed, "arrangement").unwrap();
        assert!(map["stages"][1]["nodes"][0].get("anchors").is_none());
        assert_eq!(
            map["stages"][1]["nodes"][0]["code"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
    }

    #[test]
    fn taking_everything_gives_the_agents_map_with_the_persons_record() {
        let mut map = draft();
        let refused = take_all(&mut map, &improved(), &[], &|_| Ok(()));
        assert!(refused.is_empty());
        assert!(items(&map, &improved()).is_empty());
        assert_eq!(map["project"], "小店");
        assert_eq!(map["stages"][2]["nodes"][0]["title"], "生成回复");
        assert_eq!(map["modules"][0]["name"], "订单数据库");
        assert_eq!(map["team"], draft()["team"]);
        assert_eq!(map["history"], json!([]));
        assert_eq!(
            map["draft"],
            json!({"by": "code", "unreviewed": ["A", "B", "C"]})
        );
    }

    #[test]
    fn an_item_the_check_refuses_is_not_taken_and_says_why() {
        let mut map = draft();
        let check = |m: &Value| {
            if m["stages"].as_array().is_some_and(|s| s.len() > 2) {
                Err("段 C 的代码位置找不到".to_owned())
            } else {
                Ok(())
            }
        };
        let refused = take_all(
            &mut map,
            &improved(),
            &["arrangement".into(), "stage:A".into()],
            &check,
        );
        assert_eq!(
            refused,
            [("arrangement".to_owned(), "段 C 的代码位置找不到".to_owned())]
        );
        assert_eq!(map["stages"].as_array().unwrap().len(), 2);
        assert_eq!(map["stages"][0]["name"], "接收请求");
    }

    #[test]
    fn an_emptied_field_says_so_and_empty_is_the_same_as_none() {
        let mut proposed = draft();
        proposed["stages"][0]["nodes"][0]["what"] = json!("");
        proposed["stages"][0]["nodes"][1]["state"] = json!("");
        let items = items(&draft(), &proposed);
        assert_eq!(
            keys(&items),
            ["step:src/api/routes.py:handle"],
            "an empty state is no change"
        );
        assert_eq!(items[0].after, ["现在怎么做：（清空）"]);
    }

    #[test]
    fn a_map_without_interfaces_gets_no_empty_list_of_them() {
        let mut map = draft();
        let mut proposed = improved();
        for m in [&mut map, &mut proposed] {
            m.as_object_mut().unwrap().remove("modules");
        }
        take(&mut map, &proposed, "arrangement").unwrap();
        assert!(map.get("modules").is_none());
        assert!(!keys(&items(&map, &proposed)).contains(&"arrangement"));
    }

    #[test]
    fn the_update_sits_beside_the_map() {
        assert_eq!(
            proposal_path(Path::new("D:/data/maps/shop-1/arch-map.json")),
            Path::new("D:/data/maps/shop-1/arch-map.update.json")
        );
    }
}
