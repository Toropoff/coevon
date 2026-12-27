pub mod legacy;
pub mod maps;
pub mod recent;
mod settings;
use archmap_core::MapDocument;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(test)]
pub use settings::load_settings;
pub use settings::{load_project, update_settings};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub struct Project {
    pub requested_repo: Option<PathBuf>,
    pub revision: String,
    pub path: PathBuf,
    pub repo: PathBuf,
    pub source: PathBuf,
    pub key: PathBuf,
    pub doc: MapDocument,
    pub owners: Value,
    pub details: HashMap<String, Value>,
    pub map_file: String,
    pub map_owner: String,
    pub problems: Result<Vec<archmap_infra::check::Problem>, String>,
    roles: HashMap<String, String>,
    // Only needed for pending work with saved source locations.
    site_owners: std::sync::OnceLock<HashMap<String, Option<String>>>,
}

impl Project {
    pub fn roles(&self) -> &HashMap<String, String> {
        &self.roles
    }
    /// The readable name of a role. Unknown roles keep their id.
    pub fn role_name<'a>(&'a self, id: &'a str) -> &'a str {
        self.roles.get(id).map_or(id, String::as_str)
    }
    pub fn refresh_role_names(&mut self) {
        self.roles = Self::display_roles(&self.doc);
    }

    fn display_roles(doc: &MapDocument) -> HashMap<String, String> {
        let team = archmap_core::team::profile(doc, None).unwrap_or_default();
        team["roles"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|role| {
                let mut role = role.clone();
                archmap_infra::i18n::role_shown(&mut role);
                Some((
                    role["id"].as_str()?.to_owned(),
                    role["label"].as_str()?.to_owned(),
                ))
            })
            .collect()
    }
    #[cfg(test)]
    pub fn open(path: &Path) -> Result<Self, String> {
        Self::open_bound(path, None)
    }
    pub fn is_overview(&self) -> bool {
        self.doc
            .extra
            .get("overview")
            .is_some_and(|overview| overview["kind"] == "source_tree")
    }

    pub fn overview_folder(&self, id: &str, folder: &str) -> Result<PathBuf, String> {
        let invalid = || archmap_infra::i18n::say("lib-workspace-mismatch-source-folder", &[]);
        let listed = self.doc.nodes().any(|node| {
            node.id == id
                && node
                    .extra
                    .get("folders")
                    .and_then(Value::as_array)
                    .is_some_and(|folders| folders.iter().any(|entry| entry == folder))
        });
        if !self.is_overview()
            || !listed
            || folder.contains(['\\', ':'])
            || folder
                .split('/')
                .any(|part| matches!(part, "" | "." | ".."))
        {
            return Err(invalid());
        }
        // Use the actual binding, never an absolute path supplied by the map. Reject
        // junctions or symlinks resolving outside this scope or back to its root.
        let parent = self.source.canonicalize().map_err(|_| invalid())?;
        let child = parent.join(folder).canonicalize().map_err(|_| invalid())?;
        if child == parent || !child.starts_with(&parent) || !child.is_dir() {
            return Err(invalid());
        }
        Ok(archmap_infra::Workspace::for_source(&child)?.source)
    }

    /// Retain the original note while a source location is missing or
    /// split. The old identifier alone cannot authorize a different target.
    pub fn check_targets(&self, prefs: &Prefs, ids: &[String]) -> Result<(), String> {
        for id in ids {
            let Some(sites) = prefs.step_bindings.get(id) else {
                continue;
            };
            let owners = self.site_owners.get_or_init(|| {
                step_locations(&self.doc)
                    .into_iter()
                    .map(|(site, id)| (site.into_owned(), id.map(str::to_owned)))
                    .collect()
            });
            let matches = sites.iter().filter_map(|site| owners.get(site)?.as_deref());
            if unique_owner(matches) != Some(id.as_str()) {
                return Err(archmap_infra::i18n::say(
                    "hsession-uncertain-target",
                    &[("id", id)],
                ));
            }
        }
        Ok(())
    }

    pub fn check_orders(&self, prefs: &Prefs) -> Result<(), String> {
        for todo in prefs.todos.iter().filter(|t| t.checked) {
            self.check_targets(prefs, todo.pending_targets())?;
        }
        Ok(())
    }

    pub fn binding(&self) -> archmap_infra::Workspace {
        archmap_infra::Workspace {
            repo: self.repo.clone(),
            source: self.source.clone(),
        }
    }
    pub fn open_bound(path: &Path, repo_override: Option<&Path>) -> Result<Self, String> {
        let path = path.canonicalize().map_err(|e| e.to_string())?;
        let bytes = fs::read(&path).map_err(|e| e.to_string())?;
        let raw: Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
        let doc = MapDocument::deserialize(&raw).map_err(|e| e.to_string())?;
        let mut details = HashMap::new();
        for item in raw["stages"]
            .as_array()
            .into_iter()
            .flatten()
            .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
            .chain(raw["modules"].as_array().into_iter().flatten())
        {
            if let Some(id) = item["id"].as_str() {
                details.insert(id.to_owned(), item.clone());
            }
        }
        let ws = archmap_infra::Workspace::bind(&path, &doc, repo_override)?;
        let key = ws
            .state_scope(&path, &doc, repo_override.is_some())
            .map_or_else(|| path.clone(), |scope| path.join(scope));
        let repo = ws.repo;
        let root = ws.source;
        let ids = details.keys().cloned().collect::<Vec<_>>();
        let ownership = archmap_core::team::Ownership::from_map(&doc)?;
        let owners = ownership.owners(&doc, &repo, &root, &ids);
        let real_repo = repo.canonicalize().map_err(|e| e.to_string())?;
        let local_map = path
            .strip_prefix(&real_repo)
            .ok()
            .map(|rel| rel.to_string_lossy().replace('\\', "/"));
        let map_owner = ownership
            .owner(local_map.as_deref().unwrap_or("docs/arch-map.json"))
            .to_owned();
        let map_file = local_map.unwrap_or_else(|| archmap_infra::worktree::EXTERNAL_MAP.into());
        let problems = archmap_infra::check::problems(&doc, &repo, &root);
        let revision = archmap_infra::map_edit::revision(&path, &bytes)?;
        if bytes != fs::read(&path).map_err(|e| e.to_string())? {
            return Err("读取期间地图已修改".into());
        }
        let roles = Self::display_roles(&doc);
        Ok(Self {
            map_file,
            map_owner,
            problems,
            roles,
            requested_repo: repo_override.map(|_| repo.clone()),
            site_owners: Default::default(),
            revision,
            repo,
            source: root,
            key,
            owners,
            path,
            doc,
            details,
        })
    }
}

/// Where the settings are (one rule, shared with the command line and its MCP tools).
pub fn settings_path() -> PathBuf {
    archmap_infra::repo_group::file::settings_path()
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Todo {
    // Handwritten baskets may deliberately repeat the same steps and text.
    // Their ordinal in the current view is not a persistent identity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub map: Option<archmap_runtime::run_host::MapWork>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legacy_item: Option<legacy::Basket>,
    pub step: String,
    pub note: String,
    pub checked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proposal: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<BusinessItem>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BusinessItem {
    pub index: usize,
    pub item: archmap_core::business::BusinessWork,
    #[serde(default)]
    pub allowed_files: String,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum RowKey<'a> {
    Step(&'a str),
    Order(&'a str),
    Approval(&'a str, &'a Value),
    Map(archmap_runtime::run_host::MapKind),
    Work(Option<usize>, usize),
    Plan(usize, &'a str),
}

impl Todo {
    pub(crate) fn new_order_id() -> String {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let time = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        format!(
            "{time:x}-{:x}-{:x}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        )
    }

    fn row_key(&self) -> RowKey<'_> {
        if let Some(map) = &self.map {
            RowKey::Map(map.kind)
        } else if let Some(work) = &self.work {
            RowKey::Work(self.proposal, work.index)
        } else if let Some(basket) = &self.legacy_item {
            if let (Some(event), Some(change)) = (&basket.approval, &basket.difference) {
                RowKey::Approval(event, change)
            } else {
                RowKey::Order(self.order_id.as_deref().unwrap_or_default())
            }
        } else if let Some(index) = self.proposal {
            RowKey::Plan(index, &self.step)
        } else {
            RowKey::Step(&self.step)
        }
    }

    // Only ordinary step tasks have one entry per step. A basket or
    // proposal may deliberately refer to the same step more than once.
    fn ordinary(&self) -> bool {
        !self.step.is_empty()
            && self.map.is_none()
            && self.legacy_item.is_none()
            && self.proposal.is_none()
            && self.turn.is_none()
            && self.work.is_none()
    }

    /// Freehand orders are still pending. An approved difference, a plan,
    /// or a map job retains the identifiers in its original evidence.
    pub fn pending_targets(&self) -> &[String] {
        if self.ordinary() {
            std::slice::from_ref(&self.step)
        } else if let Some(item) = &self.legacy_item
            && item.difference.is_none()
            && item.approval.is_none()
            && self.map.is_none()
            && self.proposal.is_none()
            && self.turn.is_none()
            && self.work.is_none()
        {
            &item.ids
        } else {
            &[]
        }
    }

    pub fn includes(&self, id: &str) -> bool {
        if let Some(map) = &self.map {
            return map.steps.iter().any(|step| step == id);
        }
        if let Some(w) = &self.work {
            return w.item.targets.iter().any(|s| s == id);
        }
        self.legacy_item
            .as_ref()
            .map_or_else(|| self.step == id, |b| b.ids.iter().any(|s| s == id))
    }
    /// A change note is kept in two places. Both go to the agent, so both must change.
    pub fn rewrite(&mut self, note: String) -> Result<(), String> {
        if let Some(item) = &mut self.legacy_item {
            if item.difference.is_some() {
                return Err("这是已批准的地图变更，不能改写。请重新提交提案。".into());
            }
            item.note.clone_from(&note);
        }
        self.note = note;
        Ok(())
    }
    pub fn targets(&self) -> Vec<String> {
        if let Some(map) = &self.map {
            return map.steps.clone();
        }
        if let Some(b) = &self.legacy_item {
            return b.ids.clone();
        }
        self.work
            .as_ref()
            .map_or_else(|| vec![self.step.clone()], |w| w.item.targets.clone())
    }
}
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Density {
    Tags,
    #[default]
    Standard,
    All,
}
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Prefs {
    pub view: Option<String>,
    pub selection: Vec<String>,
    pub details_open: Option<bool>,
    pub drawer_width: f32,
    pub density: Density,
    pub todos: Vec<Todo>,
    /// Locations for pending references. History and approved plans keep
    /// the identifiers of the map they were written against.
    #[serde(skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) step_bindings: std::collections::BTreeMap<String, Vec<String>>,
    pub collapsed: BTreeSet<String>,
    pub dark: bool,
    pub reduce_motion: bool,
    pub chat: crate::chat::Conversation,
    pub role_colors: bool,
    pub roles: std::collections::BTreeMap<String, crate::dispatch::RoleSetting>,
    /// What the last order copied for an agent covers, so changes can be told in or out of it.
    pub order_scope: Option<OrderScope>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// The files an order covers, what it was called, and when it was copied (seconds since 1970).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct OrderScope {
    pub files: Vec<String>,
    pub label: String,
    pub at: u64,
}
impl Default for Prefs {
    fn default() -> Self {
        Self {
            view: None,
            selection: vec![],
            details_open: None,
            drawer_width: 380.,
            density: Default::default(),
            todos: Vec::new(),
            step_bindings: Default::default(),
            collapsed: BTreeSet::new(),
            dark: false,
            reduce_motion: false,
            chat: Default::default(),
            role_colors: false,
            roles: Default::default(),
            order_scope: None,
            extra: Default::default(),
        }
    }
}

#[derive(Debug)]
pub(crate) struct PrefsConflict;
impl std::fmt::Display for PrefsConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&archmap_infra::i18n::say(
            "hsession-preferences-conflict",
            &[],
        ))
    }
}
impl std::error::Error for PrefsConflict {}

fn conflict() -> io::Error {
    io::Error::other(PrefsConflict)
}

fn merge_field<T: PartialEq + Clone>(disk: &mut T, base: &T, local: &T) -> io::Result<()> {
    if local != base && disk != local {
        if disk != base {
            return Err(conflict());
        }
        disk.clone_from(local);
    }
    Ok(())
}

/// Merge rows by identity. A concurrent deletion is safe
/// unless the other writer edited the deleted entry. Check reordering
/// only on the surviving original steps, so additions cannot mask it.
fn merge_steps<'a>(base: &'a [Todo], disk: &'a [Todo], local: &'a [Todo]) -> io::Result<Vec<Todo>> {
    fn index(items: &[Todo]) -> io::Result<HashMap<RowKey<'_>, &Todo>> {
        let by_key: HashMap<_, _> = items.iter().map(|i| (i.row_key(), i)).collect();
        if by_key.len() != items.len() {
            return Err(conflict());
        }
        Ok(by_key)
    }
    let (old, remote, mine) = (index(base)?, index(disk)?, index(local)?);
    for (id, original) in &old {
        match (remote.get(id), mine.get(id)) {
            (None, Some(other)) | (Some(other), None) if other != original => {
                return Err(conflict());
            }
            _ => {}
        }
    }
    let common = |items: &'a [Todo]| {
        items
            .iter()
            .filter(|t| {
                old.contains_key(&t.row_key())
                    && remote.contains_key(&t.row_key())
                    && mine.contains_key(&t.row_key())
            })
            .map(|t| t.row_key())
            .collect::<Vec<_>>()
    };
    let order = common(base);
    let local_order = common(local);
    let (first, second) = if local_order != order {
        let disk_order = common(disk);
        if disk_order != order && disk_order != local_order {
            return Err(conflict());
        }
        (local, disk)
    } else {
        (disk, local)
    };
    let survives = |t: &&Todo| {
        let id = t.row_key();
        !old.contains_key(&id) || (remote.contains_key(&id) && mine.contains_key(&id))
    };
    let first: Vec<_> = first.iter().filter(survives).collect();
    let mut second: Vec<_> = second.iter().filter(survives).collect();
    let positions: HashMap<_, _> = first
        .iter()
        .enumerate()
        .map(|(i, t)| (t.row_key(), i))
        .collect();
    // An agreed reorder of the original rows can be applied within each
    // uninterrupted run. Crossing a new insertion would change its position.
    let original = |t: &Todo| old.contains_key(&t.row_key());
    for run in second.chunk_by_mut(|a, b| original(a) == original(b)) {
        if run.len() > 1 && original(run[0]) {
            run.sort_unstable_by_key(|t| positions[&t.row_key()]);
        }
    }
    // Keep each window's additions in the gap it chose. Steps present in
    // both lists, including newly added ones, must agree at each boundary.
    let mut second = second.into_iter().peekable();
    let mut ordered = Vec::with_capacity(first.len());
    for item in first {
        let id = item.row_key();
        if remote.contains_key(&id) && mine.contains_key(&id) {
            while let Some(added) = second.next_if(|t| !positions.contains_key(&t.row_key())) {
                ordered.push(added);
            }
            if second.next().map(|t| t.row_key()) != Some(id) {
                return Err(conflict());
            }
        }
        ordered.push(item);
    }
    ordered.extend(second);
    let mut merged = Vec::with_capacity(ordered.len());
    for item in ordered {
        let id = item.row_key();
        let next = match (remote.get(&id), mine.get(&id)) {
            (Some(d), Some(l)) => merge_row(old.get(&id).copied(), d, l)?,
            _ => item.clone(),
        };
        merged.push(next);
    }
    Ok(merged)
}

// Checking a row and rewriting its contents are independent. Everything
// inside the order (including both copies of its note) must stay together.
fn merge_row(original: Option<&Todo>, disk: &Todo, local: &Todo) -> io::Result<Todo> {
    if disk == local || original == Some(local) {
        return Ok(disk.clone());
    }
    if original == Some(disk) {
        return Ok(local.clone());
    }
    let empty;
    let base = if let Some(old) = original {
        old
    } else if disk.ordinary() && local.ordinary() {
        empty = Todo {
            step: disk.step.clone(),
            checked: true,
            ..Todo::default()
        };
        &empty
    } else {
        return Err(conflict());
    };
    let mut before = base.clone();
    let mut mine = local.clone();
    let mut next = disk.clone();
    before.checked = disk.checked;
    mine.checked = disk.checked;
    merge_field(&mut next, &before, &mine)?;
    merge_field(&mut next.checked, &base.checked, &local.checked)?;
    Ok(next)
}

/// Chat history is append-only. Retain the old length instead of copying
/// every response and business plan for every draft keystroke.
#[derive(Default)]
pub(crate) struct SavedPrefs {
    pub state: Prefs,
    turns: usize,
    pub map_changed: bool,
}

pub(crate) struct SavedTodos {
    items: Vec<Todo>,
    bindings: BTreeMap<String, Vec<String>>,
}

/// Remember only sites owned by one step. Sharing a file must not move a
/// note to a neighbour when another, unambiguous location survives.
type Locations<'a> = HashMap<std::borrow::Cow<'a, str>, Option<&'a str>>;

fn step_locations(doc: &MapDocument) -> Locations<'_> {
    use std::borrow::Cow;
    let mut owners = Locations::new();
    let steps = doc.nodes().map(|n| (n.id.as_str(), &n.code, false));
    let modules = doc.modules.iter().map(|m| (m.id.as_str(), &m.code, true));
    for (id, code, module) in steps.chain(modules) {
        for site in code.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
            // Interfaces often share files with steps. Never move a reference
            // between the two kinds. Keep old step anchors byte-for-byte.
            let key = if module {
                Cow::Owned(format!("module\0{site}"))
            } else {
                Cow::Borrowed(site)
            };
            let owner = owners.entry(key).or_insert(Some(id));
            if *owner != Some(id) {
                *owner = None;
            }
        }
    }
    owners
}

fn unique_owner<'a>(mut matches: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    let next = matches.next()?;
    matches.all(|id| id == next).then_some(next)
}

impl Prefs {
    // Independent windows reading a pre-ID file must derive the same IDs.
    // Persist them with the next ordinary save, never on a read-only open.
    fn identify_orders(&mut self) {
        for (index, todo) in self.todos.iter_mut().enumerate() {
            if let RowKey::Order("") = todo.row_key() {
                use sha2::{Digest, Sha256};
                let digest = Sha256::digest(serde_json::json!([index, todo]).to_string());
                todo.order_id = Some(format!("legacy-{digest:x}"));
            }
        }
    }

    fn pending_ids(&self) -> impl Iterator<Item = &str> {
        self.todos
            .iter()
            .flat_map(Todo::pending_targets)
            .map(String::as_str)
            .chain(self.chat.steps.iter().map(String::as_str))
    }

    fn same_target_contents(&self, other: &Self, id: &str) -> bool {
        let todo = |t: &&Todo| t.pending_targets().iter().any(|target| target == id);
        self.todos
            .iter()
            .filter(todo)
            .eq(other.todos.iter().filter(todo))
            && ((!self
                .chat
                .steps
                .iter()
                .chain(&other.chat.steps)
                .any(|step| step == id))
                || same_prompt(&self.chat, &other.chat))
    }

    // A remove and a new selection can share a single deferred save.
    // Keep the old anchor only while another pending reference still owns it.
    pub(crate) fn begin_selection(&mut self, id: &str) {
        if self.step_bindings.contains_key(id) && !self.pending_ids().any(|pending| pending == id) {
            self.step_bindings.remove(id);
        }
    }

    pub(crate) fn remember_targets(&mut self, doc: &MapDocument) {
        // A save can concern another step, or just preferences. Retain
        // the last confirmed sites for an unresolved step, even when
        // the current map temporarily uses its ID for something else.
        let mut bindings = std::mem::take(&mut self.step_bindings);
        let mut added: HashSet<_> = self.pending_ids().collect();
        bindings.retain(|id, _| added.remove(id.as_str()));
        if !added.is_empty() {
            bindings.extend(Self::sites_for(step_locations(doc), &added));
        }
        self.step_bindings = bindings;
    }

    fn sites_for(owners: Locations<'_>, wanted: &HashSet<&str>) -> BTreeMap<String, Vec<String>> {
        let mut bindings = BTreeMap::<String, Vec<String>>::new();
        for (site, id) in owners {
            if let Some(id) = id
                && wanted.contains(id)
            {
                bindings
                    .entry(id.to_owned())
                    .or_default()
                    .push(site.into_owned());
            }
        }
        for sites in bindings.values_mut() {
            sites.sort_unstable();
        }
        bindings
    }

    /// Follow only unambiguous references. A new site on the same step
    /// also matters if a later revision retires its original location.
    pub(crate) fn follow_targets(&mut self, doc: &MapDocument) -> bool {
        if self.step_bindings.is_empty() {
            return false;
        }
        let owners = step_locations(doc);
        let mut resolved = HashMap::new();
        for (old, sites) in &self.step_bindings {
            let matches = sites
                .iter()
                .filter_map(|site| owners.get(site.as_str()).copied().flatten());
            if let Some(next) = unique_owner(matches) {
                resolved.insert(old.as_str(), next);
            }
        }
        if resolved.is_empty() {
            return false;
        }
        // A collision blocks every move into that destination. Those
        // entries keep their old IDs, so block moves into them in turn.
        // Independent moves and closed swaps can still proceed together.
        let mut incoming = HashMap::<&str, Vec<&str>>::new();
        for old in self.pending_ids().collect::<HashSet<_>>() {
            let next = resolved.get(old).copied().unwrap_or(old);
            incoming.entry(next).or_default().push(old);
        }
        let mut blocked: Vec<_> = incoming
            .values()
            .filter(|v| v.len() > 1)
            .flatten()
            .copied()
            .collect();
        while let Some(id) = blocked.pop() {
            if resolved.remove(id).is_some()
                && let Some(earlier) = incoming.remove(id)
            {
                blocked.extend(earlier);
            }
        }
        if resolved.is_empty() {
            return false;
        }
        let wanted = resolved.values().copied().collect();
        let mut bindings = Self::sites_for(owners, &wanted);
        for (old, sites) in &self.step_bindings {
            if !resolved.contains_key(old.as_str()) {
                bindings.insert(old.clone(), sites.clone());
            }
        }
        if self.step_bindings == bindings {
            return false;
        }
        let follow = |id: &mut String| {
            if let Some(&next) = resolved.get(id.as_str())
                && next != id
            {
                *id = next.to_owned();
                true
            } else {
                false
            }
        };
        for todo in &mut self.todos {
            if todo.pending_targets().is_empty() {
                continue;
            }
            if let Some(item) = &mut todo.legacy_item {
                let combined = todo.step != item.ids[0];
                let mut moved = false;
                for id in &mut item.ids {
                    moved |= follow(id);
                }
                if moved {
                    todo.step = if combined {
                        item.ids.join(&archmap_infra::i18n::say("list-sep", &[]))
                    } else {
                        item.ids[0].clone()
                    };
                }
            } else {
                follow(&mut todo.step);
            }
        }
        for id in &mut self.chat.steps {
            follow(id);
        }
        self.step_bindings = bindings;
        true
    }

    pub fn snapshot(&mut self) -> SavedPrefs {
        let history = std::mem::take(&mut self.chat.turns);
        let state = self.clone();
        self.chat.turns = history;
        SavedPrefs {
            state,
            turns: self.chat.turns.len(),
            map_changed: false,
        }
    }

    pub fn ensure_model(&mut self) {
        if self.chat.model.is_empty() {
            let provider = match self.chat.provider.as_str() {
                "" => "codex".to_owned(),
                other => other.to_owned(),
            };
            self.chat.select_provider(&provider);
        }
    }

    pub(crate) fn saved_todos(&self, local: &Self) -> io::Result<SavedTodos> {
        let chat: HashSet<_> = local.chat.steps.iter().collect();
        let mut bindings = BTreeMap::new();
        for id in self.todos.iter().flat_map(Todo::pending_targets) {
            let sites = self.step_bindings.get(id);
            // Both uses of an ID share one binding in the window. Check
            // against the still-open draft before committing the merge.
            if chat.contains(id) && sites != local.step_bindings.get(id) {
                return Err(conflict());
            }
            if let Some(sites) = sites {
                bindings.insert(id.clone(), sites.clone());
            }
        }
        Ok(SavedTodos {
            items: self.todos.clone(),
            bindings,
        })
    }

    // Imported tasks may have last been resolved on a different revision.
    // Refresh just their bindings, keeping this window's other attachments.
    pub(crate) fn adopt_todos(&mut self, saved: SavedTodos, doc: &MapDocument) {
        self.todos = saved.items;
        let chat: HashSet<_> = self.chat.steps.iter().collect();
        self.step_bindings.retain(|id, _| chat.contains(id));
        self.step_bindings.extend(saved.bindings);
        self.remember_targets(doc);
    }

    fn merge_targets(&mut self, base: &Self, local: &Self) -> io::Result<()> {
        if self.step_bindings == local.step_bindings {
            return Ok(());
        }
        // Deleting the last reference in one window is not a reselection.
        // The other window may still need that site's original binding.
        let mut bindings = std::mem::take(&mut self.step_bindings);
        let original: HashSet<_> = base.pending_ids().collect();
        let mine: HashSet<_> = local.pending_ids().collect();
        let theirs: HashSet<_> = self.pending_ids().collect();
        for &id in mine.union(&theirs) {
            let old = base.step_bindings.get(id);
            let selected = local.step_bindings.get(id);
            let current = bindings.get(id);
            if selected == current {
                continue;
            }
            let local_change = mine.contains(id) && selected != old;
            let remote_change = theirs.contains(id) && current != old;
            // One new selection may have no unique code location. It
            // must not silently inherit the other window's conflicting site.
            let shared = mine.contains(id) && theirs.contains(id);
            // A step without code can already have a note. Giving it a
            // location must not absorb a concurrent edit to that note.
            let compare_edits = old.is_some() || shared;
            if (shared && !original.contains(id))
                || (local_change && remote_change)
                || (compare_edits && local_change && !base.same_target_contents(self, id))
                || (compare_edits && remote_change && !base.same_target_contents(local, id))
            {
                return Err(conflict());
            }
            if local_change || !theirs.contains(id) {
                if let Some(sites) = selected {
                    bindings.insert(id.to_owned(), sites.clone());
                } else {
                    bindings.remove(id);
                }
            }
        }
        self.step_bindings = bindings;
        Ok(())
    }

    /// Both windows can append to the same list. Preserve the other
    /// window's order and edits, without bringing back items it removed.
    fn merge_todos(&mut self, base: &Self, local: &Self) -> io::Result<()> {
        if self.todos == base.todos || self.todos == local.todos {
            self.todos.clone_from(&local.todos);
            return Ok(());
        }
        self.todos = merge_steps(&base.todos, &self.todos, &local.todos)?;
        Ok(())
    }
}

fn same_prompt(a: &crate::chat::Conversation, b: &crate::chat::Conversation) -> bool {
    a.session == b.session
        && a.feedback_to == b.feedback_to
        && a.draft == b.draft
        && a.steps == b.steps
        && a.files == b.files
}

/// A file lock serializes writers, but the window's copy can still be older
/// than the last writer. Only publish its edits, never the entire snapshot.
/// Never reorder concurrent chat turns: feedback and proposals use indices.
pub fn save_changes(
    path: &Path,
    project: &Path,
    saved: &SavedPrefs,
    local: &Prefs,
    doc: &MapDocument,
) -> io::Result<Option<SavedTodos>> {
    // Compare the actual last save and the disk copy on the same map.
    // Only the live window has seen every intermediate revision. If it
    // followed a site the disk copy cannot resolve directly, that move
    // still needs to be written, even without a manual edit.
    let mut base = std::borrow::Cow::Borrowed(&saved.state);
    if saved.map_changed && !base.step_bindings.is_empty() {
        base.to_mut().follow_targets(doc);
    }
    let base = base.as_ref();
    let mut merged_todos = None;
    update_settings(path, project, |row| {
        let Some(disk) = row else {
            let mut new = local.clone();
            new.remember_targets(doc);
            *row = Some(new);
            return Ok(());
        };
        disk.ensure_model();
        disk.follow_targets(doc);
        disk.merge_targets(base, local)?;
        if local.todos != base.todos {
            disk.merge_todos(base, local)?;
        }
        merge_field(&mut disk.roles, &base.roles, &local.roles)?;
        merge_field(&mut disk.order_scope, &base.order_scope, &local.order_scope)?;
        let (d, b, l) = (&mut disk.chat, &base.chat, &local.chat);
        if l.turns.len() != saved.turns && d.turns != l.turns {
            if l.turns.get(..saved.turns) != Some(d.turns.as_slice()) {
                return Err(conflict());
            }
            d.turns.extend_from_slice(&l.turns[saved.turns..]);
        }
        // The text and its targets form one pending message. Combining
        // another window's attachments with our text would silently change
        // what the next send includes. Unrelated preferences still merge.
        if !same_prompt(l, b) && !same_prompt(l, d) {
            if !same_prompt(d, b) {
                return Err(conflict());
            }
            d.session = l.session;
            d.feedback_to = l.feedback_to;
            d.draft.clone_from(&l.draft);
            d.steps.clone_from(&l.steps);
            d.files.clone_from(&l.files);
        }
        // A provider and its model/effort form a single choice.
        let choice = |c: &crate::chat::Conversation| {
            (
                c.provider.clone(),
                c.model.clone(),
                c.effort.clone(),
                c.saved_models.clone(),
            )
        };
        let mut active = choice(d);
        merge_field(&mut active, &choice(b), &choice(l))?;
        (d.provider, d.model, d.effort, d.saved_models) = active;
        disk.remember_targets(doc);
        if local.todos != base.todos
            && (disk.todos != local.todos || disk.step_bindings != local.step_bindings)
        {
            merged_todos = Some(disk.saved_todos(local)?);
        }
        Ok(())
    })?;
    Ok(merged_todos)
}

#[cfg(test)]
pub fn save_settings(path: &Path, project: &Path, prefs: &Prefs) -> io::Result<()> {
    update_settings(path, project, |row| {
        *row = Some(prefs.clone());
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn a_rewritten_note_never_leaves_its_old_text_behind() {
        let mut todo = Todo {
            note: "old".into(),
            legacy_item: Some(legacy::Basket {
                ids: vec!["A1".into()],
                note: "old".into(),
                ..Default::default()
            }),
            ..Todo::default()
        };
        todo.rewrite("new".into()).unwrap();
        assert!(!serde_json::to_string(&todo).unwrap().contains("old"));
        todo.legacy_item.as_mut().unwrap().difference = Some(serde_json::json!({"key": "d1"}));
        assert!(todo.rewrite("changed".into()).is_err());
        assert_eq!(todo.note, "new");
    }
    fn steps(ids: &[&str]) -> Prefs {
        Prefs {
            todos: ids
                .iter()
                .map(|id| Todo {
                    step: (*id).into(),
                    checked: true,
                    ..Todo::default()
                })
                .collect(),
            ..Prefs::default()
        }
    }
    fn pending_map(nodes: &[(&str, &[&str])]) -> MapDocument {
        let rows: Vec<_> = nodes
            .iter()
            .map(|(id, code)| serde_json::json!({"id":id,"title":id,"code":code}))
            .collect();
        serde_json::from_value(
            serde_json::json!({"project":"check","stages":[{"id":"A","nodes":rows}]}),
        )
        .unwrap()
    }

    #[test]
    fn a_collision_does_not_cancel_independent_moves_or_create_duplicates() {
        let mut prefs = steps(&["A1", "A2", "A3", "A4"]);
        prefs.chat.steps = vec!["A3".into(), "A2".into()];
        prefs.remember_targets(&pending_map(&[
            ("A1", &["a.py"]),
            ("A2", &["b.py"]),
            ("A3", &["c.py"]),
            ("A4", &["d.py"]),
        ]));
        // A1 and A2 collide at A2. A4 cannot move to A1 either, as A1
        // now has to stay. A3 is independent and must move to A5.
        let merged = pending_map(&[
            ("A1", &["d.py"]),
            ("A2", &["a.py", "b.py"]),
            ("A5", &["c.py"]),
        ]);
        prefs.follow_targets(&merged);
        assert_eq!(prefs.chat.steps, ["A5", "A2"]);
        assert_eq!(
            prefs
                .todos
                .iter()
                .map(|t| t.step.as_str())
                .collect::<Vec<_>>(),
            ["A1", "A2", "A5", "A4"]
        );
        prefs.remember_targets(&merged);
        let restored = pending_map(&[
            ("A6", &["a.py"]),
            ("A7", &["b.py"]),
            ("A8", &["c.py"]),
            ("A9", &["d.py"]),
        ]);
        prefs.follow_targets(&restored);
        assert_eq!(
            prefs
                .todos
                .iter()
                .map(|t| t.step.as_str())
                .collect::<Vec<_>>(),
            ["A6", "A7", "A8", "A9"]
        );
    }

    #[test]
    fn an_unrelated_save_must_not_rebind_a_temporarily_missing_site() {
        let mut prefs = steps(&["A1", "A2"]);
        prefs.chat.steps = vec!["A1".into()];
        prefs.remember_targets(&pending_map(&[("A1", &["a.py"]), ("A2", &["b.py"])]));
        let next = pending_map(&[("A1", &["other.py"]), ("A3", &["b.py"])]);
        prefs.follow_targets(&next);
        prefs.remember_targets(&next);
        let mut reopened: Prefs =
            serde_json::from_value(serde_json::to_value(prefs).unwrap()).unwrap();
        reopened.follow_targets(&pending_map(&[
            ("A1", &["other.py"]),
            ("A3", &["b.py"]),
            ("A4", &["a.py"]),
        ]));
        assert_eq!(reopened.chat.steps, ["A4"]);
        assert_eq!(reopened.todos[0].step, "A4");
        assert_eq!(reopened.todos[1].step, "A3");
    }

    #[test]
    fn only_unambiguous_pending_references_move_and_the_change_is_idempotent() {
        let doc = |ids: [&str; 3]| -> MapDocument {
            serde_json::from_value(serde_json::json!({"project":"check","stages":[{
                "id":"A","nodes":[
                    {"id":ids[0],"title":"one","code":["common.py","one.py:a"]},
                    {"id":ids[1],"title":"two","code":["common.py","two.py:b"]},
                    {"id":ids[2],"title":"three","code":["common.py"]}
                ]
            }]}))
            .unwrap()
        };
        let mut prefs = steps(&["A1", "A2", "A3"]);
        prefs.chat.steps = vec!["A2".into()];
        prefs.todos[0].note = "first".into();
        prefs.remember_targets(&doc(["A1", "A2", "A3"]));
        assert!(!prefs.step_bindings.contains_key("A3"));
        let next = doc(["A2", "A1", "A4"]);
        for changed in [true, false] {
            assert_eq!(prefs.follow_targets(&next), changed);
            assert_eq!(prefs.todos[0].step, "A2");
            assert_eq!(prefs.todos[0].note, "first");
            assert_eq!(prefs.todos[1].step, "A1");
            assert_eq!(prefs.todos[2].step, "A3");
            assert_eq!(prefs.chat.steps, ["A1"]);
        }
    }

    #[test]
    fn independent_todo_edits_survive_a_concurrent_reorder() {
        let base = steps(&["A1", "A2"]);
        let mut remote = base.clone();
        remote.todos[0].note = "keep this".into();
        remote.todos.reverse();
        let mut local = base.clone();
        local.todos[1].checked = false;
        remote.merge_todos(&base, &local).unwrap();
        assert_eq!(remote.todos[0].step, "A2");
        assert!(!remote.todos[0].checked);
        assert_eq!(remote.todos[1].note, "keep this");
    }

    #[test]
    fn adding_and_moving_a_todo_keeps_its_place_across_a_note_edit() {
        let base = steps(&["A1", "A2", "A3"]);
        let mut edited = base.clone();
        edited.todos[1].note = "review before publishing".into();
        for order in [
            ["A4", "A1", "A2", "A3"],
            ["A1", "A4", "A2", "A3"],
            ["A1", "A2", "A4", "A3"],
            ["A1", "A2", "A3", "A4"],
        ] {
            let moved = steps(&order);
            for (mut disk, local) in [(edited.clone(), &moved), (moved.clone(), &edited)] {
                disk.merge_todos(&base, local).unwrap();
                assert_eq!(disk.pending_ids().collect::<Vec<_>>(), order);
                assert_eq!(
                    disk.todos.iter().find(|t| t.step == "A2").unwrap().note,
                    edited.todos[1].note
                );
            }
        }
    }

    #[test]
    fn independent_insertions_with_shared_new_steps_preserve_both_orders() {
        let base = steps(&["A1", "A2", "A3"]);
        let first = steps(&["A4", "A1", "A5", "A6", "A2", "A3"]);
        let second = steps(&["A1", "A6", "A7", "A2", "A8", "A3"]);
        for (mut disk, local) in [(first.clone(), &second), (second.clone(), &first)] {
            disk.merge_todos(&base, local).unwrap();
            assert_eq!(
                disk.pending_ids().collect::<Vec<_>>(),
                ["A4", "A1", "A5", "A6", "A7", "A2", "A8", "A3"]
            );
        }
    }

    #[test]
    fn contradictory_positions_for_one_new_step_are_not_silently_accepted() {
        let base = steps(&["A1", "A2"]);
        let first = steps(&["A1", "A3", "A2"]);
        let second = steps(&["A3", "A1", "A2"]);
        for (mut disk, local) in [(first.clone(), &second), (second.clone(), &first)] {
            assert!(disk.merge_todos(&base, local).is_err());
        }
    }

    #[test]
    fn one_window_removing_an_entry_can_coexist_with_an_edit_to_another() {
        let base = steps(&["A1", "A2"]);
        let mut disk = base.clone();
        disk.todos.remove(0);
        let mut local = base.clone();
        local.todos[1].note = "keep".into();
        disk.merge_todos(&base, &local).unwrap();
        assert_eq!(disk.todos, local.todos[1..]);
    }

    #[test]
    fn divergent_notes_deletions_and_contradictory_orders_remain_conflicts() {
        let base = steps(&["A1", "A2", "A3"]);
        let mut disk = base.clone();
        let mut local = base.clone();
        disk.todos[0].note = "first".into();
        local.todos[0].note = "second".into();
        assert!(disk.merge_todos(&base, &local).is_err());
        local.todos.remove(0);
        assert!(disk.merge_todos(&base, &local).is_err());
        disk.todos.swap(0, 1);
        local = base.clone();
        local.todos.swap(1, 2);
        assert!(disk.merge_todos(&base, &local).is_err());
    }

    #[test]
    fn a_shared_target_is_retained_until_its_last_reference_is_removed() {
        let mut prefs = steps(&["A1"]);
        prefs.remember_targets(&pending_map(&[("A1", &["a.py"])]));
        prefs.begin_selection("A1");
        prefs.chat.steps.push("A1".into());
        prefs.todos.clear();
        prefs.begin_selection("A1");
        assert_eq!(prefs.step_bindings["A1"], ["a.py"]);
        prefs.chat.steps.clear();
        prefs.begin_selection("A1");
        assert!(prefs.step_bindings.is_empty());
    }

    #[test]
    fn competing_selections_of_the_same_id_do_not_overwrite_the_saved_target() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("workspace.json");
        let key = Path::new("a.json");
        let mut base = steps(&["A1"]);
        base.ensure_model();
        base.remember_targets(&pending_map(&[("A1", &["old.py"])]));
        let saved = base.snapshot();
        let mut first = steps(&["A1"]);
        first.remember_targets(&pending_map(&[("A1", &["first.py"])]));
        save_settings(&path, key, &first).unwrap();
        let before = fs::read(&path).unwrap();
        let mut second = steps(&["A1"]);
        let doc = pending_map(&[("A1", &["second.py"])]);
        second.remember_targets(&doc);
        assert!(save_changes(&path, key, &saved, &second, &doc).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn removing_a_todo_and_attaching_the_same_step_are_independent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = steps(&["A1"]);
        base.ensure_model();
        let doc = pending_map(&[("A1", &["original.py"])]);
        base.remember_targets(&doc);
        let saved = base.snapshot();
        let mut removed = base.clone();
        removed.todos.clear();
        removed.remember_targets(&doc);
        let mut attached = base.clone();
        attached.chat.steps.push("A1".into());
        attached.chat.draft = "still for original.py".into();
        for (disk, local) in [(&removed, &attached), (&attached, &removed)] {
            save_settings(&path, key, disk).unwrap();
            // The original site is temporarily absent. A surviving reference
            // still owns that site, even if the other window saved first.
            let next = pending_map(&[("A1", &["different.py"])]);
            save_changes(&path, key, &saved, local, &next).unwrap();
            let after = &load_settings(&path).unwrap()[key];
            assert!(after.todos.is_empty());
            assert_eq!(after.chat.steps, ["A1"]);
            assert_eq!(after.chat.draft, attached.chat.draft);
            assert_eq!(after.step_bindings["A1"], ["original.py"]);
        }
    }

    #[test]
    fn an_unbound_pending_note_cannot_be_spliced_into_a_new_selection() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = steps(&["A1"]);
        base.ensure_model();
        let saved = base.snapshot();
        let old = pending_map(&[("A1", &[])]);
        let next = pending_map(&[("A1", &["replacement.py"])]);
        let mut edited = base.clone();
        edited.todos[0].note = "for the original step".into();
        let mut replacement = base.clone();
        replacement.remember_targets(&next);
        for (disk, local, doc) in [
            (&edited, &replacement, &next),
            (&replacement, &edited, &old),
        ] {
            save_settings(&path, key, disk).unwrap();
            let before = fs::read(&path).unwrap();
            assert!(save_changes(&path, key, &saved, local, doc).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn an_identical_merged_list_must_still_adopt_a_reselected_site() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = steps(&["A1"]);
        base.ensure_model();
        base.remember_targets(&pending_map(&[("A1", &["old.py"])]));
        let saved = base.snapshot();
        let interim = pending_map(&[("A1", &["replacement.py"]), ("A2", &["second.py"])]);
        let mut disk = steps(&["A1"]);
        disk.remember_targets(&interim);
        save_settings(&path, key, &disk).unwrap();
        let mut local = base.clone();
        local.todos.push(steps(&["A2"]).todos.remove(0));
        local.remember_targets(&interim);
        if let Some(tasks) = save_changes(&path, key, &saved, &local, &interim).unwrap() {
            local.adopt_todos(tasks, &interim);
        }
        let mut reopened = load_settings(&path).unwrap().remove(key).unwrap();
        let next = pending_map(&[
            ("A1", &["replacement.py"]),
            ("A2", &["second.py"]),
            ("A3", &["old.py"]),
        ]);
        local.follow_targets(&next);
        reopened.follow_targets(&next);
        assert_eq!(reopened.todos[0].step, "A1");
        assert_eq!(local.todos, reopened.todos);
        assert_eq!(local.step_bindings, reopened.step_bindings);
    }

    #[test]
    fn importing_tasks_cannot_retarget_an_open_chat_attachment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = Prefs::default();
        base.ensure_model();
        base.chat.steps.push("A1".into());
        base.chat.draft = "about old.py".into();
        base.remember_targets(&pending_map(&[("A1", &["old.py"])]));
        let saved = base.snapshot();
        // Another window dropped that attachment, then used the ID for a new task.
        let interim = pending_map(&[("A1", &["new.py"]), ("A2", &["other.py"])]);
        let mut disk = steps(&["A1"]);
        disk.remember_targets(&interim);
        save_settings(&path, key, &disk).unwrap();
        let before = fs::read(&path).unwrap();
        let mut local = base.clone();
        local.todos = steps(&["A2"]).todos;
        local.remember_targets(&interim);
        assert!(save_changes(&path, key, &saved, &local, &interim).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_first_selection_without_code_cannot_inherit_a_concurrent_binding() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = Prefs::default();
        base.ensure_model();
        let saved = base.snapshot();
        let mut bound = steps(&["A1"]);
        bound.remember_targets(&pending_map(&[("A1", &["original.py"])]));
        let mut unbound = steps(&["A1"]);
        unbound.todos[0].note = "for new task".into();
        let doc = pending_map(&[("A1", &[])]);
        for (disk, local) in [(&bound, &unbound), (&unbound, &bound)] {
            save_settings(&path, key, disk).unwrap();
            let before = fs::read(&path).unwrap();
            assert!(save_changes(&path, key, &saved, local, &doc).is_err());
            assert_eq!(fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn concurrent_first_selections_cannot_mix_two_targets_for_one_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let key = Path::new("project");
        let mut base = Prefs::default();
        base.ensure_model();
        let saved = base.snapshot();
        let old = pending_map(&[("A1", &["old.py"])]);
        let new = pending_map(&[("A1", &["new.py"])]);
        let mut first = steps(&["A1"]);
        first.remember_targets(&old);
        for chat in [false, true] {
            let mut second = base.clone();
            if chat {
                second.chat.steps.push("A1".into());
                second.chat.draft = "for new.py".into();
            } else {
                second.todos = steps(&["A1"]).todos;
                second.todos[0].note = "for new.py".into();
            }
            second.remember_targets(&new);
            for (disk, local, doc) in [(&first, &second, &new), (&second, &first, &old)] {
                save_settings(&path, key, disk).unwrap();
                let before = fs::read(&path).unwrap();
                assert!(save_changes(&path, key, &saved, local, doc).is_err());
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        }
    }

    #[test]
    fn reselecting_an_id_and_editing_its_previous_contents_are_conflicting_edits() {
        let tmp = tempfile::tempdir().unwrap();
        let key = Path::new("a.json");
        let old = pending_map(&[("A1", &["old.py"])]);
        let next = pending_map(&[("A1", &["new.py"])]);
        for todo in [true, false] {
            let mut base = if todo {
                steps(&["A1"])
            } else {
                Prefs::default()
            };
            if !todo {
                base.chat.steps.push("A1".into());
            }
            base.ensure_model();
            base.remember_targets(&old);
            let saved = base.snapshot();
            let mut edited = base.clone();
            if todo {
                edited.todos[0].note = "for old.py".into();
            } else {
                edited.chat.draft = "for old.py".into();
            }
            let mut selected = base.clone();
            selected.step_bindings.clear();
            selected.remember_targets(&next);
            for (disk, local) in [(&selected, &edited), (&edited, &selected)] {
                let path = tmp.path().join("workspace.json");
                save_settings(&path, key, disk).unwrap();
                let before = fs::read(&path).unwrap();
                assert!(save_changes(&path, key, &saved, local, &next).is_err());
                assert_eq!(fs::read(&path).unwrap(), before);
            }
        }
    }

    #[test]
    fn a_conflict_preserves_the_already_saved_draft_and_writes_nothing_else() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("workspace.json");
        let key = Path::new("a.json");
        let mut base = Prefs::default();
        base.ensure_model();
        let saved = base.snapshot();
        let mut first = base.clone();
        first.chat.draft = "first".into();
        let doc: MapDocument = serde_json::from_str(r#"{"project":"check","stages":[]}"#).unwrap();
        save_changes(&path, key, &saved, &first, &doc).unwrap();
        let before = fs::read(&path).unwrap();
        let mut second = base.clone();
        second.todos.push(Todo::default());
        second.chat.draft = "second".into();
        assert!(save_changes(&path, key, &saved, &second, &doc).is_err());
        assert_eq!(fs::read(&path).unwrap(), before);
    }
    #[test]
    fn project_settings_roundtrip_keeps_other_project() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("state");
        let a = Path::new("a/map.json");
        let b = Path::new("b/map.json");
        let p = Prefs {
            dark: true,
            ..Prefs::default()
        };
        save_settings(&file, a, &p).unwrap();
        save_settings(&file, b, &Prefs::default()).unwrap();
        let stored = load_settings(&file).unwrap();
        assert!(stored[a].dark && !stored[b].dark);
        fs::write(&file, "invalid").unwrap();
        assert!(save_settings(&file, a, &p).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"invalid");
    }
}
