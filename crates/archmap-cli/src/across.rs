//! Impact across a repo group's repositories. The system map holds every repository's steps (ids prefixed with the
//! repository's short name) and the connections the code shows between them (a route served here and called there, a
//! topic written here and read there); tracing on it from a step of this repository finds the steps of the others that
//! a change would reach. Read only: the system map is made in the window, from the repo group.
use archmap_core::{
    graph::{BusinessGraph, Edge},
    lookup::IdIndex,
    Direction, MapDocument,
};
use archmap_infra::{
    activity::resolved,
    repo_group::{
        file::{group_files, settings_path, Group, Places},
        system,
    },
};
use std::{fmt::Write, path::Path};

// System maps deliberately omit module configuration. Recreate only the
// graph edges for tracing, without publishing a member's private settings.
// Module names are local even when two repositories use the same name.
fn scoped(short: &str, index: &IdIndex<'_>, id: &str) -> Option<String> {
    if index.node(id).is_some() {
        Some(format!("{short}-{id}"))
    } else {
        index.module(id).map(|_| format!("{short}:module:{id}"))
    }
}

fn add_modules(edges: &mut Vec<Edge>, short: &str, index: &IdIndex<'_>, local: &[Edge]) {
    for edge in local
        .iter()
        .filter(|e| matches!(e.kind.as_str(), "uses" | "via"))
    {
        if let (Some(source), Some(target)) = (
            scoped(short, index, &edge.source),
            scoped(short, index, &edge.target),
        ) {
            edges.push(Edge {
                source,
                target,
                ..edge.clone()
            });
        }
    }
}

/// What a change to these steps of this repository reaches in the group's other repositories, said in a few lines;
/// nothing when the repository is in no group of two or more.
pub fn impact_across(
    repo: &Path,
    path: &Path,
    bytes: &[u8],
    doc: &MapDocument,
    ids: &[String],
    dir: Direction,
    local_edges: &[Edge],
) -> Option<String> {
    let settings = settings_path();
    let (group_file, places_file) = group_files(&settings);
    let group = Group::read(&group_file).ok()?;
    if group.repos.len() < 2 {
        return None;
    }
    let places = Places::read(&places_file).unwrap_or_default();
    let here = resolved(repo).ok()?;
    let me = group.repos.iter().find(|r| {
        places
            .0
            .get(&r.name)
            .and_then(|p| resolved(p).ok())
            .is_some_and(|p| p == here)
    })?;
    let system_file = settings.with_file_name("system-map").join("arch-map.json");
    let Some(system) = std::fs::read(&system_file)
        .ok()
        .and_then(|raw| serde_json::from_slice::<MapDocument>(&raw).ok())
    else {
        return Some(
            "别的仓库：还没有系统图。在仓库组里画一次系统图，就能看到这里的改动会不会影响别的仓库。\n".into(),
        );
    };
    let sources = system::sources(&group, &places, &settings);
    let stale = || {
        "别的仓库：仓库组、地图或连接源码已变化，请重新生成系统图后再查看跨仓库影响。\n".to_owned()
    };
    let Some(source) = sources.iter().find(|r| r.name == me.name) else {
        return Some(stale());
    };
    if resolved(&source.map).ok()? != resolved(path).ok()? {
        return Some("别的仓库：当前地图不是生成系统图时使用的地图，请打开仓库组中的地图后再查看跨仓库影响。\n".into());
    }
    let mut edges = system.edges();
    let matches = match system.extra.get("group_revision") {
        Some(value) => value.as_str().is_some_and(|rev| {
            system::revision(&sources, |part| {
                let data = std::fs::read(&part.map).map_err(|e| e.to_string())?;
                if part.name == me.name {
                    if data != bytes {
                        return Err(stale());
                    }
                } else {
                    let member: MapDocument = serde_json::from_slice(&data).map_err(|_| stale())?;
                    if !member.modules.is_empty() {
                        add_modules(
                            &mut edges,
                            &part.short,
                            &IdIndex::new(&member),
                            &member.edges(),
                        );
                    }
                }
                Ok(data)
            })
            .is_ok_and(|current| current == rev)
        }),
        // Earlier system maps do not carry a digest. At least require the
        // same member labels and short names before following their edges.
        None => system
            .extra
            .get("systems")
            .and_then(|s| s.as_array())
            .is_some_and(|members| {
                members.len() == sources.len()
                    && sources.iter().all(|r| {
                        members
                            .iter()
                            .any(|m| m["id"] == r.short && m["label"] == r.name)
                    })
            }),
    };
    if !matches
        || system.extra.get("connection_sources").is_some_and(|raw| {
            !<system::Evidence as serde::Deserialize>::deserialize(raw)
                .is_ok_and(|files| files.matches(&sources))
        })
    {
        return Some(stale());
    }
    let local = IdIndex::new(doc);
    add_modules(&mut edges, &me.short, &local, local_edges);
    let starts: Vec<String> = ids
        .iter()
        .flat_map(|token| {
            let mut found: Vec<&str> = local.expand(token);
            if found.is_empty() && local.order(token).is_some() {
                found.push(token);
            }
            found
        })
        .filter_map(|id| scoped(&me.short, &local, id))
        .collect();
    let graph = BusinessGraph::new(&edges);
    let titles = IdIndex::new(&system);
    let owners: std::collections::HashMap<_, _> = sources
        .iter()
        .map(|r| (r.short.as_str(), r.name.as_str()))
        .collect();
    // Imported prefixes may overlap (for example WEB and WEB-API).
    let owner = |id: &str| {
        let (stage, _) = titles.node(id)?;
        owners.get(stage.extra.get("system")?.as_str()?).copied()
    };
    let mut reached: Vec<_> = graph
        .trace_many(starts.iter().map(String::as_str), dir)
        .into_iter()
        .map(|(id, _)| id)
        .filter(|id| owner(id).is_some_and(|name| name != me.name))
        .collect();
    let words = match dir {
        Direction::Both => "上下游还连到",
        Direction::Down => "还会影响到",
        Direction::Up => "数据和条件还来自",
    };
    let mut out = String::new();
    if reached.is_empty() {
        writeln!(
            out,
            "别的仓库：按系统图上仓库之间的连接，没有连到别的仓库。"
        )
        .ok()?;
        return Some(out);
    }
    reached.sort_by_key(|id| titles.order(id).unwrap_or(usize::MAX));
    writeln!(
        out,
        "别的仓库里{words} {} 处（按系统图上仓库之间的连接）：",
        reached.len()
    )
    .ok()?;
    for id in reached {
        let repo = owner(&id)?;
        let title = titles.node(&id).map_or("", |(_, n)| n.title.as_str());
        writeln!(out, "  {id} {title}（仓库 {repo}）").ok()?;
    }
    Some(out)
}
