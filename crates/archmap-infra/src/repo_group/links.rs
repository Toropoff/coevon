//! How the repositories of a group connect, inferred from names their code uses. Each repository's scan already
//! recognises what it offers and what it uses: HTTP routes it serves and URLs it calls, topics and channels it writes
//! and reads (publish/subscribe, Electron IPC, events). Here the two sides are matched across repositories by name,
//! with route paths written one way (`/orders/{id}`, `/orders/:id`, `/orders/42` and `f"http://svc/orders/{i}"` are
//! all `/orders/{}`). A name offered by more than one repository is not drawn as certain: it says "maybe".
mod calls;
use crate::scanner::Scan;
use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

/// Which side of a connection a name is on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Side {
    /// Serves a route, writes a topic or channel.
    Gives,
    /// Calls a route, reads a topic or channel.
    Takes,
}

/// A name a repository's code uses for a connection, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Name {
    /// "网络接口" or "消息".
    pub kind: &'static str,
    /// What both sides must write the same: a route path in one form, or a topic or channel name.
    pub key: String,
    pub side: Side,
    pub file: String,
    pub line: u64,
}

// Match the call, not its URL literal. A string in an interpolation
// can itself contain executable expressions, so stop at the inner one.
fn in_code(tree: &tree_sitter::Tree, row: usize, column: usize, rules: u8) -> bool {
    use tree_sitter::Point;
    let mut node = tree
        .root_node()
        .descendant_for_point_range(Point::new(row, column), Point::new(row, column + 1));
    while let Some(n) = node {
        match n.kind() {
            "interpolation" | "template_substitution" => return true,
            "jsx_text" if rules >= 2 => return false,
            "comment" | "string" | "template_string" | "regex" => return false,
            _ => node = n.parent(),
        }
    }
    true
}

// A quoted prefix in a concatenation is not a channel. Use the parent of
// the literal so comments and newlines before a delimiter are harmless.
fn literal_argument(tree: &tree_sitter::Tree, row: usize, column: usize, len: usize) -> bool {
    use tree_sitter::Point;
    let start = Point::new(row, column);
    let end = Point::new(row, column + len + 2);
    let Some(literal) = tree
        .root_node()
        .named_descendant_for_point_range(start, end)
    else {
        return false;
    };
    literal.start_position() == start
        && literal.end_position() == end
        && matches!(literal.kind(), "string" | "template_string")
        && literal
            .parent()
            .is_some_and(|args| matches!(args.kind(), "arguments" | "argument_list"))
}

// Version 2 can only remove matches. Skip the compatibility comparison for
// ordinary lower-case files that cannot contain JSX text.
fn may_change_routes(file: &Path, bytes: &[u8]) -> bool {
    file.extension().and_then(|s| s.to_str()).is_none_or(|ext| {
        ext.bytes().any(|b| b.is_ascii_uppercase()) || (ext != "py" && bytes.contains(&b'<'))
    })
}

const DISPATCHERS: [&str; 2] = ["requests.request", "httpx.request"];

/// Filtering strings and comments can only remove a previous match.
/// Of the new rules only method-first requests can turn an unchanged
/// negative file into a positive one. Recheck uncertain encodings.
pub(super) fn may_gain_routes(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).map_or(true, |s| DISPATCHERS.iter().any(|name| s.contains(name)))
}

// A dispatch function takes the method before the URL. Keep the common
// scanner's first capture for comparison with maps built by older hosts.
fn request_url(call: &str) -> Option<&str> {
    let args = DISPATCHERS
        .iter()
        .find_map(|name| call.strip_prefix(name))?;
    static REQUEST: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"^\s*\(\s*["'][a-zA-Z]+["']\s*,\s*(?:url\s*=\s*)?[fF]?['"]([^'"]+)"#)
            .unwrap()
    });
    Some(REQUEST.captures(args)?.get(1)?.as_str())
}

// Version 0 used the raw first capture, 1 checked syntax and dispatchers,
// 2 also excludes JSX text and handles mixed-case source extensions.
pub(super) const ROUTE_RULES: u8 = 2;
// Version 3 checks message locations and can resume after a block comment.
pub(super) const SYNTAX_RULES: u8 = 3;
// Version 4 compares complete event names and per-call queue arguments.
pub(super) const EVENT_RULES: u8 = 4;
// Version 5 reads whole script arguments, including multiline calls.
pub(super) const ARGUMENT_RULES: u8 = 5;
// Version 6 also reads route declarations and calls with intervening tokens.
pub(super) const CONNECTION_RULES: u8 = 6;

pub(super) fn may_gain_calls(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).map_or(true, calls::possible)
}

fn route_keys(
    line: &str,
    side: Side,
    tree: Option<&tree_sitter::Tree>,
    row: usize,
    rules: u8,
) -> BTreeSet<String> {
    crate::scanner::http_paths(line, side == Side::Gives)
        .filter_map(|(start, path)| {
            if rules == 0 {
                return route_key(path);
            }
            let call = line[start..].trim_start();
            if (rules >= ARGUMENT_RULES && side == Side::Takes && calls::handles_request(call))
                || (rules >= CONNECTION_RULES
                    && side == Side::Gives
                    && calls::handles_provider(call))
            {
                return None;
            }
            if tree.is_some_and(|tree| !in_code(tree, row, line.len() - call.len(), rules)) {
                return None;
            }
            route_key(request_url(call).unwrap_or(path))
        })
        .collect()
}

/// Read each file with HTTP candidates once and release its tree before
/// looking at the next. Hand-off-only files do not require a second read.
pub fn names(scan: &Scan, repo: &Path) -> Vec<Name> {
    names_with(scan, Some(CONNECTION_RULES), None, |file| {
        let data = std::fs::read(repo.join(file)).ok()?;
        Some(std::borrow::Cow::Owned(
            crate::source_code::normalize_standalone_cr(String::from_utf8_lossy(&data))
                .into_owned(),
        ))
    })
    .0
}

/// The minimum compatible reader depends on the emitted connections,
/// including their line and direction, not the number of regex matches.
pub(super) fn names_in_file(
    scan: &Scan,
    file: &str,
    hits: &crate::scanner::SystemHits,
    text: &str,
    prior: Option<u8>,
) -> (Vec<Name>, u8) {
    names_with(
        scan,
        prior,
        Some((file, hits, calls::possible(text))),
        |_| Some(std::borrow::Cow::Borrowed(text)),
    )
}

fn names_with<'a>(
    scan: &Scan,
    prior: Option<u8>,
    system: Option<(&str, &crate::scanner::SystemHits, bool)>,
    mut read: impl FnMut(&str) -> Option<std::borrow::Cow<'a, str>>,
) -> (Vec<Name>, u8) {
    let slash = |s: &str| s.replace('\\', "/");
    let mut out = Vec::new();
    // A published map must exclude every incompatible reader. For an
    // existing map only the version that actually wrote it matters. A
    // later release may have lost a connection that we now recognize again.
    let mut required = 0;
    let mut compare = |first: u8, last: u8, differs: bool| {
        if differs && prior.is_none_or(|v| (first..=last).contains(&v)) {
            required = required.max(last + 1);
        }
    };
    let mut lines = BTreeMap::<&str, BTreeSet<(usize, Side)>>::new();
    for (file, line, _, why) in scan.groups.get("宿主扩展点").into_iter().flatten() {
        if why.starts_with("HTTP 接口") {
            lines.entry(file).or_default().insert((*line, Side::Gives));
        }
    }
    for ((kind, _), uses) in &scan.interfaces {
        if kind == "外部 HTTP" {
            for (_, file, line) in uses {
                lines.entry(file).or_default().insert((*line, Side::Takes));
            }
        }
    }
    let positions = system.map(|(_, hits, _)| hits);
    if let Some((file, hits, possible)) = system {
        if possible || !hits.messages.is_empty() {
            lines.entry(file).or_default();
        }
    }
    let resumed = |row: usize| positions.is_some_and(|hits| hits.resumed.contains(&row));
    for (file, hits) in lines {
        let Some(text) = read(file) else { continue };
        let mut tree = crate::guide::route_tree(file, &text);
        let parsed_before = tree.is_some();
        if !parsed_before && file.bytes().any(|c| c.is_ascii_uppercase()) {
            tree = crate::guide::route_tree(&file.to_ascii_lowercase(), &text);
        }
        let script = tree
            .as_ref()
            .filter(|_| system.is_some_and(|(_, _, possible)| possible));
        let (mut calls, mut additional) = script
            .map(|t| calls::Calls::read(t, &text))
            .unwrap_or_default();
        let source: Vec<_> = text.lines().collect();
        let earliest = match prior {
            Some(v) => v,
            None if may_change_routes(Path::new(file), text.as_bytes()) => 1,
            None => ROUTE_RULES,
        };
        for (line, side) in hits {
            let Some(index) = line.checked_sub(1) else {
                continue;
            };
            let Some(row) = source.get(index) else {
                continue;
            };
            if resumed(line) && tree.is_none() {
                continue;
            }
            let previous = route_keys(row, side, tree.as_ref(), index, ROUTE_RULES);
            let mut keys = previous.clone();
            if side == Side::Takes {
                if let Some(parsed) = &mut calls {
                    keys = route_keys(row, side, tree.as_ref(), index, ARGUMENT_RULES);
                    if let Some(requests) = parsed.requests.remove(&line) {
                        keys.extend(requests);
                    }
                }
                if let Some(more) = additional.requests.remove(&line) {
                    compare(ARGUMENT_RULES, ARGUMENT_RULES, !more.is_subset(&keys));
                    keys.extend(more);
                }
            } else if script.is_some() {
                keys = route_keys(row, side, tree.as_ref(), index, CONNECTION_RULES);
                if let Some(served) = additional.providers.remove(&line) {
                    keys.extend(served);
                }
                compare(ARGUMENT_RULES, ARGUMENT_RULES, keys != previous);
            }
            compare(
                if resumed(line) {
                    SYNTAX_RULES
                } else {
                    ROUTE_RULES
                },
                EVENT_RULES,
                keys != previous,
            );
            if resumed(line) {
                compare(0, ROUTE_RULES, !keys.is_empty());
            } else if earliest < ROUTE_RULES {
                let old_tree = if parsed_before { tree.as_ref() } else { None };
                compare(
                    earliest,
                    earliest,
                    keys != route_keys(row, side, old_tree, index, earliest),
                );
            }
            for key in keys {
                out.push(Name {
                    kind: "网络接口",
                    key,
                    side,
                    file: slash(file),
                    line: line as u64,
                });
            }
        }
        // Calls split over lines and generic calls can have no old line hit.
        let mut requests = calls
            .as_mut()
            .map(|c| std::mem::take(&mut c.requests))
            .unwrap_or_default();
        for (line, more) in additional.requests {
            let keys = requests.entry(line).or_default();
            compare(ARGUMENT_RULES, ARGUMENT_RULES, !more.is_subset(keys));
            keys.extend(more);
        }
        for (side, paths) in [(Side::Takes, requests), (Side::Gives, additional.providers)] {
            for (line, keys) in paths {
                compare(
                    0,
                    if side == Side::Gives {
                        ARGUMENT_RULES
                    } else {
                        EVENT_RULES
                    },
                    true,
                );
                for key in keys {
                    out.push(Name {
                        kind: "网络接口",
                        key,
                        side,
                        file: slash(file),
                        line: line as u64,
                    });
                }
            }
        }
        if let Some(positions) = positions {
            use crate::scanner::MessageRule;
            let mut messages = calls
                .as_mut()
                .map(|v| std::mem::take(&mut v.messages))
                .unwrap_or_default();
            for (key, uses) in &positions.messages {
                let mut previous = BTreeSet::new();
                let mut syntax = BTreeSet::new();
                let mut current = BTreeSet::new();
                let mut complete = messages.remove(key).unwrap_or_default();
                for hit in uses {
                    let side = if hit.writes { Side::Gives } else { Side::Takes };
                    let location = (hit.line, side);
                    let seen_before = !resumed(hit.line);
                    if seen_before && hit.rule != MessageRule::Current {
                        previous.insert(location);
                    }
                    if !tree.as_ref().map_or(seen_before, |t| {
                        in_code(t, hit.line - 1, hit.column, ROUTE_RULES)
                    }) {
                        continue;
                    }
                    if hit.rule != MessageRule::Current {
                        syntax.insert(location);
                    }
                    if hit.rule != MessageRule::Previous
                        && !tree.as_ref().zip(hit.literal).is_some_and(|(t, col)| {
                            !literal_argument(t, hit.line - 1, col, key.len())
                        })
                    {
                        current.insert(location);
                        if calls.is_none()
                            || !calls::handles_message(&source[hit.line - 1][hit.column..])
                        {
                            complete.insert(location);
                        }
                    }
                }
                if let Some(more) = additional.messages.remove(key) {
                    compare(ARGUMENT_RULES, ARGUMENT_RULES, !more.is_subset(&complete));
                    complete.extend(more);
                }
                compare(0, ROUTE_RULES, previous != complete);
                compare(SYNTAX_RULES, SYNTAX_RULES, syntax != complete);
                compare(EVENT_RULES, EVENT_RULES, current != complete);
                if !complete.is_empty() {
                    messages.insert(key.clone(), complete);
                }
            }
            for (key, more) in additional.messages {
                let locations = messages.entry(key).or_default();
                compare(ARGUMENT_RULES, ARGUMENT_RULES, !more.is_subset(locations));
                locations.extend(more);
            }
            if messages.keys().any(|k| !positions.messages.contains_key(k)) {
                compare(0, EVENT_RULES, true);
            }
            for (key, uses) in messages {
                for (line, side) in uses {
                    out.push(Name {
                        kind: "消息",
                        key: key.clone(),
                        side,
                        file: slash(file),
                        line: line as u64,
                    });
                }
            }
        }
    }
    for (name, uses) in &scan.handoffs {
        for (verb, _, file, line, _) in uses {
            let side = match verb.as_str() {
                "写" => Side::Gives,
                "读" => Side::Takes,
                _ => continue,
            };
            out.push(Name {
                kind: "消息",
                key: name.clone(),
                side,
                file: slash(file),
                line: *line as u64,
            });
        }
    }
    (out, required)
}

/// A route path written one way: no scheme, host, query or trailing slash; every parameter (`{id}`, `:id`, `<int:id>`,
/// `${id}`, a number) is `{}`. None when it is not a path (a bare name, a template with nothing fixed).
pub fn route_key(text: &str) -> Option<String> {
    let mut t = text.trim();
    for prefix in ["f\"", "f'", "`", "\"", "'"] {
        t = t.strip_prefix(prefix).unwrap_or(t);
    }
    let t = t.trim_end_matches(['"', '\'', '`']);
    // A query or fragment can itself contain an absolute URL. Remove
    // it before looking for the authority, including scheme-relative URLs.
    let t = t.split(['?', '#']).next().unwrap_or("");
    let authority = t.strip_prefix("//").or_else(|| {
        let (scheme, rest) = t.split_once("://")?;
        (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
            .then_some(rest)
    });
    let path = match authority {
        Some(rest) => &rest[rest.find('/')?..],
        None => t,
    };
    if !path.starts_with('/') {
        return None;
    }
    let parts: Vec<String> = path
        .split('/')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let param = (p.starts_with('{') && p.ends_with('}'))
                || p.starts_with(':')
                || (p.starts_with('<') && p.ends_with('>'))
                || (p.starts_with("${") && p.ends_with('}'))
                || p.chars().all(|c| c.is_ascii_digit());
            if param {
                "{}".to_owned()
            } else {
                p.to_ascii_lowercase()
            }
        })
        .collect();
    if parts.iter().all(|p| p == "{}") {
        return None;
    }
    Some(format!("/{}", parts.join("/")))
}

/// One end of a connection: a repository, and the file and line in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct End {
    pub repo: String,
    pub file: String,
    pub line: u64,
}

/// A connection between two repositories.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Link {
    pub kind: &'static str,
    pub key: String,
    /// The side that serves or writes.
    pub from: End,
    /// The side that calls or reads.
    pub to: End,
    /// False when more than one repository offers this name, so which one is meant is not known.
    pub sure: bool,
}

/// The connections between repositories: each name offered in one repository and used in another. Within a repository
/// its own map already shows how its parts connect. Keep distinct files:
/// two callers in the same repo can belong to different steps.
pub fn links(repos: &[(String, Vec<Name>)]) -> Vec<Link> {
    links_by_owner(repos, |_, file| Some(file)).0
}

/// Collapse repeated endpoints before pairing. Preserve the number of
/// unmapped file pairs without allocating one Link for each of them.
pub(super) fn links_by_owner<'a, 'b>(
    repos: &'a [(String, Vec<Name>)],
    owner: impl Fn(&'a str, &'a str) -> Option<&'b str>,
) -> (Vec<Link>, usize) {
    // Repeated mentions in the same file share the same step owner.
    type Places<'a> = BTreeMap<&'a str, BTreeMap<&'a str, &'a Name>>;
    let mut found: BTreeMap<(&str, &str), (Places, Places)> = BTreeMap::new();
    for (repo, names) in repos {
        for name in names {
            let sides = found.entry((name.kind, name.key.as_str())).or_default();
            let side = if name.side == Side::Gives {
                &mut sides.0
            } else {
                &mut sides.1
            };
            side.entry(repo)
                .or_default()
                .entry(&name.file)
                .or_insert(name);
        }
    }
    struct Ends<'a> {
        total: usize,
        mapped: usize,
        distinct: Vec<&'a Name>,
    }
    let reduce = |places: Places<'a>| {
        places
            .into_iter()
            .map(|(repo, files)| {
                let mut ends = Ends {
                    total: files.len(),
                    mapped: 0,
                    distinct: Vec::new(),
                };
                let mut seen = std::collections::HashSet::new();
                for (file, name) in files {
                    if let Some(id) = owner(repo, file) {
                        ends.mapped += 1;
                        if seen.insert(id) {
                            ends.distinct.push(name);
                        }
                    }
                }
                (repo, ends)
            })
            .collect::<Vec<_>>()
    };
    let mut out = Vec::new();
    let mut lost = 0usize;
    for ((kind, key), (gives, takes)) in found {
        if gives.is_empty() || takes.is_empty() {
            continue;
        }
        // Even an unplaced provider makes an otherwise drawn link uncertain.
        let sure = gives.len() == 1;
        let callers = reduce(takes);
        for (from_repo, providers) in reduce(gives) {
            for (to_repo, users) in &callers {
                if from_repo == *to_repo {
                    continue;
                }
                lost += providers.total * users.total - providers.mapped * users.mapped;
                for from in &providers.distinct {
                    for to in &users.distinct {
                        out.push(Link {
                            kind,
                            key: key.to_owned(),
                            from: End {
                                repo: from_repo.to_owned(),
                                file: from.file.clone(),
                                line: from.line,
                            },
                            to: End {
                                repo: (*to_repo).to_owned(),
                                file: to.file.clone(),
                                line: to.line,
                            },
                            sure,
                        });
                    }
                }
            }
        }
    }
    (out, lost)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_path_is_read_from_the_line_the_scanner_found() {
        for (line, side, key) in [
            (
                r#"@app.get("/refunds/{refund_id}")"#,
                Side::Gives,
                "/refunds/{}",
            ),
            (
                "  return fetch(`/refunds/${id}`);",
                Side::Takes,
                "/refunds/{}",
            ),
            (
                r#"requests.get(f"http://svc/api/items/{i}")"#,
                Side::Takes,
                "/api/items/{}",
            ),
            (r#"router.post('/orders', handler)"#, Side::Gives, "/orders"),
        ] {
            assert_eq!(
                route_keys(line, side, None, 0, ROUTE_RULES),
                BTreeSet::from([key.to_owned()])
            );
        }
        assert!(route_keys("x = '/logo'", Side::Takes, None, 0, ROUTE_RULES).is_empty());
    }

    #[test]
    fn a_redirect_parameter_or_fragment_is_not_a_second_route() {
        for address in [
            "/orders?return=https://shop.invalid/payments",
            "/orders#https://shop.invalid/payments",
            "/orders?preview=/payments",
        ] {
            assert_eq!(route_key(address).as_deref(), Some("/orders"));
        }
        assert_eq!(route_key("https://shop.invalid?to=/payments"), None);
        assert_eq!(
            route_key("//shop.invalid/orders/42").as_deref(),
            Some("/orders/{}")
        );
    }

    #[test]
    fn route_paths_are_written_one_way() {
        for (text, key) in [
            ("/orders/{id}", Some("/orders/{}")),
            ("/orders/:id/", Some("/orders/{}")),
            ("/orders/<int:id>", Some("/orders/{}")),
            ("f\"http://svc/orders/{i}\"", Some("/orders/{}")),
            ("`/api/orders/${id}?full=1`", Some("/api/orders/{}")),
            (
                "https://example.invalid/API/Orders/42",
                Some("/api/orders/{}"),
            ),
            ("/{id}", None),
            ("orders", None),
            ("https://example.invalid", None),
        ] {
            assert_eq!(route_key(text).as_deref(), key, "{text}");
        }
    }

    fn name(kind: &'static str, key: &str, side: Side, file: &str) -> Name {
        Name {
            kind,
            key: key.into(),
            side,
            file: file.into(),
            line: 1,
        }
    }

    #[test]
    fn many_files_with_two_owners_are_paired_only_once() {
        let files = |side| {
            (0..4096)
                .map(|i| name("route", "/orders", side, &format!("{i}.ts")))
                .collect()
        };
        let repos = vec![
            ("api".to_owned(), files(Side::Gives)),
            ("web".to_owned(), files(Side::Takes)),
        ];
        let (links, lost) = links_by_owner(&repos, |repo, file| (file != "0.ts").then_some(repo));
        assert_eq!(links.len(), 1);
        assert_eq!(lost, 4096 * 4096 - 4095 * 4095);
        assert_eq!(links[0].from.file, "1.ts");
    }

    #[test]
    fn callers_in_different_files_of_one_repository_do_not_hide_each_other() {
        let repos = [
            (
                "api".to_owned(),
                vec![name("route", "/orders", Side::Gives, "api.py")],
            ),
            (
                "web".to_owned(),
                vec![
                    name("route", "/orders", Side::Takes, "home.ts"),
                    name("route", "/orders", Side::Takes, "home.ts"),
                    name("route", "/orders", Side::Takes, "panel.ts"),
                ],
            ),
        ];
        let found = links(&repos);
        assert_eq!(
            found
                .iter()
                .map(|link| link.to.file.as_str())
                .collect::<Vec<_>>(),
            ["home.ts", "panel.ts"]
        );
    }

    #[test]
    fn names_offered_in_one_repository_and_used_in_another_connect() {
        let repos = vec![
            (
                "service".to_owned(),
                vec![
                    name("网络接口", "/refunds/{}", Side::Gives, "api.py"),
                    name("网络接口", "/health", Side::Gives, "api.py"),
                    name("消息", "orders", Side::Gives, "pub.py"),
                    // Its own use of its own route is not a connection between repositories.
                    name("网络接口", "/refunds/{}", Side::Takes, "selftest.py"),
                ],
            ),
            (
                "web".to_owned(),
                vec![
                    name("网络接口", "/refunds/{}", Side::Takes, "page.ts"),
                    name("网络接口", "/nowhere", Side::Takes, "page.ts"),
                    name("消息", "orders", Side::Takes, "listen.ts"),
                ],
            ),
            (
                "mock".to_owned(),
                vec![name("消息", "orders", Side::Gives, "fake.py")],
            ),
        ];
        let found = links(&repos);
        let refunds: Vec<_> = found.iter().filter(|l| l.key == "/refunds/{}").collect();
        assert_eq!(refunds.len(), 1);
        assert_eq!(
            (refunds[0].from.repo.as_str(), refunds[0].to.repo.as_str()),
            ("service", "web")
        );
        assert!(refunds[0].sure);
        // Two repositories write "orders": each link says it is only maybe the one.
        let orders: Vec<_> = found.iter().filter(|l| l.key == "orders").collect();
        assert_eq!(orders.len(), 2);
        assert!(orders.iter().all(|l| !l.sure && l.to.repo == "web"));
        assert!(!found
            .iter()
            .any(|l| l.key == "/nowhere" || l.key == "/health"));
    }
}
