//! Follow atomic file replacements as well as ordinary saves, retaining the user's view and drafts.
use crate::{Session, project::Project, wake::Wake};
use archmap_infra::i18n::say;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::{Duration, Instant, SystemTime},
};

pub struct Watcher {
    updates: mpsc::Receiver<(String, Result<Project, String>)>,
    proposal: mpsc::Receiver<()>,
    review: Arc<AtomicU64>,
    _shutdown: mpsc::Sender<()>,
}

const POLL_INTERVAL: Duration = Duration::from_millis(650);
const VERIFY_INTERVAL: Duration = Duration::from_secs(12);

#[derive(Clone, PartialEq)]
struct Stamp {
    time: SystemTime,
    size: u64,
}

/// Only inspect metadata in the background. The host never reads the account
/// label or the reason, and clients fetch a fresh review only when needed.
fn review_stamps(files: &[Option<PathBuf>]) -> Vec<Option<Stamp>> {
    let mut stamps = Vec::new();
    for file in files {
        let meta = file
            .as_ref()
            .and_then(|path| fs::symlink_metadata(path).ok());
        if stamps.is_empty() && meta.is_none() {
            break;
        }
        stamps.push(meta.and_then(|m| {
            Some(Stamp {
                time: m.modified().ok()?,
                size: m.len(),
            })
        }));
    }
    stamps
}

fn stamp(path: &Path) -> Option<Stamp> {
    let m = fs::metadata(path).ok()?;
    Some(Stamp {
        time: m.modified().ok()?,
        size: m.len(),
    })
}

fn changed(
    path: &Path,
    requested: Option<&Path>,
    previous: &str,
) -> Result<Option<Project>, String> {
    let raw = fs::read(path).map_err(|e| e.to_string())?;
    if archmap_infra::map_edit::revision(path, &raw)? == previous {
        return Ok(None);
    }
    Project::open_bound(path, requested).map(Some)
}

impl Watcher {
    pub fn review_version(&self) -> u64 {
        self.review.load(Ordering::Acquire)
    }

    pub fn proposal_changed(&self) -> bool {
        self.proposal.try_recv().is_ok()
    }

    fn start(p: &Project, wake: Wake) -> Self {
        let (stop_tx, stop_rx) = mpsc::channel();
        let (tx, rx) = mpsc::channel();
        let path: PathBuf = p.path.clone();
        let requested = p.requested_repo.clone();
        let mut rev = p.revision.clone();
        // A map update an agent hands in beside the map wakes the host too; the session reads it.
        let proposal = archmap_infra::map_update::proposal_path(&path);
        // The initial signal covers a proposal which was already there.
        // One later signal is enough, since the receiver reads current bytes.
        let mut previous_update = stamp(&proposal);
        let (notify, pending) = mpsc::sync_channel(1);
        let _ = notify.try_send(());
        let ws = p.binding();
        let review = Arc::new(AtomicU64::new(0));
        let revision = review.clone();
        std::thread::spawn(move || {
            use archmap_infra::guide::index::{REVIEW_FILES, local_file};
            let resolve = || REVIEW_FILES.map(|name| local_file(&ws, &path, None, name).ok());
            let mut files = resolve();
            let mut previous_review = Vec::new();
            let mut previous_stamp = None;
            let mut last_hash = Instant::now();
            let mut last_error = None;
            while let Err(mpsc::RecvTimeoutError::Timeout) = stop_rx.recv_timeout(POLL_INTERVAL) {
                // A temporarily inaccessible or redirected file at startup
                // must not prevent the watcher noticing a later repair.
                if files.iter().any(Option::is_none) {
                    files = resolve();
                }
                let current_review = review_stamps(&files);
                if current_review != previous_review {
                    previous_review = current_review;
                    revision.fetch_add(1, Ordering::Release);
                    wake.now();
                }
                let update = stamp(&proposal);
                // A proposal can change without a new size or timestamp,
                // just like the map. Recheck even in an otherwise idle host.
                let verify = last_hash.elapsed() >= VERIFY_INTERVAL;
                if update != previous_update || (verify && update.is_some()) {
                    previous_update = update;
                    if notify.try_send(()).is_ok() {
                        wake.now();
                    }
                }
                let now = stamp(&path);
                // Some editors preserve both size and mtime. Periodically check bytes even then.
                if now == previous_stamp && last_error.is_none() && !verify {
                    continue;
                }
                previous_stamp = now;
                last_hash = Instant::now();
                let base = rev.clone();
                let result = match changed(&path, requested.as_deref(), &rev) {
                    Ok(Some(project)) => {
                        rev = project.revision.clone();
                        last_error = None;
                        Ok(project)
                    }
                    Ok(None) if last_error.take().is_some() => {
                        Project::open_bound(&path, requested.as_deref())
                    }
                    Ok(None) => continue,
                    Err(e) => {
                        if last_error.as_ref() == Some(&e) {
                            continue;
                        }
                        last_error = Some(e.clone());
                        Err(e)
                    }
                };
                if tx.send((base, result)).is_err() {
                    break;
                }
                wake.now();
            }
        });
        Self {
            updates: rx,
            proposal: pending,
            review,
            _shutdown: stop_tx,
        }
    }
}

// A reload carries the current drafts, task list and other per-checkout state
// forward. Only an explicit project open is allowed to change that binding.
fn same_workspace(current: &Project, next: &Project) -> bool {
    current.key == next.key && current.repo == next.repo && current.source == next.source
}

pub fn poll(s: &mut Session) {
    let Some(current) = &s.project else {
        return;
    };
    let watch = s
        .watcher
        .get_or_insert_with(|| Watcher::start(current, s.wake.clone()));
    let Ok((base, update)) = watch.updates.try_recv() else {
        return;
    };
    if base != current.revision {
        s.watcher = None;
        s.wake.now();
        return;
    }
    match update {
        Err(e) => s.notice = say("map-watch-outside-change-can-t", &[("e", &e)]),
        Ok(next) => {
            if !same_workspace(current, &next) {
                s.error = say("map-watch-outside-change-switched-map", &[]);
                return;
            }
            if next.revision == current.revision {
                return;
            }
            let evidence = s.decision_evidence.load_main(&next);
            crate::checks::discard_trial(s);
            s.replace_map(next);
            s.notice = say("map-watch-loaded-map-changed-outside", &[]);
            if evidence.is_err() {
                s.notice
                    .push_str(&say("map-watch-map-activity-waiting-for", &[]));
            }
        }
    }
}

/// Reads the map again right after the host itself wrote it (a reviewed draft, a taken map update), so the next action
/// works on what is on disk instead of waiting for the watcher's next look. The watcher starts over from this revision.
pub fn reload(s: &mut Session) -> Result<(), String> {
    let Some(current) = &s.project else {
        return Ok(());
    };
    let next = Project::open_bound(&current.path, current.requested_repo.as_deref())?;
    if !same_workspace(current, &next) {
        return Err(say("map-watch-outside-change-switched-map", &[]));
    }
    if next.revision == current.revision {
        return Ok(());
    }
    let _ = s.decision_evidence.load_main(&next);
    crate::checks::discard_trial(s);
    s.replace_map(next);
    s.watcher = None;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    #[test]
    fn a_synchronous_reload_cannot_transfer_pending_edits_to_another_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("map.json");
        fs::create_dir(tmp.path().join("other")).unwrap();
        let write = |root: &str| {
            let doc = json!({"project":"demo", "root":root, "stages":[]});
            fs::write(&file, doc.to_string()).unwrap();
        };
        write(".");
        let mut session = Session::new(Wake::channel().2);
        let original = Project::open(&file).unwrap();
        let source = original.source.clone();
        session.project = Some(original);
        session.prefs.chat.draft = "pending".into();
        write("other");
        assert!(reload(&mut session).is_err());
        assert_eq!(session.project.as_ref().unwrap().source, source);
        assert_eq!(session.prefs.chat.draft, "pending");
        write(".");
        reload(&mut session).unwrap();
    }

    #[test]
    fn replacement_invalid_intermediate_and_return_to_original_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("arch-map.json");
        let make = |title: &str| {
            serde_json::to_vec(&json!({"project":"test","root":".","stages":[{"id":"A","nodes":[{"id":"A1","title":title}]}]})).unwrap()
        };
        let old = make("旧");
        fs::write(&path, &old).unwrap();
        let p = Project::open_bound(&path, Some(temp.path())).unwrap();
        assert!(
            changed(&path, Some(temp.path()), &p.revision)
                .unwrap()
                .is_none()
        );
        fs::write(&path, "{").unwrap();
        assert!(changed(&path, Some(temp.path()), &p.revision).is_err());
        fs::write(&path, make("新")).unwrap();
        let next = changed(&path, Some(temp.path()), &p.revision)
            .unwrap()
            .unwrap();
        assert_eq!(next.doc.nodes().next().unwrap().title, "新");
        fs::write(&path, old).unwrap();
        assert_eq!(
            changed(&path, Some(temp.path()), &next.revision)
                .unwrap()
                .unwrap()
                .revision,
            p.revision
        );
    }
}
