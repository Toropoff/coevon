//! A receipt belongs to the saved selection, not the rotating refusal log.
//! Capture the evidence under the writer lock before any file in the batch is allowed.
use super::{Options, Review, Selection, View, LISTED};
use crate::quick::clean;
use archmap_infra::i18n::{say, tr};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeSet, path::PathBuf};

pub(crate) fn location(view: &View) -> Result<PathBuf, String> {
    archmap_infra::guide::index::local_file(view.ws, view.path, view.activity_root, "widened.jsonl")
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

/// The journal is installed first. If the writer is killed between the two replacements,
/// only files actually added to the saved limit have a committed receipt. The next write
/// drops any unfinished batch. A legacy hook may also have reset the limit on its own.
fn committed(text: &str, selection: &Selection) -> Result<Vec<Approval>, String> {
    let limit = selection.limit_id();
    let mut result = Vec::new();
    for line in text.lines() {
        let row: Approval =
            serde_json::from_str(line).map_err(|e| format!("widened.jsonl: {e}"))?;
        if row.limit == limit
            && selection.added.contains(&row.file)
            && selection.files.contains(&row.file)
        {
            result.push(row);
        }
    }
    Ok(result)
}

pub(crate) fn load(view: &View, selection: Option<&Selection>) -> Result<Vec<Approval>, String> {
    let Some(selection) = selection.filter(|s| !s.added.is_empty()) else {
        return Ok(Vec::new());
    };
    let text = crate::setup::read_managed(&location(view)?)?;
    committed(text.as_deref().unwrap_or_default(), selection)
}

pub(crate) fn append(
    old: Option<&str>,
    selection: &Selection,
    batch: &[Approval],
) -> Result<String, String> {
    let prior = committed(old.unwrap_or_default(), selection)?;
    let mut lines = String::new();
    for receipt in prior.iter().chain(batch) {
        lines.push_str(&serde_json::to_string(receipt).map_err(|e| e.to_string())?);
        lines.push('\n');
    }
    Ok(lines)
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
                if !self.can_allow(view, file) {
                    return Err(say("blocked-not-offered", &[("file", file)]));
                }
                let seen = &self.files[file];
                Ok(Approval {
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

impl Approval {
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
pub(crate) fn include(answer: &mut Value, approvals: &[Approval], since: i64) {
    let receipts = approvals.iter().rev().filter(|a| a.at >= since);
    let mut count = 0;
    let mut rows = Vec::new();
    for receipt in receipts {
        count += 1;
        if rows.len() < LISTED {
            let mut row = json!(receipt);
            row["detail"] = receipt.detail().into();
            rows.push(row);
        }
    }
    answer["widened"] = rows.into();
    answer["widenedCount"] = count.into();
}

/// The Stop hook needs to notice an approval even if it changed no project files.
pub(crate) fn latest(view: &View) -> Option<String> {
    let selection = Selection::load(view).ok()??;
    let approvals = load(view, Some(&selection)).ok()?;
    let last = approvals.last()?;
    Some(archmap_infra::evidence::digest(
        &serde_json::to_vec(last).ok()?,
    ))
}
