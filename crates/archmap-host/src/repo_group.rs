//! The repo group as the window works with it: which repositories are in it, which map each has, where each stands
//! against its remote, and the Git work done on them in the background (cloning, checking for updates, pulling), so the
//! window never waits for the network. Opening a repository's map is the window's usual way of opening a map.
use crate::wake::Wake;
use archmap_infra::activity::resolved;
use archmap_infra::i18n::say;
use archmap_infra::repo_group::{
    file::{Group, Places},
    git::{self, Pulled, Standing},
    system::{self, Source as SystemPart},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

/// How often the remotes are asked when the person wants it done for them: an hour (tests make it shorter).
fn every() -> Duration {
    std::env::var("ARCHMAP_REPO_CHECK_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .map_or(Duration::from_secs(3600), Duration::from_secs)
}

/// What a page that needs the code says for a repository set to "map only".
pub fn map_only() -> String {
    say("rgroup-repository-set-map-only", &[])
}

/// What a repository is doing in the background.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Work {
    Cloning,
    Checking,
    Pulling,
}

impl Work {
    fn name(self) -> &'static str {
        match self {
            Work::Cloning => "cloning",
            Work::Checking => "checking",
            Work::Pulling => "pulling",
        }
    }
}

/// What came back from the background, per repository.
enum Done {
    /// The clone, and whether the repository stays in the group if it failed (one a shared group file names).
    Cloned(Result<PathBuf, String>, bool),
    Checked(Result<Standing, String>),
    Pulled(Result<Pulled, String>),
}

#[derive(Default)]
struct Status {
    standing: Option<Standing>,
    dirty: bool,
    busy: Option<(Work, mpsc::Receiver<Done>)>,
    problem: Option<String>,
    /// The commits the last pull brought, so the window can show what came in.
    pulled: Option<(String, String)>,
}

/// The system map being made, or the last one made, for the window.
struct PendingMap {
    temp: tempfile::NamedTempFile,
    target: PathBuf,
    previous: Option<String>,
    evidence: system::Evidence,
    settings: PathBuf,
    revision: String,
    view: Value,
}
type Made = Result<PendingMap, String>;

fn target_revision(path: &Path) -> Result<Option<String>, String> {
    if path.try_exists().map_err(|e| e.to_string())? {
        archmap_infra::git::digest_file(path).map(Some)
    } else {
        Ok(None)
    }
}

pub struct RepoGroup {
    system: Option<mpsc::Receiver<Made>>,
    pub system_view: Value,
    group: Group,
    places: Places,
    status: BTreeMap<String, Status>,
    problem: Option<String>,
    group_file: PathBuf,
    places_file: PathBuf,
    /// When the remotes were last asked (or the program started), for the hourly check.
    checked: Instant,
}

/// A relative origin is resolved from each checkout. Equal spellings
/// need not refer to the same repository on this machine.
fn comparable_origin(address: &str) -> bool {
    address.contains("://")
        || Path::new(address).is_absolute()
        || address.split_once(':').is_some_and(|(host, path)| {
            host.len() > 1 && !host.contains(['/', '\\']) && !path.is_empty()
        })
}

impl RepoGroup {
    /// The group kept in the program's data folder, beside the settings.
    pub fn load() -> Self {
        Self::load_from(&crate::project::settings_path())
    }

    fn load_from(settings: &Path) -> Self {
        let (group_file, places_file) = archmap_infra::repo_group::file::group_files(settings);
        let mut out = Self {
            system: None,
            system_view: Value::Null,
            group: Group::read(&group_file).unwrap_or_default(),
            places: Places::read(&places_file).unwrap_or_default(),
            status: BTreeMap::new(),
            problem: None,
            group_file,
            places_file,
            checked: Instant::now(),
        };
        out.look();
        out
    }

    fn lock(&self) -> std::io::Result<std::fs::File> {
        let lock_path = self.group_file.with_extension("lock");
        if let Some(dir) = lock_path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)?;
        }
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock_path)?;
        lock.try_lock()?;
        Ok(lock)
    }

    // Commit a proposed change only if both files still match this window.
    // Keep the old in-memory group (including pending jobs) on any error.
    fn save(&mut self, group: Group, places: Places) -> Result<(), String> {
        let persist = || -> std::io::Result<()> {
            let _lock = self.lock()?;
            let old_group = Group::read(&self.group_file)?;
            let old_places = Places::read(&self.places_file)?;
            if old_group == group && old_places == places {
                return Ok(());
            }
            if old_group != self.group || old_places != self.places {
                return Err(std::io::Error::other(say("rgroup-changed", &[])));
            }
            if places != self.places {
                places.write(&self.places_file)?;
            }
            if group != self.group
                && let Err(error) = group.write(&self.group_file)
            {
                if places != self.places {
                    self.places.write(&self.places_file)?;
                }
                return Err(error);
            }
            Ok(())
        };
        persist().map_err(|e| say("rgroup-repo-group-couldn-t", &[("e", &e)]))?;
        if self.group.repos != group.repos || self.group.name != group.name || self.places != places
        {
            // Dropping a receiver also discards its staged file. Never
            // display a ready result for an earlier set of repositories.
            self.system_view = if self.system.take().is_some() {
                json!({"state":"failed","problem":say("rgroup-system-stale",&[])})
            } else {
                Value::Null
            };
        }
        self.group = group;
        self.places = places;
        Ok(())
    }

    /// Where each repository stands, from what Git already knows (no network): uncommitted work, behind and ahead.
    fn look(&mut self) {
        for repo in &self.group.repos {
            let status = self.status.entry(repo.name.clone()).or_default();
            if status.busy.is_some() {
                continue;
            }
            match self.places.0.get(&repo.name).filter(|p| p.is_dir()) {
                Some(path) => {
                    status.dirty = archmap_infra::git::run(
                        path,
                        // A background look never takes the index lock, so it never wakes the change watch.
                        &[
                            "--no-optional-locks",
                            "status",
                            "--ignore-submodules=none",
                            "--porcelain=v1",
                            "--untracked-files=no",
                        ],
                    )
                    .is_ok_and(|out| !out.is_empty());
                    status.standing = git::standing(path).ok();
                }
                None => {
                    status.dirty = false;
                    status.standing = None;
                }
            }
        }
        self.status
            .retain(|name, _| self.group.repos.iter().any(|r| &r.name == name));
    }

    /// Adds the repositories in some folders (a folder that is a repository, or one holding several). Says which
    /// folders held none.
    pub fn add_folders(&mut self, folders: &[String]) -> Result<Value, String> {
        let mut added = Vec::new();
        let mut none = Vec::new();
        let mut group = self.group.clone();
        let mut places = self.places.clone();
        for folder in folders {
            let found = git::find_repos(Path::new(folder));
            if found.is_empty() {
                none.push(
                    Path::new(folder)
                        .file_name()
                        .map_or_else(|| folder.clone(), |n| n.to_string_lossy().into_owned()),
                );
            }
            for path in found {
                let path = resolved(&path).unwrap_or(path);
                if group
                    .repos
                    .iter()
                    .any(|r| places.0.get(&r.name) == Some(&path))
                {
                    continue;
                }
                let folder_name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let url = archmap_infra::git::text(&path, &["remote", "get-url", "origin"]).ok();
                // An imported member may be checked out under a different
                // folder name. Bind only an unambiguous, idle, missing match.
                let public = url.as_deref().and_then(git::shareable_url);
                let known = public
                    .as_ref()
                    .filter(|s| comparable_origin(s))
                    .and_then(|address| {
                        let mut matches = group
                            .repos
                            .iter()
                            .filter(|r| r.url.as_ref() == Some(address));
                        let repo = matches.next()?;
                        if matches.next().is_some()
                            || places.0.get(&repo.name).is_some_and(|p| p.is_dir())
                            || self
                                .status
                                .get(&repo.name)
                                .is_some_and(|s| s.busy.is_some())
                        {
                            return None;
                        }
                        Some(repo.name.clone())
                    });
                let name = known.unwrap_or_else(|| group.add(&folder_name, public));
                places.0.insert(name.clone(), path);
                added.push(name);
            }
        }
        self.save(group, places)?;
        self.look();
        Ok(json!({"added": added, "none": none}))
    }

    /// Saves the group as a file to share: names, short names, colours and Git addresses, never this computer's paths
    /// or this person's choices.
    pub fn export(&self, path: &Path) -> Result<(), String> {
        let mut shared = Group {
            check_hourly: false,
            ..self.group.clone()
        };
        for repo in &mut shared.repos {
            repo.imported_name = None;
        }
        shared
            .write(path)
            .map_err(|e| say("rgroup-repo-group-file-couldn", &[("e", &e)]))
    }

    /// Takes in a shared group file: repositories not yet in the group join it (keeping their short names and colours);
    /// those not on this computer are listed, to be cloned from their Git addresses.
    pub fn import(&mut self, path: &Path) -> Result<Value, String> {
        let shared = Group::read_shared(path)
            .map_err(|e| say("rgroup-repo-group-file-can", &[("e", &e)]))?;
        let mut group = self.group.clone();
        if group.name.is_empty() {
            group.name = shared.name.clone();
        }
        let mut added = Vec::new();
        let mut places = self.places.clone();
        for mut repo in shared.repos {
            let known = group.repos.iter().any(|r| {
                if let Some(url) = repo.url.as_deref() {
                    r.url.as_deref() == Some(url)
                        && (r.name == repo.name
                            || r.imported_name.as_deref() == Some(repo.name.as_str())
                            || comparable_origin(url))
                } else {
                    r.name == repo.name
                }
            });
            if known {
                continue;
            }
            // A local alias is never taken from a shared file. Remember
            // the original label only where the address alone is ambiguous.
            let name = group.unique_name(&repo.name);
            repo.imported_name = (name != repo.name
                && repo
                    .url
                    .as_deref()
                    .is_some_and(|url| !comparable_origin(url)))
            .then_some(repo.name);
            repo.name = name;
            if repo.short.trim().is_empty() || group.repos.iter().any(|r| r.short == repo.short) {
                repo.short = group.short_for(&repo.name);
            }
            // Never inherit a previous, unrelated checkout by its name.
            places.0.remove(&repo.name);
            added.push(repo.name.clone());
            group.repos.push(repo);
        }
        self.save(group, places)?;
        self.look();
        let missing: Vec<&str> = self
            .group
            .repos
            .iter()
            .filter(|r| !self.places.0.get(&r.name).is_some_and(|p| p.is_dir()))
            .map(|r| r.name.as_str())
            .collect();
        Ok(json!({"added": added, "missing": missing}))
    }

    /// Clones a repository the group names but this computer does not have, into a folder, from its Git address.
    pub fn fetch_missing(&mut self, name: &str, folder: &Path, wake: &Wake) -> Result<(), String> {
        let url = self
            .group
            .repos
            .iter()
            .find(|r| r.name == name)
            .ok_or(say("rgroup-repository-isn-t-in", &[]))?
            .url
            .clone()
            .ok_or(say("rgroup-repository-has-no-git", &[]))?;
        let into = folder.join(git::folder_for(&url));
        if into.exists() {
            return Err(say("rgroup-folder-already-has-folder", &[]));
        }
        if self.place_of(name).is_some() || self.status.get(name).is_some_and(|s| s.busy.is_some())
        {
            return Err(say("rgroup-already-here", &[]));
        }
        let send = self.start(name, Work::Cloning, wake);
        std::thread::spawn(move || {
            send(Done::Cloned(
                git::clone(&url, &into, None).map(|()| into),
                true,
            ));
        });
        Ok(())
    }

    /// Where a repository of the group is on this computer, and where it was cloned from.
    pub fn place_of(&self, name: &str) -> Option<(PathBuf, Option<String>)> {
        let dir = self.places.0.get(name).filter(|p| p.is_dir())?.clone();
        let url = self
            .group
            .repos
            .iter()
            .find(|r| r.name == name)?
            .url
            .clone();
        Some((dir, url))
    }

    /// Every repository of the group that is on this computer, by name.
    pub fn places(&self) -> BTreeMap<String, PathBuf> {
        self.group
            .repos
            .iter()
            .filter_map(|r| {
                let path = self.places.0.get(&r.name).filter(|p| p.is_dir())?;
                Some((r.name.clone(), path.clone()))
            })
            .collect()
    }

    /// Takes a repository out of the group. Its folder stays where it is.
    pub fn remove(&mut self, name: &str) -> Result<(), String> {
        let mut group = self.group.clone();
        let mut places = self.places.clone();
        if !group.remove(name) {
            return Err(say("rgroup-repository-isn-t-in", &[]));
        }
        places.0.remove(name);
        self.save(group, places)?;
        self.status.remove(name);
        Ok(())
    }

    /// Clones a repository into a folder, in the background, and adds it when it is done.
    pub fn clone_into(
        &mut self,
        url: &str,
        folder: &Path,
        branch: Option<String>,
        wake: &Wake,
    ) -> Result<String, String> {
        if !git::plausible_url(url) {
            return Err(say("rgroup-doesn-t-look-like", &[]));
        }
        let into = folder.join(git::folder_for(url));
        if into.exists() {
            return Err(say("rgroup-folder-already-has-folder", &[]));
        }
        let mut group = self.group.clone();
        let url = url.trim().to_owned();
        let name = group.add(&git::folder_for(&url), Some(url.clone()));
        let mut places = self.places.clone();
        places.0.remove(&name);
        self.save(group, places)?;
        self.problem = None;
        let send = self.start(&name, Work::Cloning, wake);
        std::thread::spawn(move || {
            send(Done::Cloned(
                git::clone(&url, &into, branch.as_deref()).map(|()| into),
                false,
            ));
        });
        Ok(name)
    }

    /// Turns the hourly check on or off; the next one is an hour from now.
    pub fn set_hourly(&mut self, on: bool) -> Result<(), String> {
        let mut group = self.group.clone();
        group.check_hourly = on;
        self.save(group, self.places.clone())?;
        self.checked = Instant::now();
        Ok(())
    }

    /// How long until the hourly check is due, when it is on.
    pub fn next_check(&self) -> Option<Duration> {
        self.group
            .check_hourly
            .then(|| every().saturating_sub(self.checked.elapsed()))
    }

    /// Asks the remotes when the hourly check is due.
    pub fn tick(&mut self, wake: &Wake) {
        if self.next_check() == Some(Duration::ZERO) {
            self.check_updates(wake);
        }
    }

    /// Asks each repository's remote what is new (the person's own Git, so their sign-ins), one after another.
    pub fn check_updates(&mut self, wake: &Wake) {
        self.checked = Instant::now();
        self.run_in_order(&[], Work::Checking, wake, |path| {
            Done::Checked(git::fetch(path).and_then(|()| git::standing(path)))
        });
    }

    /// Pulls the named repositories, or all of them: each only as a fast-forward of a clean checkout.
    pub fn pull(&mut self, names: &[String], wake: &Wake) {
        self.run_in_order(names, Work::Pulling, wake, |path| {
            Done::Pulled(git::pull(path))
        });
    }

    fn run_in_order(&mut self, names: &[String], work: Work, wake: &Wake, run: fn(&Path) -> Done) {
        let jobs: Vec<_> = self
            .idle_places()
            .into_iter()
            .filter(|(name, _)| names.is_empty() || names.contains(name))
            .map(|(name, path)| (path, self.start(&name, work, wake)))
            .collect();
        std::thread::spawn(move || {
            for (path, send) in jobs {
                send(run(&path));
            }
        });
    }

    /// Repositories that are here and not already busy.
    fn idle_places(&self) -> Vec<(String, PathBuf)> {
        self.group
            .repos
            .iter()
            .filter(|r| self.status.get(&r.name).is_none_or(|s| s.busy.is_none()))
            .filter_map(|r| Some((r.name.clone(), self.places.0.get(&r.name)?.clone())))
            .filter(|(_, p)| p.is_dir())
            .collect()
    }

    /// Removing a repository drops its receiver. Reusing its name cannot
    /// give a different checkout the old clone, pull or fetch result.
    fn start(&mut self, name: &str, work: Work, wake: &Wake) -> impl FnOnce(Done) + Send + use<> {
        let (tx, rx) = mpsc::channel();
        self.status.entry(name.to_owned()).or_default().busy = Some((work, rx));
        let wake = wake.clone();
        move |done| {
            let _ = tx.send(done);
            wake.now();
        }
    }

    /// Two to four steps of the group's repositories side by side, to pick which one to use: size, interfaces, what
    /// each takes from, tests, callers and the last change. Read from the maps and Git, quickly, without a code index.
    pub fn compare(&self, items: &[(String, String)], settings: &Path) -> Result<Value, String> {
        use archmap_infra::repo_group::compare::step_facts;
        if !(2..=4).contains(&items.len()) {
            return Err(say("rgroup-choose-two-four-steps", &[]));
        }
        let mut out = Vec::new();
        for (name, step) in items {
            let r = self
                .group
                .repos
                .iter()
                .find(|r| &r.name == name)
                .ok_or(say("rgroup-repository-isn-t-in-2", &[]))?;
            let repo = self
                .places
                .0
                .get(name)
                .filter(|p| p.is_dir())
                .ok_or_else(|| say("rgroup-isn-t-on-computer", &[("name", &name)]))?;
            let map_file = map_of(repo, settings)
                .ok_or_else(|| say("rgroup-has-no-map-yet", &[("name", &name)]))?;
            let map: Value = std::fs::read(&map_file)
                .ok()
                .and_then(|t| serde_json::from_slice(&t).ok())
                .ok_or_else(|| say("rgroup-s-map-can-t", &[("name", &name)]))?;
            let title = map["stages"]
                .as_array()
                .into_iter()
                .flatten()
                .flat_map(|s| s["nodes"].as_array().into_iter().flatten())
                .find(|n| n["id"] == step.as_str())
                .and_then(|n| n["title"].as_str())
                .unwrap_or_default()
                .to_owned();
            let mut facts = step_facts(repo, &map, step)?;
            facts["repo"] = name.clone().into();
            facts["short"] = r.short.clone().into();
            facts["color"] = r.color.clone().into();
            facts["step"] = step.clone().into();
            facts["title"] = title.into();
            // Whether it may be taken: the repository's license, as far as it can be told.
            let license = archmap_infra::assembly::license::of_repo(repo);
            facts["license"] = match &license {
                Some(l) => json!({"id": l.id, "shareAlike": l.share_alike}),
                None => Value::Null,
            };
            out.push(facts);
        }
        Ok(json!({"items": out}))
    }

    /// Searches the module library: every stage, step and interface of the group's maps, best matches first, with the
    /// map to open each in. Read from the map files each time, which is quick and never stale.
    pub fn search(&self, query: &str, settings: &Path) -> Value {
        use archmap_infra::repo_group::library;
        let mut all = Vec::new();
        let mut opened = BTreeMap::new();
        for r in &self.group.repos {
            let Some(repo) = self.places.0.get(&r.name).filter(|p| p.is_dir()) else {
                continue;
            };
            let Some(map) = map_of(repo, settings) else {
                continue;
            };
            let Some(value) = std::fs::read(&map)
                .ok()
                .and_then(|t| serde_json::from_slice::<Value>(&t).ok())
            else {
                continue;
            };
            all.extend(library::entries(&r.name, &value));
            opened.insert(
                r.name.clone(),
                (repo.clone(), map, r.short.clone(), r.color.clone()),
            );
        }
        let results: Vec<Value> = library::search(&all, query, 30)
            .into_iter()
            .map(|(entry, _)| {
                let mut found = library::json(entry);
                if let Some((repo, map, short, color)) = opened.get(&entry.repo) {
                    found["repoPath"] = json!(repo);
                    found["map"] = json!(map);
                    found["short"] = json!(short);
                    found["color"] = json!(color);
                }
                found
            })
            .collect();
        json!({"results": results, "searched": all.len()})
    }

    /// Makes the system map in the background: each repository's map and the names its code uses, matched across
    /// repositories, written as one read-only map in the data folder for the window to open.
    pub fn build_system(&mut self, settings: &Path, wake: &Wake) -> Result<(), String> {
        let parts = system::sources(&self.group, &self.places, settings);
        if parts.len() < 2 {
            return Err(say("rgroup-system-map-needs-at", &[]));
        }
        let settings = settings.to_owned();
        let group = self.group.name.clone();
        let (tx, rx) = mpsc::channel();
        let wake = wake.clone();
        std::thread::spawn(move || {
            let _ = tx.send(make_system(&group, &parts, &settings));
            wake.now();
        });
        self.system = Some(rx);
        self.system_view = json!({"state": "building"});
        Ok(())
    }

    /// Only the still-current receiver can publish. The group lock also
    /// serializes publishers in other windows with group edits.
    fn publish(&self, pending: PendingMap) -> Result<Value, String> {
        let _lock = self.lock().map_err(|e| e.to_string())?;
        let group = Group::read(&self.group_file).map_err(|e| e.to_string())?;
        let places = Places::read(&self.places_file).map_err(|e| e.to_string())?;
        let sources = system::sources(&group, &places, &pending.settings);
        if group.name != self.group.name
            || group.repos != self.group.repos
            || system::current_revision(&sources)? != pending.revision
            || !pending.evidence.matches(&sources)
            || target_revision(&pending.target)? != pending.previous
        {
            return Err(say("rgroup-system-stale", &[]));
        }
        pending
            .temp
            .persist(&pending.target)
            .map_err(|e| say("rgroup-system-map-couldn-t", &[("e", &e)]))?;
        Ok(pending.view)
    }

    /// Takes in what the background finished. Returns whether anything changed.
    pub fn poll(&mut self) -> bool {
        let mut system_finished = false;
        if let Some(rx) = &self.system {
            match rx.try_recv() {
                Ok(made) => {
                    self.system = None;
                    system_finished = true;
                    self.system_view = match made.and_then(|pending| self.publish(pending)) {
                        Ok(view) => view,
                        Err(e) => json!({"state": "failed", "problem": e}),
                    };
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.system = None;
                    system_finished = true;
                    self.system_view = json!({"state": "failed", "problem": say("rgroup-system-map-thread-ended", &[])});
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let mut finished = false;
        let mut updates = None;
        for (name, status) in &mut self.status {
            let Some((_, rx)) = &status.busy else {
                continue;
            };
            let done = match rx.try_recv() {
                Ok(done) => done,
                Err(mpsc::TryRecvError::Empty) => continue,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Done::Checked(Err(say("ha-step-was-interrupted-unexpectedly", &[])))
                }
            };
            finished = true;
            status.busy = None;
            status.problem = None;
            match done {
                Done::Cloned(result, keep) => {
                    let (group, places) =
                        updates.get_or_insert_with(|| (self.group.clone(), self.places.clone()));
                    match result {
                        Ok(path) => {
                            places
                                .0
                                .insert(name.clone(), resolved(&path).unwrap_or(path));
                        }
                        Err(e) if keep => status.problem = Some(e),
                        Err(e) => {
                            group.remove(name);
                            self.problem = Some(e);
                        }
                    }
                }
                Done::Checked(Ok(standing)) => status.standing = Some(standing),
                Done::Checked(Err(e)) | Done::Pulled(Err(e)) => status.problem = Some(e),
                Done::Pulled(Ok(Pulled::UpToDate)) => {}
                Done::Pulled(Ok(Pulled::Moved { from, to })) => status.pulled = Some((from, to)),
            }
        }
        if let Some((group, places)) = updates
            && let Err(error) = self.save(group, places)
        {
            self.problem = Some(error);
        }
        if finished {
            self.look();
        }
        finished || system_finished
    }

    /// Whether this checkout is in the group as "map only": its code is not read.
    pub fn map_only(&self, repo: &Path) -> bool {
        self.holding(repo)
            .and_then(|name| self.group.repos.iter().find(|r| r.name == name))
            .is_some_and(|r| r.map_only)
    }

    /// Shows a repository's map only, without reading its code, or reads it again.
    pub fn set_map_only(&mut self, name: &str, on: bool) -> Result<(), String> {
        let mut group = self.group.clone();
        let repo = group
            .repos
            .iter_mut()
            .find(|r| r.name == name)
            .ok_or(say("rgroup-repository-isn-t-in-2", &[]))?;
        repo.map_only = on;
        self.save(group, self.places.clone())
    }

    /// The commits the last pull brought into this checkout, until the person has seen them.
    pub fn pulled_into(&self, repo: &Path) -> Option<(String, String)> {
        self.status.get(self.holding(repo)?)?.pulled.clone()
    }

    /// The person has seen what the last pull brought into this checkout.
    pub fn seen_pulled(&mut self, repo: &Path) {
        if let Some(name) = self.holding(repo).map(str::to_owned)
            && let Some(status) = self.status.get_mut(&name)
        {
            status.pulled = None;
        }
    }

    /// The repository a map's checkout belongs to, if it is in the group.
    fn holding(&self, repo: &Path) -> Option<&str> {
        let repo = resolved(repo).unwrap_or_else(|_| repo.to_owned());
        self.group
            .repos
            .iter()
            .find(|r| self.places.0.get(&r.name) == Some(&repo))
            .map(|r| r.name.as_str())
    }

    /// For the window: each repository, its colour and short name, the map to open, and where it stands. Paths are for
    /// opening only; the window does not show them.
    pub fn view(&self, open_repo: Option<&Path>, settings: &Path) -> Value {
        let current = open_repo.and_then(|r| self.holding(r));
        let repos: Vec<Value> = self
            .group
            .repos
            .iter()
            .map(|r| {
                let place = self.places.0.get(&r.name).filter(|p| p.is_dir());
                let empty = Status::default();
                let status = self.status.get(&r.name).unwrap_or(&empty);
                let (behind, ahead, alone) = match &status.standing {
                    Some(Standing::Tracking { behind, ahead }) => (*behind, *ahead, false),
                    _ => (0, 0, true),
                };
                json!({
                    "name": r.name, "short": r.short, "color": r.color, "url": r.url,
                    "here": place.is_some(), "repo": place, "map": place.and_then(|p| map_of(p, settings)),
                    "current": current == Some(r.name.as_str()),
                    "dirty": status.dirty, "behind": behind, "ahead": ahead, "alone": alone, "mapOnly": r.map_only,
                    "busy": status.busy.as_ref().map(|(work, _)| work.name()), "problem": status.problem,
                    "pulled": status.pulled.as_ref().map(|(from, to)| json!({"from": from, "to": to})),
                })
            })
            .collect();
        json!({
            "name": self.group.name, "repos": repos, "checkHourly": self.group.check_hourly,
            "problem": self.problem,
        })
    }
}

/// The worker writes a private candidate. It never replaces the visible map.
fn make_system(group: &str, parts: &[SystemPart], settings: &Path) -> Made {
    let folder = settings.with_file_name("system-map");
    let target = folder.join("arch-map.json");
    let previous = target_revision(&target)?;
    let mut maps = Vec::new();
    let mut names = Vec::new();
    let revision = system::revision(parts, |part| {
        let name = &part.name;
        let text = std::fs::read(&part.map)
            .map_err(|e| say("rgroup-s-map-can-t-2", &[("name", &name), ("e", &e)]))?;
        let bad = |e: serde_json::Error| say("rgroup-s-map-isn-t", &[("name", &name), ("e", &e)]);
        let map = serde_json::from_slice::<Value>(&text).map_err(bad)?;
        // A syntactically valid JSON scalar is not a map.
        <archmap_core::MapDocument as serde::Deserialize>::deserialize(&map).map_err(bad)?;
        maps.push(map);
        Ok(text)
    })?;
    let mut evidence = system::Evidence::default();
    for part in parts {
        if !part.map_only {
            names.push((part.name.clone(), evidence.scan(part)?));
        }
    }
    let system_parts: Vec<system::Part> = parts
        .iter()
        .zip(&maps)
        .map(|(part, map)| system::Part {
            name: &part.name,
            short: &part.short,
            map,
        })
        .collect();
    let unread: Vec<&str> = parts
        .iter()
        .filter(|p| p.map_only)
        .map(|p| p.name.as_str())
        .collect();
    let system::Composition {
        mut map,
        lost,
        maybe,
        connections,
    } = system::compose_scanned(group, &system_parts, &names);
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    map["repo"] = folder.to_string_lossy().into_owned().into();
    map["group_revision"] = json!(revision);
    map["connection_sources"] = json!(&evidence);
    let mut temp = tempfile::NamedTempFile::new_in(&folder).map_err(|e| e.to_string())?;
    serde_json::to_writer_pretty(&mut temp, &map).map_err(|e| e.to_string())?;
    temp.as_file().sync_all().map_err(|e| e.to_string())?;
    let view = json!({
        "state": "ready", "map": target, "repos": parts.len(),
        "links": connections, "maybe": maybe, "lost": lost, "mapOnly": unread,
    });
    Ok(PendingMap {
        temp,
        target,
        previous,
        evidence,
        settings: settings.to_owned(),
        revision,
        view,
    })
}

use archmap_infra::repo_group::file::map_of;

#[cfg(test)]
mod tests {
    use super::*;
    use archmap_infra::git as local;
    use std::fs;

    fn system_fixture() -> (tempfile::TempDir, PathBuf, RepoGroup) {
        let root = tempfile::tempdir().unwrap();
        let settings = root.path().join("workspace.json");
        let (gf, pf) = archmap_infra::repo_group::file::group_files(&settings);
        let mut group = Group::default();
        let mut places = Places::default();
        for name in ["web", "orders"] {
            let dir = root.path().join(name);
            fs::create_dir_all(dir.join("docs")).unwrap();
            fs::write(dir.join("docs/arch-map.json"),json!({"project":name,"stages":[{"id":"A","nodes":[{"id":"A1","title":"original"}]}]}).to_string()).unwrap();
            group.add(name, None);
            group.repos.last_mut().unwrap().map_only = true;
            places.0.insert(name.into(), dir);
        }
        group.write(&gf).unwrap();
        places.write(&pf).unwrap();
        let repos = RepoGroup::load_from(&settings);
        (root, settings, repos)
    }

    #[test]
    fn a_completed_system_scan_cannot_publish_after_its_map_was_replaced() {
        let (root, settings, mut group) = system_fixture();
        let target = root.path().join("system-map/arch-map.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(&target, "previous").unwrap();
        let (_, rx, wake) = Wake::channel();
        group.build_system(&settings, &wake).unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        let src = root.path().join("web/docs/arch-map.json");
        fs::write(
            &src,
            fs::read_to_string(&src)
                .unwrap()
                .replace("original", "modified"),
        )
        .unwrap();
        group.poll();
        assert_eq!(group.system_view["state"], "failed");
        assert_eq!(fs::read_to_string(target).unwrap(), "previous");
    }

    #[test]
    fn a_new_endpoint_cannot_publish_a_scan_that_saw_no_endpoints() {
        let (root, settings, mut group) = system_fixture();
        group.set_map_only("orders", false).unwrap();
        let (_, rx, wake) = Wake::channel();
        group.build_system(&settings, &wake).unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        fs::write(
            root.path().join("orders/api.py"),
            "@app.get('/orders')\ndef orders(): pass",
        )
        .unwrap();
        group.poll();
        assert_eq!(group.system_view["state"], "failed");
        assert!(!root.path().join("system-map/arch-map.json").exists());
    }

    #[test]
    fn an_edited_route_invalidates_a_queued_scan_even_if_the_map_did_not_change() {
        let (root, settings, mut group) = system_fixture();
        group.set_map_only("orders", false).unwrap();
        let path = root.path().join("orders/api.py");
        let original = "@app.get(\"/refunds\")\ndef refund():\n    return {}\n";
        fs::write(&path, original).unwrap();
        let (_, rx, wake) = Wake::channel();
        group.build_system(&settings, &wake).unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        fs::write(&path, original.replace("/refunds", "/payment")).unwrap();
        group.poll();
        assert_eq!(group.system_view["state"], "failed");
        assert!(!root.path().join("system-map/arch-map.json").exists());
    }

    #[test]
    fn a_removed_repository_invalidates_a_queued_system_result() {
        let (root, settings, mut group) = system_fixture();
        let (_, rx, wake) = Wake::channel();
        group.build_system(&settings, &wake).unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        group.remove("orders").unwrap();
        group.poll();
        assert_ne!(group.system_view["state"], "ready");
        assert!(!root.path().join("system-map/arch-map.json").exists());
    }

    #[test]
    fn an_older_window_cannot_overwrite_a_newer_system_map() {
        let (root, settings, mut group) = system_fixture();
        let target = root.path().join("system-map/arch-map.json");
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        let (_, rx, wake) = Wake::channel();
        group.build_system(&settings, &wake).unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        fs::write(&target, "another window").unwrap();
        group.poll();
        assert_eq!(group.system_view["state"], "failed");
        assert_eq!(fs::read_to_string(target).unwrap(), "another window");
    }

    #[test]
    fn importing_a_map_or_an_unnamed_member_cannot_report_a_successful_merge() {
        let tmp = tempfile::tempdir().unwrap();
        let mut g = RepoGroup::load_from(&tmp.path().join("state.json"));
        let file = tmp.path().join("shared.json");
        for wrong in [
            json!({"name":"wrong","stages":[]}),
            json!({"repos":[{"name":"  "}]}),
        ] {
            fs::write(&file, wrong.to_string()).unwrap();
            assert!(g.import(&file).is_err());
            assert!(!g.group_file.exists());
        }
    }

    #[test]
    fn two_distinct_origins_sharing_a_name_can_be_imported_exactly_once() {
        let tmp = tempfile::tempdir().unwrap();
        let mut g = RepoGroup::load_from(&tmp.path().join("state.json"));
        let file = tmp.path().join("shared.json");
        for org in ["one", "two", "two"] {
            let mut shared = Group::default();
            shared.add(
                "tools",
                Some(format!("https://example.invalid/{org}/tools.git")),
            );
            shared.write(&file).unwrap();
            g.import(&file).unwrap();
        }
        assert_eq!(g.group.repos.len(), 2);
        assert_eq!(g.group.repos[0].name, "tools");
        assert_eq!(g.group.repos[1].name, "tools-2");
        assert_ne!(g.group.repos[0].short, g.group.repos[1].short);
    }

    #[test]
    fn relative_import_with_a_name_collision_is_stable_after_reload() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = tmp.path().join("workspace.json");
        let file = tmp.path().join("shared.json");
        for (label, url) in [
            ("tools", "../one"),
            ("tools", "../two"),
            ("tools", "../two"),
            ("other", "../two"),
        ] {
            let mut shared = Group::default();
            shared.add(label, Some(url.into()));
            shared.write(&file).unwrap();
            RepoGroup::load_from(&settings).import(&file).unwrap();
        }
        let g = RepoGroup::load_from(&settings);
        let names: Vec<_> = g.group.repos.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names, ["tools", "tools-2", "other"]);
        g.export(&file).unwrap();
        assert!(!fs::read_to_string(&file).unwrap().contains("imported_name"));
    }

    #[test]
    fn uncertain_links_count_only_connections_visible_on_the_system_map() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = tmp.path().join("workspace.json");
        let mut parts = Vec::new();
        for name in ["web", "orders", "legacy"] {
            let repo = tmp.path().join(name);
            fs::create_dir_all(&repo).unwrap();
            let (file, text) = if name == "web" {
                (
                    "page.js",
                    "export async function show(id) {\n  return fetch(`/refunds/${id}`);\n}\n",
                )
            } else {
                (
                    "api.py",
                    "@app.get(\"/refunds/{refund_id}\")\ndef refund(refund_id):\n    return {}\n",
                )
            };
            fs::write(repo.join(file), text).unwrap();
            let map = repo.join("arch-map.json");
            let code = if name == "legacy" { "other.py" } else { file };
            fs::write(
                &map,
                json!({"project":name,"stages":[{"id":"A","nodes":[
                {"id":"A1","title":"test","code":[code]}]}]})
                .to_string(),
            )
            .unwrap();
            parts.push(SystemPart {
                repo,
                map,
                name: name.into(),
                short: name.into(),
                map_only: false,
            });
        }
        let made = make_system("shop", &parts, &settings).unwrap();
        assert_eq!(made.view["links"], 1);
        assert_eq!(made.view["lost"], 1);
        assert_eq!(made.view["maybe"], 1);
    }

    #[test]
    fn relative_local_origins_do_not_identify_a_shared_checkout() {
        let tmp = tempfile::tempdir().unwrap();
        let mut g = RepoGroup::load_from(&tmp.path().join("state.json"));
        let mut shared = Group::default();
        shared.add("tools", Some("../project".into()));
        let file = tmp.path().join("shared.json");
        shared.write(&file).unwrap();
        g.import(&file).unwrap();
        let local = tmp.path().join("local");
        fs::create_dir(&local).unwrap();
        local::run(&local, &["init", "-q"]).unwrap();
        local::run(&local, &["remote", "add", "origin", "../project"]).unwrap();
        g.add_folders(&[local.to_string_lossy().into_owned()])
            .unwrap();
        assert!(g.place_of("tools").is_none());
        assert!(g.place_of("local").is_some());
    }

    #[test]
    fn importing_requires_an_actual_group_file() {
        let tmp = tempfile::tempdir().unwrap();
        let mut g = RepoGroup::load_from(&tmp.path().join("state.json"));
        assert!(g.import(&tmp.path().join("missing.json")).is_err());
        assert!(!g.group_file.exists());
    }

    #[test]
    fn an_orphan_place_is_not_a_source_or_a_binding_for_a_later_import() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = tmp.path().join("state.json");
        let (_, places) = archmap_infra::repo_group::file::group_files(&settings);
        let mut stale = Places::default();
        stale.0.insert("orders".into(), tmp.path().to_owned());
        stale.write(&places).unwrap();
        let mut g = RepoGroup::load_from(&settings);
        assert!(g.place_of("orders").is_none());
        assert!(g.places().is_empty());
        let file = tmp.path().join("shared.json");
        let mut shared = Group::default();
        shared.add(
            "orders",
            Some("https://example.invalid/new/orders.git".into()),
        );
        shared.write(&file).unwrap();
        assert_eq!(g.import(&file).unwrap()["missing"], json!(["orders"]));
        assert!(RepoGroup::load_from(&settings).place_of("orders").is_none());
    }

    #[test]
    fn imports_keep_unique_system_map_prefixes() {
        let tmp = tempfile::tempdir().unwrap();
        let mut g = RepoGroup::load_from(&tmp.path().join("state.json"));
        for name in ["tools-old", "tools-new"] {
            let mut shared = Group::default();
            shared.add(name, None);
            let file = tmp.path().join("shared.json");
            shared.write(&file).unwrap();
            g.import(&file).unwrap();
        }
        assert_ne!(g.group.repos[0].short, g.group.repos[1].short);
    }

    #[test]
    fn adding_the_checkout_of_a_missing_member_keeps_the_shared_name() {
        let tmp = tempfile::tempdir().unwrap();
        let settings = tmp.path().join("state.json");
        let mut g = RepoGroup::load_from(&settings);
        let mut shared = Group::default();
        shared.add(
            "orders",
            Some("https://example.invalid/org/orders.git".into()),
        );
        let file = tmp.path().join("shared.json");
        shared.write(&file).unwrap();
        g.import(&file).unwrap();
        let local = tmp.path().join("checkout");
        fs::create_dir(&local).unwrap();
        local::run(&local, &["init", "-q"]).unwrap();
        local::run(
            &local,
            &[
                "remote",
                "add",
                "origin",
                "https://user@example.invalid/org/orders.git",
            ],
        )
        .unwrap();
        let outcome = g
            .add_folders(&[local.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(outcome["added"], json!(["orders"]));
        let read = RepoGroup::load_from(&settings);
        assert_eq!(read.group.repos.len(), 1);
        assert_eq!(
            read.place_of("orders").unwrap().0,
            resolved(&local).unwrap()
        );
    }

    #[test]
    fn a_late_clone_cannot_replace_a_new_repository_with_the_same_name() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let origin = root.join("original/tools");
        let other = root.join("other/tools");
        for path in [&origin, &other] {
            fs::create_dir_all(path).unwrap();
            local::run(path, &["init", "-q"]).unwrap();
        }
        let settings = root.join("state.json");
        let mut group = RepoGroup::load_from(&settings);
        let (_, rx, wake) = Wake::channel();
        let name = group
            .clone_into(origin.to_str().unwrap(), root, None, &wake)
            .unwrap();
        rx.recv_timeout(Duration::from_secs(15)).unwrap();
        assert!(root.join("tools/.git").exists());
        group.remove(&name).unwrap();
        group
            .add_folders(&[other.to_string_lossy().into_owned()])
            .unwrap();
        group.poll();
        let expected = resolved(&other).unwrap();
        assert_eq!(group.place_of(&name).unwrap().0, expected);
        assert_eq!(
            RepoGroup::load_from(&settings).place_of(&name).unwrap().0,
            expected
        );
    }

    #[test]
    fn saving_group_settings_does_not_erase_another_window_or_damaged_data() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join("state.json");
        let mut first = RepoGroup::load_from(&settings);
        let mut second = RepoGroup::load_from(&settings);
        first.set_hourly(true).unwrap();
        assert!(second.set_hourly(true).is_ok());
        let mut external = Group::read(&first.group_file).unwrap();
        external.add("tools", None);
        external.write(&first.group_file).unwrap();
        assert!(first.set_hourly(false).is_err());
        assert!(first.group.check_hourly);
        assert_eq!(Group::read(&first.group_file).unwrap(), external);
        fs::write(&first.group_file, b"{").unwrap();
        let mut broken = RepoGroup::load_from(&settings);
        assert!(broken.set_hourly(true).is_err());
        assert_eq!(fs::read(&first.group_file).unwrap(), b"{");
    }
}
