//! `coevon report [PATH]`: what was changed in a project, said for the person who has to accept it, whoever or whatever
//! made the change. Git says which lines, the code index which functions, the map which steps; the calls into them say
//! what else may behave differently. It says whether the change stayed inside the files that were allowed, and whether
//! the person's own test passed, and leaves the verdict on whether the change is right to them. No model is used.
use super::Below;
use crate::{blocked, guard::Selection, quick::View};
use archmap_core::MapDocument;
use archmap_infra::{
    changes::{self, Ranges},
    facts::{Function, Index},
    git, guide,
    i18n::say,
    map_code::root_of,
    Workspace,
};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    path::{Component, Path, PathBuf},
    process::{Command, Stdio},
    time::Instant,
};

const FILES: usize = 200;
const AFFECTED: usize = 40;
/// How far calls are followed back from what changed.
const FAR: usize = 2;
const SAID: usize = 8;

/// Reports what was changed in a project in plain words: which steps, what may be affected, whether it stayed inside the
/// allowed files, whether your test passed. For changes made by any AI tool, or by hand.
#[derive(clap::Args, Clone, Debug, Default, PartialEq, Eq)]
pub struct Request {
    /// The folder of the project (default: --repo, or the current folder)
    #[arg(value_name = "PATH")]
    pub path: Option<PathBuf>,
    /// Compare with this commit or branch instead of the last commit
    #[arg(long, value_name = "COMMIT")]
    pub since: Option<String>,
    /// A file or folder that was allowed to change, from the project's folder. Can be given more than once. Default:
    /// the features allowed with `coevon init --agents --allow`, if any
    #[arg(long, value_name = "FILE")]
    pub allow: Vec<PathBuf>,
    /// Your own test command, run in the project's folder, such as --test "npm test"
    #[arg(long, value_name = "COMMAND", value_parser = crate::test_command)]
    pub test: Option<String>,
    /// Fail for failed tests, out-of-scope edits, an unusable limit or incomplete audit records
    #[arg(long)]
    pub strict: bool,
    /// Report on just the changed files listed on standard input, as JSON: what one tool did.
    #[arg(long, hide = true)]
    pub listed: bool,
    #[command(flatten)]
    pub flags: super::Flags,
}

/// The change, as it was before the test was run.
pub struct Change {
    base: String,
    /// When that commit was made, in seconds since 1970: edits refused before it are settled.
    since: i64,
    lines: Ranges,
    /// Every changed file, relative to the repository: `new`, `deleted` or `changed`.
    files: BTreeMap<String, &'static str>,
    mode_changes: BTreeSet<String>,
    split_index: BTreeSet<String>,
    allowed: Vec<String>,
    test: Option<String>,
}

impl Change {
    /// Read the change before running the test, whose own files are not part of it.
    pub fn read(request: &Request, ws: &Workspace) -> Result<Self, String> {
        if !ws.repo.join(".git").exists() {
            return Err(say("report-no-git", &[]));
        }
        let asked = request.since.as_deref().unwrap_or("HEAD");
        let commit = |name: &str| {
            let name = format!("{name}^{{commit}}");
            git::run(
                &ws.repo,
                &[
                    "rev-parse",
                    "--verify",
                    "--quiet",
                    "--end-of-options",
                    &name,
                ],
            )
        };
        let base = commit(asked).map_err(|_| match &request.since {
            Some(_) => say("report-no-commit", &[("commit", &asked)]),
            None => say("report-no-first-commit", &[]),
        })?;
        let base = String::from_utf8_lossy(&base).trim().to_owned();
        let root = root_of(ws);
        let inside = |file: &str| git_relative(&root, file).is_some();
        let changes::ChangeSet {
            mut files,
            mut lines,
            mut mode_changes,
            mut split_index,
        } = changes::working_since_in(&ws.repo, &base, &root)?;
        files.retain(|file, _| inside(file));
        if request.listed {
            let listed: BTreeSet<String> =
                serde_json::from_reader(std::io::stdin().lock()).map_err(|e| e.to_string())?;
            files.retain(|file, _| listed.contains(file));
            // Only Stop supplies a list. If an open edit reversed a recent
            // commit, its hunks exist against HEAD but not the previous Stop.
            // Manual --since reports always keep their single requested base.
            let missing = |file: &str| inside(file) && !files.contains_key(file);
            if listed.iter().any(|f| missing(f)) {
                let head = git::text(&ws.repo, &["rev-parse", "--verify", "HEAD^{commit}"])?;
                if head != base {
                    let mut open = changes::working_since_in(&ws.repo, &head, &root)?;
                    for (file, state) in open.files {
                        if listed.contains(&file) && inside(&file) && !files.contains_key(&file) {
                            if open.mode_changes.contains(&file) {
                                mode_changes.insert(file.clone());
                            }
                            if open.split_index.contains(&file) {
                                split_index.insert(file.clone());
                            }
                            lines.insert(
                                file.clone(),
                                open.lines.remove(&file).ok_or("missing file ranges")?,
                            );
                            files.insert(file, state);
                        }
                    }
                }
            }
        }
        lines.retain(|file, _| files.contains_key(file));
        mode_changes.retain(|file| files.contains_key(file));
        split_index.retain(|file| files.contains_key(file));
        let allowed = request
            .allow
            .iter()
            .map(|path| allowed(path, &root))
            .collect::<Result<_, _>>()?;
        Ok(Self {
            base: match &request.since {
                // A name as the person knows it; a full commit id is as long as a line.
                Some(name) if !base.starts_with(name.as_str()) => name.clone(),
                _ => base.chars().take(9).collect(),
            },
            since: git::text(
                &ws.repo,
                &[
                    "show",
                    "-s",
                    "--no-notes",
                    "--no-show-signature",
                    "--format=%ct",
                    &base,
                    "--",
                ],
            )
            .ok()
            .and_then(|t| t.trim().parse().ok())
            .unwrap_or_default(),
            test: request
                .test
                .as_ref()
                .filter(|_| !request.listed || !files.is_empty())
                .cloned(),
            lines,
            files,
            mode_changes,
            split_index,
            allowed,
        })
    }

    pub(super) fn has_test(&self) -> bool {
        self.test.is_some()
    }

    pub fn is_empty(&self) -> bool {
        self.files.is_empty()
    }

    pub fn has_guard_activity(&self, view: &View) -> bool {
        blocked::has_activity(view, self.since)
    }

    pub fn nothing(&self) -> String {
        say("report-nothing", &[("base", &self.base)])
    }
}

/// Git paths already use slashes. Never rewrite a literal backslash,
/// leading space, or trailing space as part of checking the scope.
fn git_relative<'a>(root: &str, file: &'a str) -> Option<&'a str> {
    if root.is_empty() {
        Some(file)
    } else {
        file.strip_prefix(root)?.strip_prefix('/')
    }
}

fn in_map<'a>(root: &str, file: &'a str) -> &'a str {
    git_relative(root, file).unwrap_or(file)
}

/// An allowed path as Git writes it: inside the project, no parent components.
fn allowed(path: &Path, root: &str) -> Result<String, String> {
    if path.as_os_str().is_empty() || path.to_str().is_none_or(|s| s.trim().is_empty()) {
        return Err(say("report-allow-outside", &[("path", &path.display())]));
    }
    let parts = path
        .components()
        .filter(|c| *c != Component::CurDir)
        .map(|c| match c {
            Component::Normal(name) => name.to_str(),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| say("report-allow-outside", &[("path", &path.display())]))?;
    let relative = parts.join("/");
    Ok(if root.is_empty() {
        relative
    } else if relative.is_empty() {
        root.to_owned()
    } else {
        format!("{root}/{relative}")
    })
}

/// Runs the person's own test command as their terminal would. What it prints goes to standard error.
fn run(test: &str, ws: &Workspace) -> Result<Value, String> {
    eprintln!("{}", say("report-testing", &[("command", &test)]));
    let started = Instant::now();
    #[cfg(windows)]
    let mut command = {
        use std::os::windows::process::CommandExt;
        let mut command = Command::new("cmd");
        command
            .args(["/D", "/S", "/C"])
            .raw_arg(format!("\"{test}\""));
        command
    };
    #[cfg(not(windows))]
    let mut command = {
        let mut command = Command::new("sh");
        command.args(["-c", test]);
        command
    };
    let status = command
        .current_dir(&ws.source)
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .status()
        .map_err(|e| say("report-test-not-started", &[("problem", &e)]))?;
    Ok(json!({
        "command": test, "passed": status.success(), "code": status.code(),
        "seconds": (started.elapsed().as_secs_f64() * 10.0).round() / 10.0,
    }))
}

/// Whether the change stayed inside what was allowed.
fn scope(
    change: &Change,
    view: &View,
    selection: &Result<Option<Selection>, String>,
    prefix: &str,
) -> Value {
    let judge = |inside: &dyn Fn(&str) -> bool| {
        let out: Vec<_> = change
            .files
            .keys()
            .filter(|f| !inside(f))
            .cloned()
            .collect();
        let setup = out.iter().any(|f| {
            f.strip_prefix(prefix)
                .is_some_and(|name| crate::setup::FILES.contains(&name))
                && change.files[f] == "new"
        });
        json!({"state": if out.is_empty() { "in" } else { "out" }, "out": out, "setup": setup})
    };
    if !change.allowed.is_empty() {
        return judge(&|file| {
            change.allowed.iter().any(|a| {
                a.is_empty()
                    || file == a
                    || file
                        .strip_prefix(a.as_str())
                        .is_some_and(|rest| rest.starts_with('/'))
            })
        });
    }
    match selection {
        Ok(Some(selection)) => judge(&|file| {
            // An agent that rewrites its own rules is worth knowing about, so only what setup left is taken as known.
            let Some(local) = file.strip_prefix(prefix) else {
                return false;
            };
            selection.covers(local, || {
                let path = view.ws.repo.join(file);
                if change.mode_changes.contains(file)
                    || change.split_index.contains(file)
                    || (change.files[file] == "new"
                        && std::fs::symlink_metadata(&path).is_ok_and(|m| git::executable(&m)))
                {
                    return None;
                }
                crate::setup::read_managed(&path)
                    .ok()
                    .flatten()
                    .map(String::into_bytes)
            })
        }),
        Ok(None) => json!({"state": "none"}),
        Err(_) => json!({"state": "stale"}),
    }
}

/// The report, for the page (`report`).
pub fn write(
    change: &Change,
    view: &crate::quick::View,
    project: &str,
    index: Option<&Index>,
    below: &Below,
    requested: &Workspace,
    project_ws: &Workspace,
) -> Result<Value, String> {
    let (doc, code) = (view.doc, view.ws);
    let root = root_of(code);
    let mut touched: Vec<Function> = Vec::new();
    let mut files = Vec::new();
    let mut steps = BTreeSet::new();
    for (file, state) in &change.files {
        let ranges = &change.lines[file];
        let all = match index {
            Some(index) if ranges != &[changes::FILE_ONLY] => index.functions_in(file)?,
            _ => Vec::new(),
        };
        let mut seen = BTreeSet::new();
        let functions: Vec<_> = changes::innermost(&all, ranges)
            .0
            .into_iter()
            .filter(|f| seen.insert((&f.key, f.line)))
            .cloned()
            .collect();
        let mut on: Vec<String> = Vec::new();
        for step in functions
            .iter()
            .flat_map(|f| below.steps(f))
            .chain(below.whole(file))
        {
            if !on.contains(&step) {
                on.push(step);
            }
        }
        let near = if on.is_empty() {
            below.near(file)
        } else {
            Vec::new()
        };
        steps.extend(on.iter().cloned());
        files.push(json!({
            "file": in_map(&root, file), "state": state, "steps": on, "near": near,
            "functions": functions.iter().take(20).map(|f| json!({"name": f.name, "line": f.line})).collect::<Vec<_>>(),
        }));
        touched.extend(functions);
    }
    // Changed code before settings and documents, which the map says less about.
    files.sort_by_key(|f| f["functions"].as_array().is_none_or(Vec::is_empty));
    let affected = match index {
        Some(index) => affected(&touched, index, below, &root)?,
        None => Vec::new(),
    };
    // The scope verdict, pending files and receipts must describe the same saved limit.
    let guard_view = View {
        ws: project_ws,
        ..*view
    };
    let prefix = crate::guard::project_prefix(&code.repo, &project_ws.repo)?;
    let selection = Selection::load(&guard_view);
    let mut scope = scope(change, view, &selection, &prefix);
    let selection_warning = selection.as_ref().err();
    let selection = selection.as_ref().ok().and_then(Option::as_ref);
    if let Some(out) = scope["out"].as_array_mut() {
        for file in out {
            *file = in_map(&root, file.as_str().unwrap_or_default()).into();
        }
    }
    // Shortest first: a page by its address is easier to try than a call deep in an API.
    let mut routes = routes(change, &touched, view)?;
    routes.sort_by_key(|r| (r.len(), r.clone()));
    routes.dedup();
    let audit = blocked::Snapshot::read(&guard_view, selection, change.since, false);
    // Attribute the changed lines, links and scope to the bytes that were
    // present before a command can reformat, restore or reorder the files.
    // The requested folder can differ from the root named by the map.
    let test = if let Some(command) = &change.test {
        if let Some(index) = index {
            index.ensure_fresh()?;
        }
        Some(run(command, requested)?)
    } else {
        None
    };
    let failed = test.as_ref().is_some_and(|t| t["passed"] != true);
    let verdict =
        if audit.incomplete() || failed || scope["state"] == "out" || scope["state"] == "stale" {
            "stop"
        } else if !change.is_empty()
            && scope["state"] == "in"
            && !audit.has_undated_grants()
            && test.is_some()
            && change.split_index.is_empty()
        {
            "ok"
        } else {
            "look"
        };
    let mut report = json!({
        "verdict": verdict, "base": change.base, "count": change.files.len(), "steps": steps,
        "files": files.into_iter().take(FILES).collect::<Vec<_>>(),
        "affected": affected, "read": index.is_some(), "scope": scope, "test": test,
        "routes": routes.into_iter().take(12).collect::<Vec<_>>(),
    });
    let local_root = root_of(project_ws);
    audit.include(&mut report, |file| in_map(&local_root, file).to_owned());
    if let Some(problem) = selection_warning {
        report["auditWarning"] = problem.as_str().into();
    }
    if !change.split_index.is_empty() {
        report["splitIndex"] = json!(change
            .split_index
            .iter()
            .map(|f| in_map(&root, f))
            .collect::<Vec<_>>());
    }
    report["brief"] = told(&report, project, doc).into();
    Ok(report)
}

/// The functions that call what changed, directly or one call further back, and were not changed themselves.
fn affected(
    touched: &[Function],
    index: &Index,
    below: &Below,
    root: &str,
) -> Result<Vec<Value>, String> {
    let defs = index.definitions()?;
    let by_key: HashMap<&str, &Function> = defs.iter().map(|f| (f.key.as_str(), f)).collect();
    let mut callers: HashMap<String, Vec<String>> = HashMap::new();
    for (from, to) in index.call_pairs()? {
        callers.entry(to).or_default().push(from);
    }
    let mut seen: BTreeSet<String> = touched.iter().map(|f| f.key.clone()).collect();
    let mut edge: Vec<(String, String)> = touched
        .iter()
        .map(|f| (f.key.clone(), f.name.clone()))
        .collect();
    let mut out = Vec::new();
    for far in 1..=FAR {
        let mut next = Vec::new();
        for (key, via) in edge {
            for caller in callers.get(&key).into_iter().flatten() {
                let Some(f) = by_key.get(caller.as_str()) else {
                    continue;
                };
                if !seen.insert(caller.clone()) {
                    continue;
                }
                next.push((caller.clone(), f.name.clone()));
                out.push(json!({
                    "name": f.name, "file": in_map(root, &f.file), "line": f.line, "uses": via,
                    "steps": below.steps(f), "far": far,
                }));
            }
        }
        edge = next;
    }
    // What is on the map first, the direct callers before the ones behind them.
    out.sort_by_key(|f| {
        (
            f["far"].as_u64(),
            f["steps"].as_array().is_none_or(Vec::is_empty),
        )
    });
    out.truncate(AFFECTED);
    Ok(out)
}

/// The addresses whose code was changed.
fn routes(
    change: &Change,
    touched: &[Function],
    view: &crate::quick::View,
) -> Result<Vec<String>, String> {
    let guide = guide::for_map(view.doc, view.ws, view.path, view.bytes)?;
    let mut out = Vec::new();
    for r in guide["groups"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|g| g["routes"].as_array().into_iter().flatten())
    {
        let (Some(file), Some(line), Some(path)) =
            (r["file"].as_str(), r["line"].as_u64(), r["path"].as_str())
        else {
            continue;
        };
        // A route is declared at its handler, or in the lines (decorators) just above it.
        let handler = touched
            .iter()
            .filter(|f| f.file == file)
            .any(|f| (f.line.saturating_sub(4)..=f.end_line.max(f.line)).contains(&line));
        let changed = change
            .lines
            .get(file)
            .is_some_and(|l| l.iter().any(|&(a, b)| a <= line && line <= b));
        if handler || changed {
            let method = r["method"].as_str().unwrap_or_default();
            out.push(format!("{method} {path}").trim().to_owned());
        }
    }
    Ok(out)
}

/// The report in plain words: what the command line says and the page's button copies.
pub fn told(report: &Value, project: &str, doc: &MapDocument) -> String {
    use crate::quick::clean;
    // Keep machine-readable paths intact. Each input field occupies one
    // line in the copyable summary, even when a Git name contains controls.
    fn list(v: &Value) -> &[Value] {
        v.as_array().map(Vec::as_slice).unwrap_or_default()
    }
    let text = |v: &Value| clean(v.as_str().unwrap_or_default());
    let names = |v: &Value| {
        list(v)
            .iter()
            .filter_map(Value::as_str)
            .map(|id| clean(&super::step_name(doc, id)))
            .collect::<Vec<_>>()
            .join(&say("list-sep", &[]))
    };
    let mut lines = vec![say(
        "report-title",
        &[
            ("project", &clean(project)),
            ("base", &text(&report["base"])),
        ],
    )];
    lines.push(say(
        &format!(
            "viewer-report-{}",
            report["verdict"].as_str().unwrap_or("look")
        ),
        &[],
    ));
    let mut section = |id: &str, rows: Vec<String>, total: usize| {
        lines.push(format!("\n{}", say(id, &[])));
        let more = total.max(rows.len()).saturating_sub(SAID);
        lines.extend(rows.into_iter().take(SAID).map(|r| format!("  {r}")));
        if more > 0 {
            lines.push(format!(
                "  {}",
                say("oneshot-problems-more", &[("count", &more)])
            ));
        }
    };
    let mut rows: Vec<String> = list(&report["files"])
        .iter()
        .take(SAID)
        .map(|f| {
            let state = say(&format!("viewer-report-file-{}", text(&f["state"])), &[]);
            let functions: Vec<_> = list(&f["functions"])
                .iter()
                .take(4)
                .map(|g| text(&g["name"]))
                .collect();
            [
                format!("{state}  {}", text(&f["file"])),
                functions.join(", "),
                names(&f["steps"]),
            ]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("  · ")
        })
        .collect();
    if rows.is_empty() {
        rows.push(say("viewer-report-no-change", &[]));
    }
    section(
        "viewer-report-what",
        rows,
        report["count"].as_u64().unwrap_or_default() as usize,
    );
    let out = list(&report["scope"]["out"]);
    let state = text(&report["scope"]["state"]);
    let count: &dyn std::fmt::Display = if state == "out" {
        &out.len()
    } else {
        &report["count"]
    };
    let mut scope = vec![say(
        &format!("viewer-report-scope-{state}"),
        &[("count", count)],
    )];
    if report["scope"]["setup"] == true {
        scope.insert(1, say("viewer-report-scope-setup", &[]));
    }
    if let Some(warning) = report["auditWarning"].as_str() {
        scope.insert(1, warning.to_owned());
    }
    let total = scope.len() + out.len();
    scope.extend(out.iter().take(SAID - scope.len()).map(text));
    section("viewer-report-scope", scope, total);
    let split = list(&report["splitIndex"]);
    if !split.is_empty() {
        section(
            "viewer-report-split-index",
            split.iter().take(SAID).map(text).collect(),
            split.len(),
        );
    }
    for (title, rows, count) in crate::blocked::told(&report["blocked"], SAID) {
        section(title, rows, count);
    }
    let widened = list(&report["widened"]);
    if !widened.is_empty() {
        let rows = widened
            .iter()
            .take(SAID)
            .map(|row| {
                format!(
                    "{}  · {}",
                    text(&row["file"]),
                    row["detail"].as_str().unwrap_or_default()
                )
            })
            .collect();
        section(
            "viewer-widened-title",
            rows,
            report["widenedCount"].as_u64().unwrap_or_default() as usize,
        );
    }
    section("viewer-report-test", vec![tested(&report["test"])], 0);
    let all_affected = list(&report["affected"]);
    let affected: Vec<_> = all_affected
        .iter()
        .take(SAID)
        .map(|f| {
            let step = names(&f["steps"]);
            let uses = say("viewer-report-uses", &[("name", &text(&f["uses"]))]);
            let place = format!(
                "{}  {}:{}  · {uses}",
                text(&f["name"]),
                text(&f["file"]),
                f["line"]
            );
            if step.is_empty() {
                place
            } else {
                format!("{place}  · {step}")
            }
        })
        .collect();
    section(
        "viewer-report-affects",
        match (report["read"] == true, affected.is_empty()) {
            (false, _) => vec![say("viewer-report-unread", &[])],
            (true, true) => vec![say("viewer-report-affects-none", &[])],
            _ => affected,
        },
        all_affected.len(),
    );
    let mut tries: Vec<String> = list(&report["routes"]).iter().map(text).collect();
    if tries.is_empty() {
        tries.push(say("viewer-report-try-none", &[]));
    } else {
        tries.insert(0, say("viewer-report-try-routes", &[]));
    }
    section("viewer-report-try", tries, 0);
    lines.push(format!("\n{}", say("viewer-report-static", &[])));
    lines.join("\n")
}

pub fn tested(test: &Value) -> String {
    if test.is_null() {
        return say("viewer-report-test-none", &[]);
    }
    let command = crate::quick::clean(test["command"].as_str().unwrap_or_default());
    if test["passed"] == true {
        say(
            "viewer-report-test-ok",
            &[
                ("command", &command),
                ("seconds", &test["seconds"].to_string()),
            ],
        )
    } else {
        let code = test["code"]
            .as_i64()
            .map_or("?".to_owned(), |c| c.to_string());
        say(
            "viewer-report-test-bad",
            &[("command", &command), ("code", &code)],
        )
    }
}

/// Whether `--strict` ends with an error.
pub fn refused(report: &Value) -> bool {
    report["verdict"] == "stop"
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_allow_argument_cannot_silently_mean_the_whole_project() {
        for blank in ["", " ", "  "] {
            assert!(allowed(Path::new(blank), "").is_err(), "{blank:?}");
            assert!(allowed(Path::new(blank), "nested").is_err(), "{blank:?}");
        }
        assert_eq!(allowed(Path::new("."), "").unwrap(), "");
        assert_eq!(allowed(Path::new("."), "nested").unwrap(), "nested");
    }

    #[test]
    fn allow_entries_preserve_the_literal_name_in_git() {
        assert_eq!(allowed(Path::new(" lead.py"), "").unwrap(), " lead.py");
        assert_eq!(
            allowed(Path::new(" lead.py"), "pkg").unwrap(),
            "pkg/ lead.py"
        );
        #[cfg(unix)]
        assert_eq!(allowed(Path::new(r"a\b.py"), "").unwrap(), r"a\b.py");
    }

    #[test]
    fn git_names_are_filtered_by_exact_directory_boundaries() {
        assert_eq!(git_relative("src", "src/a.py"), Some("a.py"));
        assert_eq!(git_relative("src", "src2/a.py"), None);
        assert_eq!(git_relative("src", r"src\file.py"), None);
        assert_eq!(in_map("src", r"src/a\b.py"), r"a\b.py");
    }

    #[test]
    fn an_allowed_path_is_inside_the_project() {
        assert_eq!(allowed(Path::new("./src/pay/"), "").unwrap(), "src/pay");
        assert_eq!(
            allowed(Path::new("src/pay.py"), "shop").unwrap(),
            "shop/src/pay.py"
        );
        assert!(allowed(Path::new("../other"), "").is_err());
        assert!(allowed(Path::new("/etc"), "").is_err());
    }
}
