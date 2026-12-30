//! Putting a new project together from the repo group's modules, as the window works with it: making the new project,
//! adding a step of a group repository to it (with the commit it came from), saying how each is used, and the
//! assembly order, worked out in the background (each source's code is read to find what a module takes along).
use crate::wake::Wake;
use archmap_infra::i18n::say;
use archmap_infra::{
    Workspace,
    assembly::{license, order, plan, take},
    facts::Index,
    map_code::{Owners, root_of},
    map_edit,
    repo_group::file::map_of,
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::{Path, PathBuf},
    sync::{Arc, mpsc},
    time::{Duration, Instant},
};

/// How often the source repositories are looked at while a new project is being put together.
const SOURCES_EVERY: Duration = Duration::from_secs(5);

/// A source repository as it was when the order was written: its commit and the files already changed, so only what
/// changes afterwards is reported.
#[derive(Clone)]
struct Baseline {
    dir: PathBuf,
    head: String,
    dirty: BTreeMap<String, String>,
}

impl Baseline {
    fn read(dir: &Path) -> Result<Self, String> {
        let head = archmap_infra::git::text(dir, &["rev-parse", "--revs-only", "HEAD"])?;
        let dirty = archmap_infra::changes::working_digests(dir, &head)?;
        Ok(Self {
            dir: dir.to_owned(),
            head,
            dirty,
        })
    }

    fn changed(&self) -> Result<BTreeSet<String>, String> {
        let current = Self::read(&self.dir)?;
        let mut files: BTreeSet<_> = self
            .dirty
            .keys()
            .chain(current.dirty.keys())
            .filter(|p| current.dirty.get(*p) != self.dirty.get(*p))
            .cloned()
            .collect();
        if current.head != self.head {
            let args = if self.head.is_empty() {
                vec!["ls-tree", "-r", "-z", "--name-only", &current.head]
            } else {
                vec![
                    "diff",
                    "--ignore-submodules=none",
                    "--no-ext-diff",
                    "--no-renames",
                    "--name-only",
                    "-z",
                    &self.head,
                    &current.head,
                    "--",
                ]
            };
            let raw = archmap_infra::git::run(&self.dir, &args)?;
            files.extend(
                std::str::from_utf8(&raw)
                    .map_err(|e| e.to_string())?
                    .split_terminator('\0')
                    .map(str::to_owned),
            );
        }
        Ok(files)
    }
}

/// What a written order hands back: its text, the files it covers in the new project, and the sources as they were.
struct Written {
    target: PathBuf,
    revision: String,
    text: String,
    files: Vec<String>,
    sources: BTreeMap<String, Baseline>,
}

/// One successful edit. The revision binds the contents to their map path.
pub struct MapChange {
    map: PathBuf,
    saved: Vec<u8>,
    expected: String,
}

/// Keep the original bytes only when this exact version was edited.
fn change_map(
    path: &Path,
    change: impl FnOnce(&mut Value) -> Result<(), String>,
) -> Result<Option<MapChange>, String> {
    let map = path.canonicalize().map_err(|e| e.to_string())?;
    let saved = std::fs::read(&map).map_err(|e| say("asm-new-project-s-map", &[("e", &e)]))?;
    let before = map_edit::revision(&map, &saved)?;
    let expected = map_edit::mutate(&map, None, Some(&before), change, |_| Ok(()))?;
    Ok((before != expected).then_some(MapChange {
        map,
        saved,
        expected,
    }))
}

/// Makes a new project in a folder: Git if it has none, and a map with no steps yet that will hold the plan.
pub fn new_project(folder: &Path, name: &str) -> Result<PathBuf, String> {
    std::fs::create_dir_all(folder).map_err(|e| say("asm-new-project-s-folder", &[("e", &e)]))?;
    let folder = archmap_infra::activity::resolved(folder)?;
    let map = map_edit::new_project_map(&folder)?;
    if !folder
        .join(".git")
        .try_exists()
        .map_err(|e| e.to_string())?
    {
        archmap_infra::git::run(&folder, &["init", "-q"])?;
    }
    let name = if name.trim().is_empty() {
        folder.file_name().map_or(say("asm-new-project", &[]), |n| {
            n.to_string_lossy().into_owned()
        })
    } else {
        name.trim().to_owned()
    };
    let doc = json!({
        "schema": 2, "project": name, "root": ".",
        "summary": say("asm-new-project-put-together", &[]),
        "sources": [], "stages": [], "modules": [], "history": [],
    });
    map_edit::create_at(
        &map,
        &serde_json::to_vec_pretty(&doc).map_err(|e| e.to_string())?,
    )?;
    Ok(map)
}

/// Adds a step of a source repository to the new project's map, under stage A unless another is named.
pub fn add_step(
    target: &Path,
    source: &str,
    source_dir: &Path,
    url: Option<String>,
    step: &str,
    stage: Option<&str>,
    settings: &Path,
) -> Result<(String, Option<MapChange>), String> {
    let source_map = map_of(source_dir, settings)
        .ok_or_else(|| say("asm-has-no-map-yet", &[("source", &source)]))?;
    let raw = std::fs::read(&source_map).map_err(|e| e.to_string())?;
    let doc: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let node = doc["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
        .find(|n| n["id"] == step)
        .ok_or_else(|| say("asm-s-map-has-no", &[("source", &source), ("step", &step)]))?
        .clone();
    let commit = archmap_infra::git::text(source_dir, &["rev-parse", "HEAD"]).unwrap_or_default();
    let mut id = String::new();
    let edit = change_map(target, |map| {
        id = plan::add_step(
            map,
            &plan::Source {
                name: source.to_owned(),
                url,
            },
            &commit,
            &node,
            stage.unwrap_or("A"),
        )?;
        Ok(())
    })?;
    Ok((id, edit))
}

pub fn set_plan(
    target: &Path,
    step: &str,
    how: &str,
    add: &str,
    remove: &str,
    drop: &[String],
) -> Result<Option<MapChange>, String> {
    change_map(target, |map| {
        plan::set_plan(map, step, how, add, remove, drop)
    })
}

/// The new project's map before each change made while putting it together (adding a step, saying how it is used),
/// so each can be undone and redone. Kept while the program runs.
#[derive(Default)]
pub struct History {
    undo: Vec<(MapChange, String)>,
    redo: Vec<(MapChange, String)>,
}

impl History {
    pub fn record(&mut self, edit: Option<MapChange>, label: String) {
        if let Some(edit) = edit {
            self.undo.push((edit, label));
            self.redo.clear();
        }
    }

    fn step(
        from: &mut Vec<(MapChange, String)>,
        to: &mut Vec<(MapChange, String)>,
        target: Option<&Path>,
    ) -> Result<String, String> {
        let (edit, _) = from.last().ok_or(say("asm-there-s-no-assembly", &[]))?;
        if let Some(target) = target
            && target.canonicalize().as_ref().ok() != Some(&edit.map)
        {
            return Err(say("map-edit-map-was-switched-or", &[]));
        }
        let expected = map_edit::revision(&edit.map, &edit.saved)?;
        let saved = map_edit::restore_snapshot(&edit.map, &edit.expected, &edit.saved)?;
        let (edit, label) = from.pop().expect("entry checked above");
        to.push((
            MapChange {
                map: edit.map,
                saved,
                expected,
            },
            label.clone(),
        ));
        Ok(label)
    }

    pub fn undo(&mut self, target: Option<&Path>) -> Result<String, String> {
        Self::step(&mut self.undo, &mut self.redo, target)
    }

    pub fn redo(&mut self, target: Option<&Path>) -> Result<String, String> {
        Self::step(&mut self.redo, &mut self.undo, target)
    }

    fn can(&self, revision: &str) -> (bool, bool) {
        (
            self.undo
                .last()
                .is_some_and(|(edit, _)| edit.expected == revision),
            self.redo
                .last()
                .is_some_and(|(edit, _)| edit.expected == revision),
        )
    }
}

/// The language a file is written in, by its extension, as people name it.
fn language_of(file: &str) -> Option<&'static str> {
    let ext = Path::new(file).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "py" => "Python",
        "rs" => "Rust",
        "c" | "h" => "C",
        "cpp" | "cc" | "cxx" | "hpp" | "hh" => "C++",
        "cs" => "C#",
        "ts" | "tsx" => "TypeScript",
        "js" | "jsx" | "mjs" => "JavaScript",
        "go" => "Go",
        "java" => "Java",
        "kt" => "Kotlin",
        "swift" => "Swift",
        _ => return None,
    })
}

/// What a step just added may collide with in the new project, said before any order is written: files another planned
/// step brings too (by their code locations), and a language the new project's other steps are not written in.
pub fn warnings(target: &Path, id: &str) -> Value {
    let Some(map) = std::fs::read(target)
        .ok()
        .and_then(|t| serde_json::from_slice::<Value>(&t).ok())
    else {
        return json!({});
    };
    let files_of = |node: &Value| -> BTreeSet<String> {
        node["code"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(|a| {
                archmap_core::anchor_text::split_anchor(a)
                    .0
                    .replace('\\', "/")
            })
            .filter(|f| !f.is_empty())
            .collect()
    };
    let planned: Vec<&Value> = map["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
        .collect();
    let Some(mine) = planned.iter().find(|n| n["id"] == id) else {
        return json!({});
    };
    let my_files = files_of(mine);
    let mut conflicts = Vec::new();
    let mut theirs: BTreeSet<&'static str> = BTreeSet::new();
    for other in planned.iter().filter(|n| n["id"] != id) {
        let files = files_of(other);
        for f in my_files.intersection(&files) {
            conflicts.push(json!({"file": f, "with": other["id"]}));
        }
        theirs.extend(files.iter().filter_map(|f| language_of(f)));
    }
    let ours: BTreeSet<&'static str> = my_files.iter().filter_map(|f| language_of(f)).collect();
    let language =
        (!ours.is_empty() && !theirs.is_empty() && ours.is_disjoint(&theirs)).then(|| {
            say(
                "asm-step-other-steps-in",
                &[
                    (
                        "iter",
                        &(ours
                            .iter()
                            .copied()
                            .collect::<Vec<_>>()
                            .join(&say("list-sep", &[]))),
                    ),
                    (
                        "iter2",
                        &(theirs
                            .iter()
                            .copied()
                            .collect::<Vec<_>>()
                            .join(&say("list-sep", &[]))),
                    ),
                ],
            )
        });
    json!({"conflicts": conflicts, "language": language})
}

/// How far the new project has come: its planned steps (those taken from other repositories), how many have landed
/// (every code location found in the new project: the file there, and the function named in it), and the first that
/// has not. Quick: reads the map and the named files only.
pub fn progress(target: &Path, history: &History) -> Result<Value, String> {
    let raw = std::fs::read(target).map_err(|e| e.to_string())?;
    let map: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let (undo, redo) = history.can(&map_edit::revision(target, &raw)?);
    let canonical = target.canonicalize().map_err(|e| e.to_string())?;
    let folder = Workspace::map_folder(&canonical)?;
    let root = map["root"].as_str().unwrap_or(".");
    let mut present = archmap_infra::check::assembly_anchors(folder, root);
    let mut steps = 0;
    let mut landed = 0;
    let mut next = Value::Null;
    for node in map["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
        .filter(|n| n.get("from").is_some())
    {
        steps += 1;
        let here = node["code"]
            .as_array()
            .is_some_and(|anchors| present(anchors));
        if here {
            landed += 1;
        } else if next.is_null() {
            next = node["id"].clone();
        }
    }
    Ok(json!({
        "project": map["project"], "steps": steps, "landed": landed, "next": next,
        "canUndo": undo, "canRedo": redo,
    }))
}

/// What taking a step along means, said for the window: files, lines, each function, the steps it needs, the libraries.
pub fn take_view(took: &take::Take) -> Value {
    let functions: Vec<Value> = took
        .functions
        .iter()
        .flat_map(|(file, list)| {
            list.iter().map(move |f| {
                json!({"file": file, "name": f.name, "line": f.line, "endLine": f.end_line})
            })
        })
        .collect();
    json!({
        "files": took.files(), "lines": took.lines(), "functions": functions,
        "needs": took.needs, "outside": took.outside.len(), "missing": took.missing,
    })
}

/// A step of the open project, from the code already read for it.
pub fn preview_open(
    doc: &archmap_core::MapDocument,
    root: &str,
    index: &Index,
    step: &str,
) -> Result<Value, String> {
    let owners = Owners::of_map(doc, root, index)?;
    Ok(take_view(&take::take(doc, root, index, &owners, step)?))
}

/// A step of another repository of the group: its code is read for it.
fn preview_in(dir: &Path, settings: &Path, step: &str) -> Result<Value, String> {
    let map_path = map_of(dir, settings).ok_or(say("asm-repository-has-no-map", &[]))?;
    let doc: archmap_core::MapDocument =
        serde_json::from_slice(&std::fs::read(&map_path).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
    let ws = Workspace::bind(&map_path, &doc, Some(dir))?;
    let index =
        Index::refresh(&Index::installed(), &ws).map_err(|e| crate::code_facts::plain(&e))?;
    index.warm()?;
    preview_open(&doc, &root_of(&ws), &index, step)
}

/// What a step would take along, worked out before it is added (or to choose functions to leave out); the last one
/// asked for, by key.
#[derive(Default)]
pub struct Previews {
    pending: Option<(String, mpsc::Receiver<Result<Value, String>>)>,
    pub view: Value,
}

impl Previews {
    pub fn ready(&mut self, key: String, made: Result<Value, String>) -> Value {
        self.pending = None;
        self.view = match made {
            Ok(mut v) => {
                v["key"] = key.into();
                v["state"] = "ready".into();
                v
            }
            Err(e) => json!({"key": key, "state": "failed", "problem": e}),
        };
        self.view.clone()
    }

    pub fn start(
        &mut self,
        key: String,
        dir: PathBuf,
        settings: PathBuf,
        step: String,
        wake: &Wake,
    ) -> Value {
        let (tx, rx) = mpsc::channel();
        let wake = wake.clone();
        std::thread::spawn(move || {
            let _ = tx.send(preview_in(&dir, &settings, &step));
            wake.now();
        });
        self.pending = Some((key.clone(), rx));
        self.view = json!({"key": key, "state": "reading"});
        self.view.clone()
    }

    pub fn poll(&mut self) {
        let Some((key, rx)) = &self.pending else {
            return;
        };
        let made = match rx.try_recv() {
            Ok(made) => made,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Err(say("asm-code-reading-thread-ended", &[])),
        };
        let key = key.clone();
        self.ready(key, made);
    }
}

/// The assembly order being written, or the last one; and, once written, whether its source repositories change.
#[derive(Default)]
pub struct Orders {
    pending: Option<mpsc::Receiver<Result<Written, String>>>,
    pub view: Value,
    /// The source repositories of the last order, as they were then. Nothing should change them while the new
    /// project is put together.
    watch: Arc<BTreeMap<String, Baseline>>,
    checking: Option<mpsc::Receiver<SourceScan>>,
    looked: Option<Instant>,
}

#[derive(Default)]
struct SourceScan {
    changed: Vec<Value>,
    unreadable: Vec<String>,
}

impl Orders {
    /// Works out the order in the background: each source's code is read once to find what its modules take along.
    pub fn start(
        &mut self,
        target: PathBuf,
        sources: BTreeMap<String, PathBuf>,
        settings: PathBuf,
        wake: &Wake,
    ) {
        let (tx, rx) = mpsc::channel();
        let wake = wake.clone();
        std::thread::spawn(move || {
            let _ = tx.send(write_order(&target, &sources, &settings));
            wake.now();
        });
        self.pending = Some(rx);
        // Results in flight belong to the old order even when the names match.
        self.watch = Arc::default();
        self.checking = None;
        self.looked = None;
        self.view = json!({"state": "writing"});
    }

    pub fn poll(&mut self) {
        let Some(rx) = &self.pending else { return };
        let done = match rx.try_recv() {
            Ok(done) => done,
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => {
                Err(say("asm-assembly-order-thread-ended", &[]))
            }
        };
        self.pending = None;
        self.view = match done.and_then(|written| {
            verify_order(&written.target, &written.revision)?;
            Ok(written)
        }) {
            Ok(written) => {
                self.watch = Arc::new(written.sources);
                self.looked = Some(Instant::now());
                json!({"state": "ready", "revision":written.revision, "text": written.text, "files": written.files, "sourcesChanged": []})
            }
            Err(e) => json!({"state": "failed", "problem": e}),
        };
    }

    /// How long until the source repositories are looked at again, while there are any to watch.
    pub fn next_check(&self) -> Option<Duration> {
        (!self.watch.is_empty() && self.checking.is_none()).then(|| {
            SOURCES_EVERY.saturating_sub(self.looked.map_or(SOURCES_EVERY, |t| t.elapsed()))
        })
    }

    /// Looks at the source repositories when it is time: files changed there since the order was written (new
    /// uncommitted changes, or commits made since) are said on the assembly view.
    pub fn check_sources(&mut self, wake: &Wake) {
        if let Some(rx) = &self.checking {
            let result = match rx.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => SourceScan {
                    unreadable: self.watch.keys().cloned().collect(),
                    ..Default::default()
                },
            };
            self.checking = None;
            self.looked = Some(Instant::now());
            self.view["sourcesChanged"] = Value::Array(result.changed);
            if result.unreadable.is_empty() {
                if let Some(view) = self.view.as_object_mut() {
                    view.remove("problem");
                }
            } else {
                self.view["problem"] = format!(
                    "{} · {}",
                    result.unreadable.join(", "),
                    say("drill-changes-incomplete", &[])
                )
                .into();
            }
        }
        if self.next_check() != Some(Duration::ZERO) {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let watch = self.watch.clone();
        let wake = wake.clone();
        std::thread::spawn(move || {
            let mut result = SourceScan::default();
            for (name, base) in watch.iter() {
                match base.changed() {
                    Ok(files) if files.is_empty() => {}
                    Ok(files) => result.changed.push(json!({"name": name, "files": files})),
                    Err(_) => result.unreadable.push(name.clone()),
                }
            }
            let _ = tx.send(result);
            wake.now();
        });
        self.checking = Some(rx);
    }
}

/// The map may have been edited or switched while a worker or window was
/// preparing a reply. The revision covers both its path and its exact bytes.
pub fn verify_order(path: &Path, revision: &str) -> Result<(), String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if map_edit::revision(path, &bytes)? != revision {
        return Err(say("map-edit-map-was-switched-or", &[]));
    }
    Ok(())
}

fn write_order(
    target: &Path,
    sources: &BTreeMap<String, PathBuf>,
    settings: &Path,
) -> Result<Written, String> {
    let raw = std::fs::read(target).map_err(|e| e.to_string())?;
    let revision = map_edit::revision(target, &raw)?;
    let map: Value = serde_json::from_slice(&raw).map_err(|e| e.to_string())?;
    let steps: Vec<Value> = map["stages"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
        .filter(|n| n.get("from").is_some())
        .cloned()
        .collect();
    if steps.is_empty() {
        return Err(say("asm-new-project-s-map-4", &[]));
    }
    // Each source read once: its map, its code index, who owns what, its license.
    struct Read {
        doc: archmap_core::MapDocument,
        root: String,
        index: Index,
        owners: Owners,
        license: Option<license::License>,
        dir: PathBuf,
        files: usize,
    }
    let mut read: BTreeMap<String, Read> = BTreeMap::new();
    let mut takes = Vec::new();
    let mut watched = BTreeMap::new();
    for step in &steps {
        let name = step["from"]["source"]
            .as_str()
            .unwrap_or_default()
            .to_owned();
        if !read.contains_key(&name) {
            let dir = sources
                .get(&name)
                .ok_or_else(|| say("asm-source-isn-t-in", &[("name", &name)]))?;
            // Capture the source before the map, code index and license
            // are read. Edits made while writing must not become the baseline.
            if dir.join(".git").try_exists().map_err(|e| e.to_string())? {
                watched.insert(name.clone(), Baseline::read(dir)?);
            }
            let map_path =
                map_of(dir, settings).ok_or_else(|| say("asm-has-no-map", &[("name", &name)]))?;
            let doc: archmap_core::MapDocument =
                serde_json::from_slice(&std::fs::read(&map_path).map_err(|e| e.to_string())?)
                    .map_err(|e| e.to_string())?;
            let ws = Workspace::bind(&map_path, &doc, Some(dir))?;
            let index = Index::refresh(&Index::installed(), &ws)
                .map_err(|e| crate::code_facts::plain(&e))?;
            index.warm()?;
            let root = root_of(&ws);
            let owners = Owners::of_map(&doc, &root, &index)?;
            let files = index
                .definitions()?
                .iter()
                .map(|f| f.file.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .len();
            read.insert(
                name.clone(),
                Read {
                    doc,
                    root,
                    index,
                    owners,
                    license: license::of_repo(dir),
                    dir: dir.clone(),
                    files,
                },
            );
        }
        let r = &read[&name];
        let from_step = step["from"]["step"].as_str().unwrap_or_default();
        let mut took = take::take(&r.doc, &r.root, &r.index, &r.owners, from_step)?;
        // Functions the person left out are not taken along (the order says to drop calls to them).
        let dropped: BTreeSet<&str> = step["plan"]["drop"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for (file, list) in took.functions.iter_mut() {
            list.retain(|f| !dropped.contains(format!("{file}:{}", f.name).as_str()));
        }
        took.functions.retain(|_, list| !list.is_empty());
        takes.push((name, took));
    }
    let modules: Vec<order::Module> = steps
        .iter()
        .zip(&takes)
        .map(|(step, (name, took))| order::Module {
            step,
            source_dir: read[name].dir.to_string_lossy().into_owned(),
            take: took,
            license: read[name].license.as_ref(),
        })
        .collect();
    let files: usize = read.values().map(|r| r.files).sum();
    let project = map["project"].as_str().unwrap_or("新项目");
    let folder = Workspace::map_folder(target)?.to_string_lossy();
    let check = format!("coevon --map \"{}\" check", target.display());
    let mut text = order::write(project, &folder, &modules, files, &check);
    // Two modules bringing the same file: settled before anything is copied.
    let mut by_file: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (step, (_, took)) in steps.iter().zip(&takes) {
        for file in took.functions.keys() {
            by_file
                .entry(file.as_str())
                .or_default()
                .push(step["id"].as_str().unwrap_or_default());
        }
    }
    let clashes: Vec<String> = by_file
        .iter()
        .filter(|(_, ids)| ids.len() > 1)
        .map(|(file, ids)| format!("{file}（{}）", ids.join("、")))
        .collect();
    if !clashes.is_empty() {
        text.push_str(&format!(
            "\n【同一个文件】{} 不止一个模块要带：先定改名、合并成一个还是只留一个，再动手。\n",
            clashes.join("；")
        ));
    }
    // The files the order covers, as they will be in the new project (the same places as in their source), so changes
    // outside them can be told apart.
    let covered: BTreeSet<String> = takes
        .iter()
        .flat_map(|(_, took)| took.functions.keys().cloned())
        .collect();
    for base in watched.values() {
        if !base.changed()?.is_empty() {
            return Err(say("check-source-changed", &[]));
        }
    }
    Ok(Written {
        target: target.to_owned(),
        revision,
        text,
        files: covered.into_iter().collect(),
        sources: watched,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use archmap_infra::git;

    #[test]
    fn a_redirected_docs_folder_never_creates_a_map_in_another_project() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("selected");
        let outside = temp.path().join("elsewhere");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&outside).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&outside, root.join("docs")).unwrap();
        #[cfg(windows)]
        assert!(
            std::process::Command::new("cmd.exe")
                .current_dir(temp.path())
                .args(["/d", "/c", "mklink", "/j", r"selected\docs", "elsewhere"])
                .output()
                .unwrap()
                .status
                .success()
        );
        assert!(new_project(&root, "new").is_err());
        assert!(!outside.join("arch-map.json").exists());
        assert!(!root.join(".git").exists());
    }

    #[test]
    fn a_project_with_a_regular_docs_folder_preserves_existing_contents() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("selected");
        std::fs::create_dir_all(dir.join("docs")).unwrap();
        std::fs::write(dir.join("docs/existing.txt"), "preserve").unwrap();
        let path = new_project(&dir, "one").unwrap();
        let original = std::fs::read(&path).unwrap();
        assert!(new_project(&dir, "two").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(
            std::fs::read_to_string(dir.join("docs/existing.txt")).unwrap(),
            "preserve"
        );
    }

    fn fixture() -> (tempfile::TempDir, Orders) {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let run = |args: &[&str]| git::run(dir, args).unwrap();
        run(&["init", "-qb", "main"]);
        run(&["config", "core.hooksPath", ".git/hooks"]);
        std::fs::write(dir.join("原件.txt"), "tracked").unwrap();
        run(&["add", "."]);
        run(&[
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-qm",
            "base",
        ]);
        std::fs::write(dir.join("原件.txt"), "draft").unwrap();
        std::fs::write(dir.join("not yet added.txt"), "draft").unwrap();
        let source = Baseline::read(dir).unwrap();
        let orders = Orders {
            watch: Arc::new(BTreeMap::from([("engine".to_owned(), source)])),
            view: json!({"state":"ready","sourcesChanged":[]}),
            ..Default::default()
        };
        (temp, orders)
    }

    fn check(orders: &mut Orders) -> Value {
        orders.looked = Some(Instant::now() - SOURCES_EVERY);
        let (_, rx, wake) = Wake::channel();
        orders.check_sources(&wake);
        assert!(orders.next_check().is_none());
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        orders.check_sources(&wake);
        assert!(orders.next_check().is_some());
        orders.view["sourcesChanged"].clone()
    }

    #[test]
    fn a_failed_source_does_not_hide_healthy_sources_and_recovers_on_retry() {
        let (temp, mut orders) = fixture();
        let mut missing = orders.watch["engine"].clone();
        missing.dir = temp.path().join("missing");
        Arc::make_mut(&mut orders.watch).insert("offline".into(), missing);
        std::fs::write(temp.path().join("worker.rs"), "new").unwrap();
        let expected = json!([{"name":"engine", "files":["worker.rs"]}]);
        assert_eq!(check(&mut orders), expected);
        assert!(orders.view["problem"].as_str().unwrap().contains("offline"));
        Arc::make_mut(&mut orders.watch).remove("offline");
        assert_eq!(check(&mut orders), expected);
        assert!(orders.view.get("problem").is_none());
    }

    #[test]
    fn an_order_completed_before_an_external_edit_cannot_be_published_after_it() {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("plan.json");
        std::fs::write(&target, b"{}").unwrap();
        let revision = map_edit::revision(&target, b"{}").unwrap();
        let (tx, rx) = mpsc::channel();
        tx.send(Ok(Written {
            target: target.clone(),
            revision,
            text: "old".into(),
            files: vec!["old.py".into()],
            sources: BTreeMap::new(),
        }))
        .unwrap();
        let mut orders = Orders {
            pending: Some(rx),
            ..Default::default()
        };
        std::fs::write(&target, b"[]").unwrap();
        orders.poll();
        assert_eq!(orders.view["state"], "failed");
        assert!(orders.view.get("files").is_none());
        assert!(orders.view.get("text").is_none());
    }

    #[test]
    fn a_new_order_discards_old_source_results_even_if_writing_fails() {
        let (temp, mut orders) = fixture();
        let (tx, rx) = mpsc::channel();
        orders.checking = Some(rx);
        tx.send(SourceScan {
            unreadable: vec!["old".into()],
            ..Default::default()
        })
        .unwrap();
        let (_, signals, wake) = Wake::channel();
        orders.start(
            temp.path().join("missing.json"),
            BTreeMap::new(),
            temp.path().into(),
            &wake,
        );
        signals.recv_timeout(Duration::from_secs(15)).unwrap();
        orders.poll();
        orders.check_sources(&wake);
        assert_eq!(orders.view["state"], "failed");
        assert!(orders.view.get("sourcesChanged").is_none());
        assert!(orders.next_check().is_none());
    }

    #[test]
    fn assembly_detects_further_edits_to_preexisting_drafts_and_restores() {
        let (temp, mut orders) = fixture();
        assert_eq!(check(&mut orders), json!([]));
        for file in ["原件.txt", "not yet added.txt"] {
            let path = temp.path().join(file);
            std::fs::write(&path, "other").unwrap();
            assert_eq!(
                check(&mut orders),
                json!([{"name":"engine","files":[file]}])
            );
            std::fs::write(&path, "draft").unwrap();
            assert_eq!(check(&mut orders), json!([]));
            std::fs::remove_file(&path).unwrap();
            assert_eq!(
                check(&mut orders),
                json!([{"name":"engine","files":[file]}])
            );
            std::fs::write(&path, "draft").unwrap();
        }
    }
}
