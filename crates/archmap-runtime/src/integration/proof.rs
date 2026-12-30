use super::{content, git, Worktree};
use archmap_infra::i18n::say;
use serde::{Deserialize, Serialize};
/// The accepted material can be fast-forwarded after the user commits it in an IDE.
/// Tree identity covers modes and entries; raw hashes cover materialized bytes and filters.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AcceptedTree {
    pub(super) tree: String,
    #[serde(default)]
    external_digest: Option<String>,
    files: Vec<(String, Option<String>)>,
}
impl AcceptedTree {
    pub(crate) fn capture(w: &Worktree) -> Result<Self, String> {
        let files = w.changed_files()?;
        Ok(Self {
            tree: w.tree_object()?,
            external_digest: (!w.map.starts_with(&w.repo))
                .then(|| git::digest_file(&w.map))
                .transpose()?,
            files: content(&w.repo, &files)?,
        })
    }
    pub(crate) fn matches_commit(&self, w: &Worktree, tip: &str) -> Result<bool, String> {
        if !w.map.starts_with(&w.repo)
            && self.external_digest.as_ref() != Some(&git::digest_file(&w.map)?)
        {
            return Ok(false);
        }
        if !git::is_clean(&w.repo)?
            || git::text(&w.repo, &["symbolic-ref", "--short", "HEAD"])? != w.branch
            || git::text(&w.repo, &["rev-parse", &format!("{tip}^{{tree}}")])? != self.tree
        {
            return Ok(false);
        }
        let range = format!("{}..{tip}", w.base);
        let base = git::text(&w.repo, &["merge-base", &w.base, tip])?;
        if base != w.base
            || !git::text(&w.repo, &["rev-list", "--merges", &range, "--"])?.is_empty()
        {
            return Ok(false);
        }
        let files = w.changed_files()?;
        if content(&w.repo, &files)? != self.files {
            return Ok(false);
        }
        // A transient out-of-scope edit must not enter the target's history.
        let paths = git::run(
            &w.repo,
            &[
                "log",
                "--format=",
                "--no-notes",
                "--no-show-signature",
                "--no-decorate",
                "--ignore-submodules=none",
                "--no-ext-diff",
                "--no-textconv",
                "--no-renames",
                "--name-only",
                "-z",
                &range,
                "--",
            ],
        )?;
        for item in paths.split(|b| *b == 0).filter(|i| !i.is_empty()) {
            let p = std::str::from_utf8(item)
                .map_err(|_| say("integration-proof-file-path-isn-t", &[]))?;
            // Compare Git's literal path spellings on every operating system.
            if !files.contains(p) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}
