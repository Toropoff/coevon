//! A receipt belongs to the saved selection, not the rotating refusal log.
//! Capture the evidence under the writer lock before any file in the batch is allowed.
use super::{Options, Review, Selection, View, LISTED};
use crate::quick::clean;
use archmap_infra::{
    evidence::digest,
    i18n::{say, tr},
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

pub(crate) fn location(view: &View) -> Result<PathBuf, String> {
    archmap_infra::guide::index::local_file(view.ws, view.path, view.activity_root, "widened.jsonl")
}

pub(crate) fn bindings(view: &View) -> Result<PathBuf, String> {
    archmap_infra::guide::index::local_file(view.ws, view.path, view.activity_root, "widened.index")
}

// Keep the 1.4.0 row schema and limit ID intact. That client rewrites the whole
// journal on append, dropping rows it cannot associate with the selected features.
// Only fingerprints go in this index. They distinguish a receipt detached by a
// 1.3.2 reset (which leaves the journal alone) from an original 1.4.0 receipt.
pub(crate) fn read_bindings(text: Option<&str>) -> Result<BTreeSet<String>, String> {
    let values: BTreeSet<String> = text
        .map(serde_json::from_str)
        .transpose()
        .map(Option::unwrap_or_default)
        .map_err(|_| say("blocked-audit-damaged", &[]))?;
    if !values.iter().all(|hash| {
        hash.strip_prefix("sha256:").is_some_and(|h| {
            h.len() == 64 && h.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        })
    }) {
        return Err(say("blocked-audit-damaged", &[]));
    }
    Ok(values)
}

#[derive(Clone, Copy, clap::ValueEnum, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub(super) enum Source {
    Cli,
    Desktop,
}

#[derive(Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Approval {
    #[serde(skip)]
    legacy: bool,
    // Used only while installing the permission, never sent to a report or saved.
    #[serde(skip)]
    expected: String,
    limit: String,
    pub(super) at: i64,
    pub file: String,
    via: String,
    source: Source,
    #[serde(skip_serializing_if = "Option::is_none")]
    actor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    attempts: usize,
    tools: BTreeSet<String>,
    last_blocked_at: i64,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    event: String,
}

// A 1.3.2 hook rejects unknown selection fields. Keep the digest with the other
// local setup digests, under a key that can never be a repository-relative path.
// Resetting the limit with an old client also discards these bindings.
const BINDING_PREFIX: &str = "/approval/";

fn binding(file: &str) -> String {
    format!("{BINDING_PREFIX}{file}")
}

#[derive(Default)]
pub(crate) struct Journal {
    rows: Vec<Approval>,
    missing: Vec<String>,
    pub damaged: bool,
    pub detached: BTreeSet<String>,
}

impl Journal {
    /// Read complete rows independently. Never include the contents of an invalid
    /// row in a diagnostic: the Stop hook can forward it to another program.
    fn parse(selection: &Selection, bytes: &[u8], bindings: Option<&BTreeSet<String>>) -> Self {
        let limit = selection.limit_id();
        let mut journal = Self::default();
        let mut seen = BTreeSet::new();
        for line in bytes.split(|&b| b == b'\n').filter(|s| !s.is_empty()) {
            let Some(mut row) = serde_json::from_slice::<Approval>(line)
                .ok()
                .filter(Approval::valid)
            else {
                journal.damaged = true;
                continue;
            };
            let fingerprint = row.fingerprint();
            if !selection.added.contains(&row.file) || !selection.files.contains(&row.file) {
                // Journal preparation preceded the permission write. An interrupted batch
                // must not show up, and is dropped on the next successful approval.
                journal.detached.insert(fingerprint);
                continue;
            }
            match selection.setup.get(&binding(&row.file)) {
                Some(hash) if row.limit == limit && *hash == fingerprint => {
                    // Keep the independently verified row visible. Without its
                    // index entry a later legacy reset would lose its provenance.
                    journal.damaged |= !bindings.is_some_and(|set| set.contains(hash));
                }
                Some(_) => {
                    journal.damaged = true;
                    continue;
                }
                None if row.limit == limit
                    && bindings.is_some_and(|set| !set.contains(&fingerprint)) =>
                {
                    row.legacy = true
                }
                // A previous limit or an approval made by a different installation.
                None => {
                    journal.detached.insert(fingerprint);
                    continue;
                }
            }
            if !seen.insert(row.file.clone()) {
                journal.damaged = true;
                continue;
            }
            journal.rows.push(row);
        }
        // Only the files list grants authority. A partial selection must not turn a
        // bound receipt into a silent original grant, or report a revoked one.
        for name in selection
            .setup
            .keys()
            .filter_map(|key| key.strip_prefix(BINDING_PREFIX))
        {
            if !selection.added.contains(name) {
                journal.damaged = true;
                if selection.files.contains(name) {
                    journal.missing.push(name.to_owned());
                }
            }
        }
        for name in selection.added.difference(&seen) {
            if !selection.files.contains(name) {
                journal.damaged = true;
                continue;
            }
            journal.damaged |= selection.setup.contains_key(&binding(name));
            journal.missing.push(name.clone());
        }
        journal.missing.sort();
        journal
    }

    pub fn load(view: &View, selection: Option<&Selection>) -> Self {
        let Some(selection) = selection else {
            return Self::default();
        };
        let index = bindings(view)
            .and_then(|p| crate::setup::read_managed(&p))
            .and_then(|text| read_bindings(text.as_deref()));
        let rows = location(view).and_then(|p| crate::setup::read_managed_bytes(&p));
        let unreadable = index.is_err() || rows.is_err();
        let mut journal = Self::parse(
            selection,
            &rows.ok().flatten().unwrap_or_default(),
            index.as_ref().ok(),
        );
        if unreadable {
            journal.damaged = true;
        }
        if journal.rows.iter().any(|row| row.legacy) {
            if let Ok(Some(bytes)) = super::log(view) {
                journal.check_legacy_events(&bytes);
            }
        }
        journal
    }

    /// When 1.3.2 re-selects the same features it retires the refusals but knows
    /// nothing about 1.4.0 approvals. A different set of edit events for the
    /// same, now allowed file is evidence of that reset. An empty or rotated log
    /// alone proves nothing, so retain the historical label in that case.
    fn check_legacy_events(&mut self, bytes: &[u8]) {
        let mut edits = BTreeMap::<String, BTreeSet<(i64, String)>>::new();
        for attempt in super::attempts(bytes).filter_map(|(a, _)| a) {
            if attempt.locked_edit() {
                edits
                    .entry(attempt.file)
                    .or_default()
                    .insert((attempt.at, attempt.event));
            }
        }
        self.rows.retain(|row| {
            if row.legacy
                && edits
                    .get(&row.file)
                    .is_some_and(|ids| !ids.contains(&(row.last_blocked_at, row.event.clone())))
            {
                self.detached.insert(row.fingerprint());
                self.missing.push(row.file.clone());
                return false;
            }
            true
        });
        self.missing.sort();
    }

    pub fn has_activity(&self, since: i64) -> bool {
        self.damaged || !self.missing.is_empty() || self.rows.iter().any(|row| row.at >= since)
    }

    pub fn has_gaps(&self) -> bool {
        !self.missing.is_empty()
    }
}

/// Publish the fingerprints before the corresponding rows. Keep the previous
/// detached fingerprints for the one write where either log can be on disk.
/// No older generation accumulates: only rows still in the input log qualify.
pub(crate) fn prepare(
    view: &View,
    old: Option<&str>,
    index: Option<&str>,
    selection: &Selection,
    batch: &[Approval],
) -> Result<(String, String), String> {
    let bindings = read_bindings(index)?;
    let mut prior = Journal::parse(
        selection,
        old.unwrap_or_default().as_bytes(),
        Some(&bindings),
    );
    if prior.damaged {
        return Err(say("blocked-audit-damaged", &[]));
    }
    if prior.rows.iter().any(|row| row.legacy) {
        if let Some(bytes) = super::log(view)? {
            prior.check_legacy_events(&bytes);
        }
    }
    let mut fingerprints = prior.detached;
    let mut lines = String::new();
    for receipt in prior.rows.iter().chain(batch) {
        let line = serde_json::to_string(receipt).map_err(|e| e.to_string())?;
        if !receipt.legacy {
            fingerprints.insert(digest(line.as_bytes()));
        }
        lines.push_str(&line);
        lines.push('\n');
    }
    let index = serde_json::to_string(&fingerprints).map_err(|e| e.to_string())?;
    Ok((index, lines))
}

pub(super) fn reason(text: &str) -> Result<String, String> {
    let note = text.trim();
    if note.is_empty() || note.chars().count() > 240 || clean(text) != text {
        return Err(say("blocked-reason-invalid", &[]));
    }
    Ok(note.to_owned())
}

impl Review {
    pub(super) fn approvals(
        &self,
        view: &View,
        selection: &Selection,
        options: &Options,
    ) -> Result<Vec<Approval>, String> {
        let at = chrono::Utc::now().timestamp();
        let limit = selection.limit_id();
        // A local account label, not a verified identity. Never take it from the project's Git config.
        let actor = std::env::var(if cfg!(windows) { "USERNAME" } else { "USER" })
            .ok()
            .filter(|s| !s.trim().is_empty() && s.len() <= 256 && clean(s) == *s);
        options
            .allow
            .iter()
            .map(|file| {
                let Some(handle) = self.editable(view, file) else {
                    return Err(say("blocked-not-offered", &[("file", file)]));
                };
                let expected = self
                    .offer(file, handle)
                    .ok_or_else(super::changed)?
                    .expected;
                if options
                    .expected
                    .as_ref()
                    .is_some_and(|prior| prior != &expected)
                {
                    return Err(super::changed());
                }
                // Create, delete and move attempts remain pending. Only the edits
                // qualify this approval, even when the review included both.
                let seen = &self.files[file].edits;
                Ok(Approval {
                    legacy: false,
                    expected,
                    limit: limit.clone(),
                    at,
                    file: file.clone(),
                    via: self.joined[file].clone(),
                    source: options.source.unwrap_or(Source::Cli),
                    actor: actor.clone(),
                    reason: options.reason.clone(),
                    attempts: seen.count,
                    tools: seen.tools.clone(),
                    last_blocked_at: seen.at,
                    event: seen.event.clone(),
                })
            })
            .collect()
    }
}

#[derive(PartialEq)]
struct FileStamp {
    identity: Option<[u64; 2]>,
    length: u64,
    modified: Option<std::time::SystemTime>,
}

impl FileStamp {
    fn read(handle: &std::fs::File) -> Result<Self, String> {
        let meta = handle.metadata().map_err(|_| super::changed())?;
        Ok(Self {
            identity: archmap_infra::scope::handle_identity(handle)
                .map_err(|_| super::changed())?,
            length: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

#[test]
fn a_saved_copy_is_not_the_file_still_open_for_review() {
    use std::fs;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("price.rs");
    fs::write(&path, b"first").unwrap();
    let file = fs::File::open(&path).unwrap();
    let before = FileStamp::read(&file).unwrap();
    fs::rename(&path, dir.path().join("previous")).unwrap();
    let copy = fs::File::create(&path).unwrap();
    copy.set_len(before.length).unwrap();
    copy.set_modified(before.modified.unwrap()).unwrap();
    drop(copy);
    let saved = FileStamp::read(&fs::File::open(&path).unwrap()).unwrap();
    assert_eq!(before.length, saved.length);
    assert_eq!(before.modified, saved.modified);
    assert!(before == FileStamp::read(&file).unwrap());
    assert!(before != saved);
}

/// A sharing violation can delay the final replace. The map, linked code or
/// target bytes might have changed while the prepared audit files were on disk.
pub(crate) fn recheck(view: &View, batch: &[Approval]) -> Result<(), String> {
    let selection = Selection::load(view)?.ok_or_else(super::changed)?;
    let names = batch.iter().map(|a| a.file.clone()).collect::<Vec<_>>();
    let current = super::review(view, &selection, 0, &names)?.ok_or_else(super::changed)?;
    let mut checked = Vec::with_capacity(batch.len());
    for receipt in batch {
        let file = &receipt.file;
        let handle = current.editable(view, file).ok_or_else(super::changed)?;
        checked.push((receipt, FileStamp::read(&handle)?));
        let offer = current.offer(file, handle).ok_or_else(super::changed)?;
        if offer.expected != receipt.expected {
            return Err(super::changed());
        }
    }
    // Editors can rename an open file and save another one at its old path.
    // Reopen every name after the last long read, including early batch members.
    for (receipt, stamp) in checked {
        let file = &receipt.file;
        let handle = current.editable(view, file).ok_or_else(super::changed)?;
        if FileStamp::read(&handle)? != stamp
            || (stamp.identity.is_none()
                && current
                    .offer(file, handle)
                    .ok_or_else(super::changed)?
                    .expected
                    != receipt.expected)
        {
            return Err(super::changed());
        }
    }
    Ok(())
}

impl Approval {
    // Validate unbound legacy records too. A row may be valid JSON while
    // containing data no supported writer could have emitted.
    fn valid(&self) -> bool {
        super::valid_time(self.at)
            && super::valid_time(self.last_blocked_at)
            && super::valid_event(&self.event)
            && self.attempts > 0
            && !self.tools.is_empty()
            && self.tools.iter().all(|tool| super::known_tool(tool))
            && self
                .actor
                .as_deref()
                .is_none_or(|s| !s.trim().is_empty() && s.len() <= 256 && clean(s) == s)
            && self.reason.as_deref().is_none_or(|s| reason(s).is_ok())
    }

    fn fingerprint(&self) -> String {
        digest(&serde_json::to_vec(self).expect("serializable approval"))
    }

    pub(crate) fn bind(&self, selection: &mut Selection) {
        selection
            .setup
            .insert(binding(&self.file), self.fingerprint());
    }

    /// All three desktop clients and the report use the language of the reader, not the approver.
    fn detail(&self) -> String {
        let time = chrono::DateTime::from_timestamp(self.at, 0)
            .map(|t| t.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_else(|| self.at.to_string());
        let source = match self.source {
            Source::Cli => "blocked-source-cli",
            Source::Desktop => "blocked-source-desktop",
        };
        let mut parts = vec![time, say(source, &[])];
        if self.legacy {
            parts.push(say("blocked-audit-legacy", &[]));
        }
        if let Some(actor) = &self.actor {
            parts.push(tr("blocked-actor", &[("name", clean(actor).into())]));
        }
        parts.push(tr(
            "viewer-blocked-via",
            &[("name", clean(&self.via).into())],
        ));
        let tools = self
            .tools
            .iter()
            .map(|s| clean(s))
            .collect::<Vec<_>>()
            .join(&say("list-sep", &[]));
        parts.push(say(
            "blocked-prior-edits",
            &[("count", &self.attempts), ("tools", &tools)],
        ));
        if let Some(reason) = &self.reason {
            parts.push(tr("blocked-reason", &[("reason", clean(reason).into())]));
        }
        parts.join("  · ")
    }
}

/// Keep approvals visible even when the last pending file was allowed or the refusals were cleared.
pub(super) fn include(
    answer: &mut Value,
    approvals: &Journal,
    since: i64,
    display: impl Fn(&str) -> String,
) {
    let receipts = approvals.rows.iter().rev().filter(|a| a.at >= since);
    let mut count = 0;
    let mut rows = Vec::new();
    for receipt in receipts {
        count += 1;
        if rows.len() < LISTED {
            let mut row = json!(receipt);
            if receipt.legacy {
                row["legacy"] = true.into();
            }
            row["file"] = display(&receipt.file).into();
            row["detail"] = receipt.detail().into();
            rows.push(row);
        }
    }
    answer["widened"] = rows.into();
    answer["widenedCount"] = count.into();
    if approvals.damaged {
        answer["auditIncomplete"] = true.into();
        answer["auditWarning"] = say("blocked-audit-damaged", &[]).into();
        for row in answer["blocked"]
            .get_mut("connected")
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            row["canAllow"] = false.into();
            if let Some(fields) = row.as_object_mut() {
                fields.remove("expected");
                fields.remove("draftKey");
            }
        }
    }
    if !approvals.missing.is_empty() {
        let count = approvals.missing.len();
        let missing: Vec<_> = approvals
            .missing
            .iter()
            .take(LISTED)
            .map(|file| display(file))
            .collect();
        let words = say("blocked-audit-missing", &[("count", &count)]);
        let names = missing
            .iter()
            .take(8)
            .map(|file| clean(file))
            .collect::<Vec<_>>()
            .join(&say("list-sep", &[]));
        let warning = answer["auditWarning"].as_str().unwrap_or_default();
        answer["auditWarning"] = format!("{warning} {words} {names}").trim().into();
        answer["unrecorded"] = missing.into();
        answer["unrecordedCount"] = count.into();
    }
}

/// The Stop hook needs to notice an approval even if it changed no project files.
pub(crate) fn latest(view: &View) -> Option<String> {
    let selection = match Selection::load(view) {
        Ok(selection) => selection?,
        Err(_) => return Some("selection-unavailable".into()),
    };
    let approvals = Journal::load(view, Some(&selection));
    let last = approvals.rows.last().map(Approval::fingerprint);
    if approvals.damaged || approvals.has_gaps() {
        // Undated grants are current state, never invented events. Announce a
        // change to that state only once, without sending paths to the caller.
        Some(digest(
            &serde_json::to_vec(&(last, approvals.damaged, &approvals.missing)).ok()?,
        ))
    } else {
        last
    }
}
