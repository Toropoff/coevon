//! Explicit, project-local setup. Detection never invokes an editor. The
//! legacy blank-map init and personal MCP setup remain separate opt-ins.
mod managed;
mod mcp;
mod plan;
pub(crate) use mcp::{codex_mcp, verify_mcp};
pub(crate) use plan::{
    open_append, read as read_managed, read_bytes as read_managed_bytes, read_up_to,
};

use super::{
    blocked::{self, approval},
    connect::{self, Client},
    finish::{self, Watch},
    guard::{self, Selection},
    quick::View,
};
use archmap_core::MapDocument;
use archmap_infra::{activity, guide, i18n::say, map_edit, Workspace};
use clap::Args;
use managed::{Hook, When};
use plan::Plan;
use serde_json::{json, Value};
use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

#[derive(Args)]
pub struct Options {
    #[arg(long, conflicts_with = "agents")]
    project: Option<String>,
    #[arg(long, conflicts_with = "agents")]
    root: Option<String>,
    /// Prepare a map if missing, project rules and a local index. No global settings.
    #[arg(long)]
    agents: bool,
    /// Override auto-detection for project instructions and optional hooks.
    #[arg(long, requires = "agents", value_enum, value_delimiter = ',')]
    client: Vec<Client>,
    /// Protect structured Codex/Claude edits. Repeat for each selected guide group.
    #[arg(long,requires="agents",value_name="GROUP",conflicts_with_all=["remove","unprotect"])]
    allow: Vec<String>,
    /// Add a compact project MCP server for codex, claude or cursor.
    #[arg(long,requires="agents",value_enum,hide_possible_values=true,value_delimiter=',',conflicts_with_all=["remove","unprotect"])]
    mcp: Vec<Client>,
    /// With --allow: refuse a commit that holds files outside the allowed ones, however they were changed.
    #[arg(long, requires = "allow")]
    commits: bool,
    /// When Claude Code or Codex has finished, write the change report and show its summary there.
    #[arg(long, requires="agents", conflicts_with_all=["remove","unprotect"])]
    report: bool,
    /// With --report: your own test command, run when files changed, such as --test "npm test"
    #[arg(long, requires = "report", value_name = "COMMAND", value_parser = crate::test_command)]
    test: Option<String>,
    /// Stop writing the change report by itself.
    #[arg(long, requires="agents", conflicts_with_all=["remove","report"])]
    no_report: bool,
    /// Remove just the managed edit hooks, commit check and selection.
    #[arg(long, requires = "agents", conflicts_with = "remove")]
    unprotect: bool,
    /// Remove managed instructions, local binding and hooks. Keeps the map and MCP servers.
    #[arg(long, requires = "agents")]
    remove: bool,
    /// Preview paths, without changing any files.
    #[arg(long, requires = "agents")]
    preview: bool,
    /// Require the same map revision that was reviewed in the desktop.
    #[arg(long, requires = "agents")]
    expected: Option<String>,
}

/// The files in a project that connecting Coevon writes or adds to.
pub(crate) const FILES: [&str; 8] = [
    "AGENTS.md",
    "CLAUDE.md",
    "docs/arch-map.json",
    ".claude/settings.local.json",
    ".codex/hooks.json",
    ".codex/config.toml",
    ".mcp.json",
    ".cursor/mcp.json",
];

fn canonical(p: &Path) -> Result<PathBuf, String> {
    dunce::canonicalize(p).map_err(|e| e.to_string())
}

impl Options {
    fn targets<'a>(&'a self, detected: &'a [Client]) -> &'a [Client] {
        if self.client.is_empty() {
            detected
        } else {
            &self.client
        }
    }

    fn instructions(
        &self,
        repo: &Path,
        map: &Path,
        exe: &Path,
        detected: &[Client],
    ) -> Result<(Vec<Client>, Plan), String> {
        let mut clients = self.targets(detected).to_vec();
        clients.extend_from_slice(&self.mcp);
        clients.sort();
        clients.dedup();
        let mut plan = Plan::default();
        if !self.unprotect {
            let general = clients.is_empty() || clients.iter().any(|c| *c != Client::Claude);
            for (name, needed) in [
                ("AGENTS.md", general),
                ("CLAUDE.md", clients.contains(&Client::Claude)),
            ] {
                if needed || self.remove {
                    plan.change(repo.join(name), |old| managed::rules(old, self.remove))?;
                }
            }
            managed::locator(&mut plan, repo, map, exe, self.remove)?;
        }
        Ok((clients, plan))
    }
}

pub fn run(map: Option<PathBuf>, repo: Option<PathBuf>, options: Options) -> Result<(), String> {
    if !options.agents {
        return super::publishing::init(
            map.as_deref(),
            options.project,
            options.root,
            repo.as_deref(),
        );
    }
    if std::env::var_os("ARCHMAP_TASK_REPO").is_some() {
        return Err(say("setup-not-in-a-task", &[]));
    }
    if options.mcp.contains(&Client::Windsurf) {
        return Err(say(mcp::WINDSURF, &[]));
    }
    let repo = canonical(repo.as_deref().unwrap_or(Path::new(".")))?;
    let default = repo.join("docs/arch-map.json");
    let path = match map {
        None => default.clone(),
        Some(p) if p.is_dir() => p.join("docs/arch-map.json"),
        Some(p) => p,
    };
    let path = std::path::absolute(path).map_err(|e| e.to_string())?;
    if !path.try_exists().map_err(|e| e.to_string())? {
        if path != default
            || options.remove
            || options.unprotect
            || options.expected.is_some()
            || options.no_report
            || !options.allow.is_empty()
            || activity::resolved(&path)? != path
        {
            return Err(say("setup-name-the-map", &[]));
        }
        if options.preview {
            let exe = canonical(&std::env::current_exe().map_err(|e| e.to_string())?)?;
            let detected = connect::detect(&repo)?;
            let (clients, plan) = options.instructions(&repo, &path, &exe, &detected)?;
            let mut paths = vec![path.clone()];
            paths.extend(plan.paths().into_iter().map(Path::to_owned));
            for client in options.mcp.into_iter().collect::<BTreeSet<_>>() {
                paths.push(repo.join(mcp::project_file(client)?));
            }
            println!(
                "{}",
                json!({"createMap":path,"detected":detected,"clients":clients,"paths":paths,"changed":false,"preview":true})
            );
            return Ok(());
        }
        // Don't leave a draft behind if a rule conflict or a failed probe
        // prevents the rest of setup. Roll back only our unchanged draft.
        let text = super::scan::first_map_text(
            Some(repo.clone()),
            None,
            archmap_infra::first_map::DEFAULT_LANGUAGE,
        )?;
        let mut draft = Plan::default();
        draft.change(path.clone(), |old| match old {
            None => Ok(Some(text)),
            Some(_) => Err(plan::conflict()),
        })?;
        return draft.apply(|| existing(&path, &repo, options, true));
    }
    existing(&path, &repo, options, false)
}

fn existing(path: &Path, repo: &Path, options: Options, created: bool) -> Result<(), String> {
    let path = canonical(path)?;
    let bytes = fs::read(&path).map_err(|e| e.to_string())?;
    let doc: MapDocument = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
    let ws = Workspace::bind(&path, &doc, Some(repo))?;
    let view = View {
        ws: &ws,
        path: &path,
        bytes: &bytes,
        doc: &doc,
        activity_root: None,
    };
    println!("{}", configure(&view, options, created)?);
    Ok(())
}

fn configure(view: &View, options: Options, created: bool) -> Result<Value, String> {
    let revision = map_edit::revision(view.path, view.bytes)?;
    if options
        .expected
        .as_ref()
        .is_some_and(|expected| expected != &revision)
    {
        return Err(say("guide-agent-stale", &[]));
    }
    let repo = &view.ws.repo;
    let exe = canonical(&std::env::current_exe().map_err(|e| e.to_string())?)?;
    let detected = connect::detect(repo)?;
    let (clients, mut plan) = options.instructions(repo, view.path, &exe, &detected)?;
    let hook_clients: Vec<_> = options
        .targets(&detected)
        .iter()
        .copied()
        .filter(|c| matches!(c, Client::Claude | Client::Codex))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let removing = options.remove || options.unprotect;
    let reporting = options.report || options.no_report || options.remove;
    if (options.report || !options.allow.is_empty()) && hook_clients.is_empty() {
        return Err(say("guide-agent-no-hook", &[]));
    }
    if options.report {
        // Without a commit to compare with there is nothing to report on.
        finish::head(repo)?;
    }
    let (chosen, watched) = (guard::location(view)?, finish::location(view)?);
    let before = plan::read(&chosen)?;
    let prior = before
        .as_deref()
        .map(serde_json::from_str::<Selection>)
        .transpose()
        .map_err(|_| plan::conflict())?;
    let watch_before = plan::read(&watched)?;
    let prior_watch = watch_before
        .as_deref()
        .map(serde_json::from_str::<Watch>)
        .transpose()
        .map_err(|_| plan::conflict())?;
    let mut made: BTreeSet<Client> = prior
        .iter()
        .flat_map(|s| &s.created)
        .chain(prior_watch.iter().flat_map(|w| &w.created))
        .copied()
        .collect();
    let mine = |created: &BTreeSet<Client>, clients: &[Client]| -> BTreeSet<Client> {
        let mine = created.iter().filter(|c| clients.contains(c));
        mine.copied().collect()
    };
    let mut new = None;
    if !options.allow.is_empty() {
        let cmd = managed::command(&exe, view, When::Edit.run())?;
        new = Some(Selection::new(
            view,
            options.allow,
            hook_clients.clone(),
            cmd,
        )?);
    }
    if removing || new.is_some() {
        managed::hooks(
            &mut plan,
            repo,
            When::Edit,
            prior.as_ref().map(edit_hook),
            new.as_ref().map(edit_hook),
            &mut made,
        )?;
        let had = prior.as_ref().is_some_and(|s| s.commits);
        if let Some(s) = &mut new {
            s.created = mine(&made, &s.clients);
            // Choosing other features keeps the check there was.
            s.commits = options.commits || had;
        }
        let wanted = new.as_ref().is_some_and(|s| s.commits);
        if wanted || had {
            let previous = prior
                .as_ref()
                .filter(|s| s.commits)
                .map(|s| s.command.as_str());
            managed::commit_hook(&mut plan, &exe, view, previous, wanted)?;
        }
    }
    let mut watch = None;
    if reporting {
        if options.report {
            watch = Some(Watch {
                command: managed::command(&exe, view, When::Finish.run())?,
                clients: hook_clients,
                test: options.test,
                created: BTreeSet::new(),
            });
        }
        managed::hooks(
            &mut plan,
            repo,
            When::Finish,
            prior_watch.as_ref().map(watch_hook),
            watch.as_ref().map(watch_hook),
            &mut made,
        )?;
        if let Some(w) = &mut watch {
            w.created = mine(&made, &w.clients);
        }
        plan.change(watched.clone(), |v| {
            if v != watch_before.as_deref() {
                return Err(plan::conflict());
            }
            to_text(&watch)
        })?;
    }
    for client in options.mcp.into_iter().collect::<BTreeSet<_>>() {
        let mut entry = super::mcp::configuration(view.path, repo, client.name(), true, true)?
            ["mcpServers"]["coevon"]
            .take();
        if !options.preview {
            verify_mcp(&entry)?;
        }
        if client == Client::Claude {
            entry["type"] = "stdio".into();
        }
        mcp::add(&mut plan, repo, client, &entry)?;
    }
    // Last, when it is known what every other file of the setup will hold.
    let mut saved = prior.filter(|_| !removing && new.is_none());
    if let Some(selection) = &mut saved {
        // What was there before may have been changed since by someone else.
        let ours: Vec<_> = plan.paths().into_iter().map(Path::to_owned).collect();
        selection.setup.extend(finish::setup_digests(repo, |file| {
            ours.iter().any(|p| p == file).then(|| plan.after(file))?
        }));
    }
    if let Some(selection) = &mut new {
        selection.setup = finish::setup_digests(repo, |file| plan.after(file));
    }
    let mut stats = None;
    if !options.preview && !removing {
        stats = Some(guide::index::refresh(
            view.doc, view.ws, view.path, view.bytes,
        )?);
        let args = [
            "--repo",
            repo.to_str().ok_or("UTF-8")?,
            "--map",
            view.path.to_str().ok_or("UTF-8")?,
            "entry",
        ];
        if !mcp::probe(&args, b"", 0)?.starts_with(b"# ") {
            return Err(say("guide-agent-probe", &[]));
        }
    }
    // The index creates the state folder on first setup. Take the lock only after indexing, then recheck
    // the original selection and retire the log under the same lock as the edit hooks.
    let has_watch = watch.is_some() || (!reporting && prior_watch.is_some());
    let _watch_lock = (!options.preview && (has_watch || prior_watch.is_some()))
        .then(|| finish::lock(view, None))
        .transpose()?;
    if !options.preview && plan::read(&watched)? != watch_before {
        return Err(plan::conflict());
    }
    let _lock = (!options.preview && (new.is_some() || before.is_some()))
        .then(|| guard::lock(view))
        .transpose()?;
    let resetting = new.is_some() || (removing && before.is_some());
    if resetting {
        // Retire both journals with this limit. A failed hook probe restores both.
        for (name, path) in [
            ("blocked.jsonl", blocked::location(view)),
            ("widened.jsonl", approval::location(view)),
            ("widened.index", approval::bindings(view)),
        ] {
            if let Err(problem) = path.and_then(|path| plan.retire_log(path)) {
                // A damaged log must not prevent a person from disconnecting the hooks.
                if !removing {
                    return Err(problem);
                }
                eprintln!("{name}: {problem}");
            }
        }
    }
    // Activate the replacement last. A busy old refusal log must never be
    // offered as evidence for the new limit, even if undoing a write fails.
    plan.change(chosen.clone(), |v| {
        if v != before.as_deref() {
            return Err(plan::conflict());
        }
        to_text(if new.is_some() { &new } else { &saved })
    })?;
    if !options.preview {
        let map_current = || {
            if fs::read(view.path).map_err(|e| e.to_string())? != view.bytes {
                return Err(say("guide-agent-stale", &[]));
            }
            Ok(())
        };
        let rollback = if resetting {
            plan::Rollback::Selection(&chosen)
        } else {
            plan::Rollback::Independent
        };
        plan.apply_checked(
            rollback,
            |path| {
                if path == chosen {
                    map_current()?;
                }
                Ok(())
            },
            || {
                map_current()?;
                if let Some(selection) = &new {
                    verify_guard(view, selection)?;
                }
                if has_watch {
                    finish::begin(view, prior_watch.as_ref(), watch.as_ref(), &plan.paths())?;
                }
                Ok(())
            },
        )?;
        if reporting && watch.is_none() && prior_watch.is_some() {
            finish::forget(view);
        }
    }
    let mut paths = plan.paths();
    if created {
        paths.insert(0, view.path);
    }
    Ok(
        json!({"detected":detected,"clients":clients,"revision":revision,"preview":options.preview,
        "changed":!options.preview && !paths.is_empty(),"paths":paths,"index":stats,
        "protect":new.as_ref().map(|s|&s.clients),"allowed":new.as_ref().map(|s|&s.files),
        "commits":new.as_ref().map(|s|s.commits),"report":watch.as_ref().map(|w|&w.clients)}),
    )
}

/// Retain only fingerprints when clearing refusals revealed that a legacy
/// decision belonged to a different selection. The caller holds the writer lock.
pub(crate) fn remember_detached(view: &View, detached: BTreeSet<String>) -> Result<(), String> {
    if detached.is_empty() {
        return Ok(());
    }
    let mut plan = Plan::default();
    plan.change(approval::bindings(view)?, |old| {
        let mut index = approval::read_bindings(old)?;
        index.extend(detached);
        serde_json::to_string(&index)
            .map(Some)
            .map_err(|e| e.to_string())
    })?;
    plan.apply(|| Ok(()))
}

/// The caller holds the selection lock from checking the recorded refusals through this write.
pub(crate) fn widen(
    view: &View,
    mut selection: Selection,
    approvals: Vec<blocked::Approval>,
) -> Result<Selection, String> {
    let mut plan = Plan::default();
    // The index must precede the journal: after a crash no newly prepared
    // row can look like a legacy approval. The permission file commits last.
    let journal = approval::location(view)?;
    let index = approval::bindings(view)?;
    let prior = plan::read(&journal)?;
    let previous_index = plan::read(&index)?;
    let (fingerprints, lines) = approval::prepare(
        view,
        prior.as_deref(),
        previous_index.as_deref(),
        &selection,
        &approvals,
    )?;
    plan.change(index.clone(), |old| {
        if old != previous_index.as_deref() {
            return Err(plan::conflict());
        }
        Ok(Some(fingerprints.clone()))
    })?;
    plan.change(journal.clone(), |old| {
        if old != prior.as_deref() {
            return Err(plan::conflict());
        }
        Ok(Some(lines.clone()))
    })?;
    let chosen = guard::location(view)?;
    plan.change(chosen.clone(), |old| {
        // Older clients may omit default fields and a text editor may change
        // whitespace. Compare the decoded limit, then let Plan guard the exact
        // input bytes through installation and possible rollback.
        let saved = old.and_then(|text| serde_json::from_str::<Selection>(text).ok());
        if saved.as_ref() != Some(&selection) {
            return Err(plan::conflict());
        }
        for approval in &approvals {
            selection.add(view, &approval.file)?;
            approval.bind(&mut selection);
        }
        to_text(&Some(&selection))
    })?;
    let map_current = || {
        if fs::read(view.path).map_err(|e| e.to_string())? != view.bytes {
            return Err(say("guide-agent-stale", &[]));
        }
        Ok(())
    };
    plan.apply_checked(
        plan::Rollback::Ordered,
        |path| {
            if path == chosen {
                approval::recheck(view, &approvals)?;
                if plan::read(&index)?.as_ref() != Some(&fingerprints)
                    || plan::read(&journal)?.as_ref() != Some(&lines)
                {
                    return Err(plan::conflict());
                }
                map_current()?;
            }
            Ok(())
        },
        map_current,
    )?;
    Ok(selection)
}

fn edit_hook(selection: &Selection) -> Hook<'_> {
    Hook {
        clients: &selection.clients,
        command: &selection.command,
        wait: 10,
    }
}

fn watch_hook(watch: &Watch) -> Hook<'_> {
    Hook {
        clients: &watch.clients,
        command: &watch.command,
        wait: watch.wait(),
    }
}

fn to_text(saved: &Option<impl serde::Serialize>) -> Result<Option<String>, String> {
    let text = saved.as_ref().map(serde_json::to_string).transpose();
    text.map_err(|e| e.to_string())
}

fn verify_guard(view: &View, selection: &Selection) -> Result<(), String> {
    let repo = &view.ws.repo;
    let args = [
        "--repo",
        repo.to_str().ok_or("UTF-8")?,
        "--map",
        view.path.to_str().ok_or("UTF-8")?,
        "guard",
        "--probe",
    ];
    let allowed = selection.files.first().ok_or_else(plan::conflict)?;
    for client in &selection.clients {
        for (file, code) in [(allowed.as_str(), 0), (".git/config", 2)] {
            let (tool, data) = if *client == Client::Codex {
                (
                    "apply_patch",
                    json!({"command":format!("*** Begin Patch\n*** Update File: {file}\n@@\n-a\n+b\n*** End Patch")}),
                )
            } else {
                ("Edit", json!({"file_path":repo.join(file)}))
            };
            let event = json!({"cwd":repo,"hook_event_name":"PreToolUse","tool_name":tool,"tool_input":data});
            let out = mcp::probe(&args, event.to_string().as_bytes(), code)?;
            if !out.is_empty() {
                return Err(say("guide-agent-probe", &[]));
            }
        }
    }
    Ok(())
}
