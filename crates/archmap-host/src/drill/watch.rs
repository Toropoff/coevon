//! What is being changed, for the marks below the map and the changes page: the open checkout and each running task's
//! worktree, looked at with Git off the main loop every few seconds, and at once when a task starts or ends.
use crate::Session;
use archmap_infra::{changes, tree_watch::TreeWatch};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

/// How long a look at what is being changed is reused before Git is asked again, at least; a repository where Git takes
/// long is asked less often (five times as long as the last look took, up to a minute), so watching never keeps it busy.
const CHANGES_FOR: Duration = Duration::from_secs(3);
const CHANGES_AT_MOST: Duration = Duration::from_secs(60);

/// Lines being changed, by repository-relative file, as inclusive ranges, each with where the change is: "work" for
/// anything not yet committed in the open checkout, whoever wrote it, and "task" for a running Coevon task's worktree.
pub type Changes = HashMap<String, Vec<(u64, u64, &'static str)>>;

/// Where to look for changes: the open checkout, and each running task's worktree with the commit it was sent out from.
#[derive(Clone, PartialEq, Eq)]
pub struct Places {
    pub(super) repo: PathBuf,
    pub(super) tasks: Vec<(PathBuf, String)>,
}

pub fn places(s: &Session, repo: &Path) -> Places {
    let running = s.work.running();
    let mut tasks: Vec<_> = match &s.tasks {
        Ok(listing) => running
            .iter()
            .filter_map(|r| listing.card(r.id))
            .filter(|card| card.work.main == repo)
            .map(|card| (card.work.repo.to_path_buf(), card.work.base.to_string()))
            .collect(),
        Err(_) => Vec::new(),
    };
    tasks.sort_unstable();
    Places {
        repo: repo.to_owned(),
        tasks,
    }
}

#[derive(Debug, Default)]
pub(super) struct Scan {
    pub changes: Changes,
    pub checkout_problem: Option<String>,
    pub task_problem: Option<String>,
}

/// The Changes page depends only on the open checkout. A task may be
/// removed mid-scan, so keep successes and retry incomplete scans.
pub(super) fn scan(places: &Places) -> Scan {
    let mut out = Scan::default();
    let mut add = |kind: &'static str, ranges: changes::Ranges| {
        for (file, list) in ranges {
            out.changes
                .entry(file)
                .or_default()
                .extend(list.into_iter().map(|(a, b)| (a, b, kind)));
        }
    };
    match places.repo.join(".git").try_exists() {
        Ok(false) if places.repo.is_dir() => {} // A plain folder is supported too.
        Ok(_) => match changes::try_uncommitted(&places.repo) {
            Ok(lines) => add("work", lines),
            Err(error) => out.checkout_problem = Some(error),
        },
        Err(error) => out.checkout_problem = Some(error.to_string()),
    }
    for (worktree, base) in &places.tasks {
        match changes::working_since(worktree, base) {
            Ok(found) => add("task", found.lines),
            Err(error) => {
                out.task_problem.get_or_insert(error);
            }
        }
    }
    out
}

/// What is being changed, looked at in the background when something in the checkout (or a running task's worktree)
/// changed, at most every few seconds, and at once when a task starts or ends. The system tells when a folder changes,
/// so a window left open on a quiet project asks Git nothing. Git runs off the main loop, so nothing waits for it.
#[derive(Default)]
pub struct Watch {
    latest: Arc<Changes>,
    pending: Option<mpsc::Receiver<(Scan, Duration)>>,
    asked: Option<(Instant, Places)>,
    problem: Option<String>,
    task_problem: Option<String>,
    /// How long the last look took.
    took: Duration,
    /// The folders being watched; None for one that cannot be, which is then looked at every few seconds.
    folders: Vec<(PathBuf, Option<TreeWatch>)>,
    /// Something changed since the last look.
    changed: Arc<AtomicBool>,
}

impl Watch {
    /// `places` is None while no project is open.
    pub fn poll(&mut self, places: Option<Places>, wake: &crate::wake::Wake) {
        let Some(places) = places else {
            if self.asked.is_some() {
                *self = Self::default();
            }
            return;
        };
        // Drop the old receiver *before* looking at its queue. Even two projects
        // with no tasks have distinct results, as do two bases of one worktree.
        if self
            .asked
            .as_ref()
            .is_none_or(|(_, previous)| previous != &places)
        {
            self.pending = None;
            self.latest = Arc::default();
            self.problem = None;
            self.task_problem = None;
            self.asked = None;
            self.took = Duration::ZERO;
            self.follow(&places, wake);
        }
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok((result, took)) => {
                    self.pending = None;
                    self.took = took;
                    self.problem = result.checkout_problem;
                    self.task_problem = result.task_problem;
                    if self.problem.is_some() || self.task_problem.is_some() {
                        self.changed.store(true, Ordering::Release);
                    }
                    if *self.latest != result.changes {
                        self.latest = Arc::new(result.changes);
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.changed.store(true, Ordering::Release);
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        let blind = self.folders.iter().any(|(_, w)| w.is_none());
        let wanted = self.changed.load(Ordering::Acquire) || blind;
        let due = self
            .asked
            .as_ref()
            .is_none_or(|(at, _)| wanted && at.elapsed() >= self.every());
        if self.pending.is_some() || !due {
            return;
        }
        self.changed.store(false, Ordering::Release);
        self.asked = Some((Instant::now(), places.clone()));
        let (tx, rx) = mpsc::channel();
        let wake = wake.clone();
        std::thread::spawn(move || {
            let started = Instant::now();
            let found = scan(&places);
            let _ = tx.send((found, started.elapsed()));
            wake.now();
        });
        self.pending = Some(rx);
    }

    fn every(&self) -> Duration {
        (self.took * 5).clamp(CHANGES_FOR, CHANGES_AT_MOST)
    }

    pub fn latest(&self) -> Arc<Changes> {
        self.latest.clone()
    }

    pub fn problem(&self) -> Option<&str> {
        self.problem.as_deref()
    }

    pub(super) fn marks_problem(&self) -> Option<&str> {
        self.problem().or(self.task_problem.as_deref())
    }

    /// Watches the checkout and each running task's worktree, and stops watching what is no longer among them.
    fn follow(&mut self, places: &Places, wake: &crate::wake::Wake) {
        let mut wanted: Vec<&PathBuf> = vec![&places.repo];
        wanted.extend(places.tasks.iter().map(|(worktree, _)| worktree));
        self.folders.retain(|(dir, _)| wanted.contains(&dir));
        for dir in wanted {
            if self.folders.iter().any(|(d, _)| d == dir) {
                continue;
            }
            let (flag, wake) = (self.changed.clone(), wake.clone());
            let watch = TreeWatch::start(dir, move || {
                flag.store(true, Ordering::Release);
                wake.now();
            });
            self.folders.push((dir.clone(), watch));
        }
    }

    /// When to look again: soon after something changed (no sooner than the last look allows), or every few seconds
    /// for a folder that cannot be watched. Nothing while all is quiet.
    pub fn next_tick(&self) -> Option<Duration> {
        let wanted =
            self.changed.load(Ordering::Acquire) || self.folders.iter().any(|(_, w)| w.is_none());
        match (&self.asked, &self.pending) {
            (Some((at, _)), None) if wanted => Some(self.every().saturating_sub(at.elapsed())),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn switching_checkouts_discards_cached_and_late_results_even_without_tasks() {
        let tmp = tempfile::tempdir().unwrap();
        let places = |name: &str| Places {
            repo: tmp.path().join(name),
            tasks: Vec::new(),
        };
        let old = Changes::from([("old.py".to_owned(), vec![(1, 1, "work")])]);
        let (tx, rx) = mpsc::channel();
        tx.send((
            Scan {
                changes: old.clone(),
                ..Default::default()
            },
            Duration::from_secs(10),
        ))
        .unwrap();
        let mut watch = Watch {
            asked: Some((Instant::now(), places("previous"))),
            pending: Some(rx),
            latest: Arc::new(old),
            ..Default::default()
        };
        let (_, _, wake) = crate::wake::Wake::channel();
        let new = places("new");
        std::fs::create_dir(&new.repo).unwrap();
        watch.poll(Some(new.clone()), &wake);
        assert!(watch.latest().is_empty());
        assert!(watch.pending.is_some());
        assert!(watch.asked.as_ref().unwrap().1 == new);
        assert_eq!(watch.every(), CHANGES_FOR);
        watch.poll(None, &wake);
        assert!(watch.pending.is_none() && watch.folders.is_empty());
    }

    #[test]
    fn a_failed_scan_is_visible_and_schedules_a_retry() {
        let places = Places {
            repo: PathBuf::from("repo"),
            tasks: Vec::new(),
        };
        let (tx, rx) = mpsc::channel();
        tx.send((
            Scan {
                checkout_problem: Some("broken index".into()),
                ..Default::default()
            },
            Duration::ZERO,
        ))
        .unwrap();
        let mut watch = Watch {
            asked: Some((Instant::now(), places.clone())),
            pending: Some(rx),
            ..Default::default()
        };
        let (_, _, wake) = crate::wake::Wake::channel();
        watch.poll(Some(places), &wake);
        assert_eq!(watch.problem(), Some("broken index"));
        assert!(watch.next_tick().is_some());
    }

    #[test]
    fn a_task_error_retries_without_failing_the_checkout() {
        let places = Places {
            repo: "repo".into(),
            tasks: vec![],
        };
        let (tx, rx) = mpsc::channel();
        let changes = Changes::from([("work.py".into(), vec![(1, 2, "work")])]);
        tx.send((
            Scan {
                changes: changes.clone(),
                task_problem: Some("gone".into()),
                ..Default::default()
            },
            Duration::ZERO,
        ))
        .unwrap();
        let mut watch = Watch {
            asked: Some((Instant::now(), places.clone())),
            pending: Some(rx),
            ..Default::default()
        };
        let (_, _, wake) = crate::wake::Wake::channel();
        watch.poll(Some(places), &wake);
        assert_eq!(watch.problem(), None);
        assert_eq!(watch.marks_problem(), Some("gone"));
        assert_eq!(*watch.latest(), changes);
        assert!(watch.next_tick().is_some());
    }
}
