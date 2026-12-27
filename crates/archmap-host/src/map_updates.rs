//! A map update an agent handed in beside the open map, read as soon as it appears and shown as items the person takes or
//! leaves. Nothing reaches the map without them: an item is taken only if it adds no problem the map check did not already
//! report. The update file goes away only after the person has decided something and nothing is left to decide: an agent
//! that has just copied the map, and not yet changed it, keeps its copy. The order that asks an agent for an update is
//! written here too, so it names the right files.
use crate::project::Project;
use archmap_core::MapDocument;
use archmap_infra::i18n::say;
use archmap_infra::{check, map_edit, map_update};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::PathBuf,
};

#[derive(Default)]
pub struct Updates {
    /// The map and repository binding this update belongs to.
    binding: PathBuf,
    /// The update file as last read, by its content.
    seen: Option<String>,
    proposed: Option<Value>,
    problem: Option<String>,
    /// Items worked out for this revision of the map.
    items: Vec<map_update::Item>,
    revision: String,
    /// Items the person left, and items the check would not let in, with why.
    left: BTreeSet<String>,
    refused: BTreeMap<String, String>,
    /// Whether the person has taken or left anything of this update yet.
    acted: bool,
}

/// The problems the map check reports for a map, as text.
fn problems(map: &Value, p: &Project) -> Result<BTreeSet<String>, String> {
    let doc: MapDocument = serde_json::from_value(map.clone()).map_err(|e| {
        eprintln!("map update: {e}");
        say("map-updates-map-update-agent-handed", &[]).to_owned()
    })?;
    Ok(check::problems(&doc, &p.repo, &p.source)?
        .into_iter()
        .map(|p| p.text)
        .collect())
}

impl Updates {
    pub fn poll_if_needed(&mut self, project: Option<&Project>, changed: bool) {
        if changed
            || project.is_none_or(|p| {
                p.key != self.binding || (self.seen.is_some() && p.revision != self.revision)
            })
        {
            self.poll(project);
        }
    }

    /// Reads the update file again when its content changed, and works the items out again when the map changed.
    pub fn poll(&mut self, project: Option<&Project>) {
        let Some(p) = project else {
            *self = Self::default();
            return;
        };
        if self.binding != p.key {
            *self = Self {
                binding: p.key.clone(),
                ..Self::default()
            };
        }
        let path = map_update::proposal_path(&p.path);
        let raw = match fs::read(&path) {
            Ok(raw) => raw,
            Err(e) => {
                // A writer holding the file is not a deletion. Forgetting
                // left/refused here would resurrect prior decisions.
                if e.kind() == std::io::ErrorKind::NotFound {
                    *self = Self {
                        binding: p.key.clone(),
                        ..Self::default()
                    };
                }
                return;
            }
        };
        let digest = format!("{:x}", Sha256::digest(&raw));
        if self.seen.as_ref() != Some(&digest) {
            self.seen = Some(digest);
            self.left.clear();
            self.refused.clear();
            self.acted = false;
            self.revision.clear();
            (self.proposed, self.problem) = match read(&raw, p) {
                Ok(v) => (Some(v), None),
                Err(e) => (None, Some(e)),
            };
        }
        if self.revision != p.revision {
            // An external edit can reuse a key for a different item. Only carry
            // decisions across the revisions written by take() itself.
            self.left.clear();
            self.refused.clear();
            self.acted = false;
            let Ok(raw) = fs::read(&p.path) else { return };
            if map_edit::revision(&p.path, &raw).as_ref() != Ok(&p.revision) {
                return;
            }
            let Ok(current) = serde_json::from_slice(&raw) else {
                return;
            };
            self.items = self
                .proposed
                .as_ref()
                .map(|v| map_update::items(&current, v))
                .unwrap_or_default();
            self.revision = p.revision.clone();
        }
    }

    /// An old dialog may still name an item present in a newer review.
    fn token(&self) -> String {
        let state = json!([
            self.binding.to_string_lossy(),
            self.revision,
            self.seen,
            self.left
        ]);
        format!("{:x}", Sha256::digest(state.to_string()))
    }

    fn check_files(&self, p: &Project) -> Result<(), String> {
        let changed = || say("map-updates-changed", &[]);
        if self.binding != p.key || self.revision != p.revision {
            return Err(changed());
        }
        let raw = fs::read(&p.path).map_err(|_| changed())?;
        if map_edit::revision(&p.path, &raw)? != self.revision {
            return Err(changed());
        }
        self.check_proposal(p)
    }

    fn check_proposal(&self, p: &Project) -> Result<(), String> {
        let raw = fs::read(map_update::proposal_path(&p.path))
            .map_err(|_| say("map-updates-changed", &[]))?;
        if self.seen.as_ref() != Some(&format!("{:x}", Sha256::digest(raw))) {
            return Err(say("map-updates-changed", &[]));
        }
        Ok(())
    }

    fn check_action(
        &self,
        p: &Project,
        keys: &[String],
        expected: Option<&str>,
    ) -> Result<(), String> {
        if expected.is_some_and(|e| e != self.token())
            || keys
                .iter()
                .any(|key| self.left.contains(key) || !self.items.iter().any(|i| &i.key == key))
        {
            return Err(say("map-updates-changed", &[]));
        }
        self.check_files(p)
    }

    pub fn view(&self) -> Value {
        if self.seen.is_none() {
            return Value::Null;
        }
        let items: Vec<Value> = self
            .items
            .iter()
            .filter(|i| !self.left.contains(&i.key))
            .map(|i| {
                json!({
                    "key": i.key, "kind": i.kind, "title": i.title, "before": i.before, "after": i.after,
                    "refused": self.refused.get(&i.key),
                })
            })
            .collect();
        json!({"items": items, "problem": self.problem, "revision": self.token()})
    }

    /// Takes these items (with none named, all of them) into the map. Says which the check refused.
    pub fn take(
        &mut self,
        p: &Project,
        keys: &[String],
        expected: Option<&str>,
    ) -> Result<(), String> {
        self.check_action(p, keys, expected)?;
        let proposed = self
            .proposed
            .as_ref()
            .ok_or(say("map-updates-no-map-update-waiting", &[]))?;
        let keys: Vec<String> = if keys.is_empty() {
            self.items
                .iter()
                .map(|i| i.key.clone())
                .filter(|k| !self.left.contains(k))
                .collect()
        } else {
            keys.to_vec()
        };
        // An empty selection means "all" to the map engine. Here it can
        // also mean that everything has already been left out.
        if keys.is_empty() {
            return Ok(());
        }
        let mut refused = Vec::new();
        let mut changes = BTreeMap::new();
        let mut remaining = Vec::new();
        let revision = map_edit::mutate(
            &p.path,
            Some(&p.repo),
            Some(&p.revision),
            |doc| {
                let before = problems(doc, p)?;
                if keys.iter().any(|k| k == "arrangement") {
                    changes = map_update::key_changes(doc, proposed);
                }
                // Most updates go in whole: one check for all of it, since on a map with anchors each check reads the
                // code again. Only when that adds a problem is each item checked alone, to say which one.
                if let Some(whole) = map_update::batch_candidate(doc, proposed, &keys)
                    && problems(&whole, p)?.is_subset(&before)
                {
                    *doc = whole;
                } else {
                    let allowed = |next: &Value| -> Result<(), String> {
                        let new: Vec<String> =
                            problems(next, p)?.difference(&before).cloned().collect();
                        match new.first() {
                            None => Ok(()),
                            Some(first) => Err(say(
                                "map-updates-after-accepting-map-check",
                                &[("first", &first)],
                            )),
                        }
                    };
                    refused = map_update::take_all(doc, proposed, &keys, &allowed);
                }
                if doc != proposed {
                    remaining = map_update::items(doc, proposed);
                }
                Ok(())
            },
            |_| self.check_proposal(p),
        )?;
        for key in &keys {
            self.refused.remove(key);
        }
        if !changes.is_empty() && !refused.iter().any(|(k, _)| k == "arrangement") {
            let remap = |k: String| changes.get(&k).cloned().unwrap_or(k);
            self.left = std::mem::take(&mut self.left)
                .into_iter()
                .map(remap)
                .collect();
            self.refused = std::mem::take(&mut self.refused)
                .into_iter()
                .map(|(k, v)| (remap(k), v))
                .collect();
        }
        for (key, why) in refused {
            self.refused.insert(key, why);
        }
        self.acted = true;
        self.items = remaining;
        self.revision = revision;
        Ok(())
    }

    /// Leaves these items out (with none named, the whole update).
    pub fn leave(
        &mut self,
        p: &Project,
        keys: &[String],
        expected: Option<&str>,
    ) -> Result<(), String> {
        self.check_action(p, keys, expected)?;
        if keys.is_empty() {
            return self.discard(p);
        }
        self.left.extend(keys.iter().cloned());
        self.acted = true;
        Ok(())
    }

    /// Once the person has decided something and nothing is left to decide, the update file goes away. An update nobody
    /// has acted on stays, even with nothing in it: an agent that has just copied the map is about to change the copy.
    pub fn settle(&mut self, p: &Project) {
        if self.acted
            && self.proposed.is_some()
            && self.revision == p.revision
            && self.items.iter().all(|i| self.left.contains(&i.key))
            && let Err(e) = self.discard(p)
        {
            self.acted = false;
            self.problem = Some(e);
        }
    }

    fn discard(&mut self, p: &Project) -> Result<(), String> {
        self.check_files(p)?;
        fs::remove_file(map_update::proposal_path(&p.path)).map_err(|e| e.to_string())?;
        *self = Self {
            binding: p.key.clone(),
            ..Self::default()
        };
        Ok(())
    }
}

/// The update file, read and checked: it must be a map that passes the map check by itself.
fn read(raw: &[u8], p: &Project) -> Result<Value, String> {
    let map: Value = serde_json::from_slice(raw).map_err(|e| {
        eprintln!("map update: {e}");
        say(
            "map-updates-map-update-agent-handed-2",
            &[("line", &e.line())],
        )
    })?;
    if !map.get("stages").is_some_and(Value::is_array) {
        return Err(say("map-updates-what-agent-handed-in", &[]));
    }
    let found = problems(&map, p)?;
    if let Some(first) = found.iter().next() {
        return Err(say(
            "map-updates-map-update-agent-handed-3",
            &[("found_count", &found.len()), ("first", &first)],
        ));
    }
    Ok(map)
}

/// The order that asks any agent to improve the open map and hand the result in beside it.
pub fn order(p: &Project) -> Result<String, String> {
    let cli = std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .map(|d| d.join(format!("coevon{}", std::env::consts::EXE_SUFFIX)))
        })
        .filter(|c| c.is_file())
        .map_or_else(|| "coevon".to_owned(), |c| format!("\"{}\"", c.display()));
    let update = map_update::proposal_path(&p.path);
    let first = p.doc.extra.contains_key("draft");
    let guide = crate::project::maps::section("json 结构")?;
    Ok(format!(
        "【改动位置】整张地图（{project} 架构地图{kind}）
【要做的】在这张地图的基础上把它改好，让第一次看这个项目的人看得懂：
  - 段和步骤起{naming}名，十个字以内，用这一块在业务上做的事来叫；
  - 每一步写“现在怎么做”（what）：一两句，写出条件和例外；段写清 where（在哪）和 handoff（交给下一段的东西）；
  - 分得不合理的段合并或拆开，步骤放到该在的段，按执行顺序排；主路上的段标 main: true；
  - 补段之间的交接（links）、回路（loops）、出口（exits）；接口模块起好名字，写清做什么。
【不能做的】
  - 不改源代码；
  - 不编没有代码的步骤：每一步的 code 都必须是代码里真实存在的位置（文件:函数，或 文件:类.方法）；
  - 保留每一步原来的第一个代码位置，Coevon 靠它认出这一步；
  - 不改 history、retired、draft、team 和 rules（改了也不会被采用）。
【怎么交】
  1. 把地图 \"{map}\" 复制成 \"{update}\"，只在副本上改，不要动原地图；
  2. 改完运行 {cli} --map \"{update}\" --repo \"{repo}\" check，直到显示“结构检查通过”；
  3. 告诉用户改好了。Coevon 会把改动列成一条条，由用户决定要哪些。
【代码在】\"{repo}\"
【地图写法】
{guide}",
        project = p.doc.project,
        naming = if archmap_infra::i18n::current() == "zh-CN" { "中文" } else { "" },
        kind = if first { "，由代码推出的草图" } else { "" },
        map = p.path.display(),
        update = update.display(),
        repo = p.repo.display(),
    ) + &archmap_infra::i18n::reply_line())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> (tempfile::TempDir, Project, PathBuf, Updates) {
        let tmp = tempfile::tempdir().unwrap();
        let map = tmp.path().join("docs/arch-map.json");
        fs::create_dir_all(map.parent().unwrap()).unwrap();
        fs::write(tmp.path().join("a.py"), "def a(): pass\ndef b(): pass\n").unwrap();
        let mut doc = json!({"schema":2, "project":"test", "stages":[
            {"id":"A","main":true,"name":"one","nodes":[{"id":"A1","title":"first","what":"first","code":["a.py:a"]}]},
            {"id":"B","main":true,"name":"two","nodes":[{"id":"B1","title":"second","what":"second","code":["a.py:b"]}]}
        ]});
        fs::write(&map, doc.to_string()).unwrap();
        let p = Project::open(&map).unwrap();
        let path = map_update::proposal_path(&map);
        doc["stages"][0]["name"] = json!("new one");
        doc["stages"][1]["name"] = json!("new two");
        fs::write(&path, doc.to_string()).unwrap();
        let mut u = Updates::default();
        u.poll(Some(&p));
        assert_eq!(u.items.len(), 2, "{:?}", u.problem);
        (tmp, p, path, u)
    }

    #[cfg(windows)]
    #[test]
    fn a_busy_proposal_preserves_prior_decisions_but_cannot_authorize_an_action() {
        use std::os::windows::fs::OpenOptionsExt;
        let (_dir, p, path, mut u) = sample();
        u.leave(&p, &["stage:A".into()], None).unwrap();
        let view = u.view();
        let token = u.token();
        let held = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        u.poll(Some(&p));
        assert!(u.leave(&p, &[], Some(&token)).is_err());
        assert!(u.take(&p, &[], Some(&token)).is_err());
        drop(held);
        u.poll(Some(&p));
        assert_eq!(u.view(), view);
        fs::remove_file(path).unwrap();
        u.poll(Some(&p));
        assert!(u.view().is_null());
    }

    #[test]
    fn an_unchanged_stamp_never_authorizes_a_replaced_proposal() {
        let (_dir, p, path, mut u) = sample();
        let first = u.token();
        let original = fs::read(&p.path).unwrap();
        let old = fs::read_to_string(&path).unwrap();
        let new = old.replace("new one", "new six");
        assert_ne!(old, new);
        let modified = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, &new).unwrap();
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        // A checkout notification alone must not reopen the proposal.
        // Both user actions must still notice that the bytes changed.
        u.poll_if_needed(Some(&p), false);
        assert_eq!(u.token(), first);
        assert!(u.take(&p, &[], Some(&first)).is_err());
        assert!(u.leave(&p, &[], Some(&first)).is_err());
        assert_eq!(fs::read(&p.path).unwrap(), original);
        assert_eq!(fs::read_to_string(&path).unwrap(), new);
        u.poll_if_needed(Some(&p), true);
        assert_ne!(u.token(), first);
        assert_eq!(u.proposed.unwrap()["stages"][0]["name"], "new six");
    }

    #[test]
    fn old_decisions_cannot_cross_a_repoll_or_a_change_to_the_map() {
        let (_dir, p, path, mut u) = sample();
        let original = fs::read(&p.path).unwrap();
        let token = u.token();
        let mut revised = u.proposed.clone().unwrap();
        revised["stages"][0]["name"] = json!("newer one");
        fs::write(&path, revised.to_string()).unwrap();
        u.poll(Some(&p));
        assert!(u.take(&p, &["stage:A".into()], Some(&token)).is_err());
        assert!(u.leave(&p, &[], Some(&token)).is_err());
        assert_eq!(fs::read(&p.path).unwrap(), original);
        let token = u.token();
        u.leave(&p, &["stage:A".into()], Some(&token)).unwrap();
        assert!(u.take(&p, &["stage:A".into()], None).is_err());
        assert!(u.take(&p, &[], Some(&token)).is_err());
        u.leave(&p, &["stage:B".into()], None).unwrap();
        fs::write(&p.path, b"reading in progress").unwrap();
        u.settle(&p);
        assert_eq!(fs::read_to_string(&path).unwrap(), revised.to_string());
    }

    #[test]
    fn a_replaced_proposal_is_not_removed_by_an_old_drop() {
        let (_dir, p, path, mut u) = sample();
        fs::write(&path, "a new update").unwrap();
        assert!(u.leave(&p, &[], None).is_err());
        assert_eq!(
            fs::read_to_string(&path).ok().as_deref(),
            Some("a new update")
        );
    }

    #[test]
    fn a_replaced_proposal_cannot_be_taken_from_memory() {
        let (_dir, p, path, mut u) = sample();
        let original = fs::read(&p.path).unwrap();
        fs::write(&path, "a new update").unwrap();
        assert!(u.take(&p, &[], None).is_err());
        assert_eq!(fs::read(&p.path).unwrap(), original);
    }

    #[test]
    fn taking_the_empty_remainder_does_not_resurrect_dropped_items() {
        let (_dir, p, _, mut u) = sample();
        let original = fs::read(&p.path).unwrap();
        u.leave(&p, &["stage:A".into(), "stage:B".into()], None)
            .unwrap();
        u.take(&p, &[], None).unwrap();
        assert_eq!(fs::read(&p.path).unwrap(), original);
    }

    #[test]
    fn a_left_item_follows_its_stage_when_the_stage_ids_swap() {
        let (_dir, p, path, mut u) = sample();
        let mut doc = u.proposed.clone().unwrap();
        doc["stages"].as_array_mut().unwrap().swap(0, 1);
        for (i, id) in ["A", "B"].iter().enumerate() {
            doc["stages"][i]["id"] = json!(id);
            doc["stages"][i]["nodes"][0]["id"] = json!(format!("{id}1"));
        }
        fs::write(&path, doc.to_string()).unwrap();
        u.poll(Some(&p));
        u.leave(&p, &["stage:A".into()], None).unwrap();
        u.take(&p, &["arrangement".into()], None).unwrap();
        let reloaded = Project::open(&p.path).unwrap();
        u.poll(Some(&reloaded));
        assert_eq!(u.view()["items"][0]["key"], "stage:A");
        u.take(&reloaded, &[], None).unwrap();
        let taken: Value = serde_json::from_slice(&fs::read(&p.path).unwrap()).unwrap();
        assert_eq!(taken["stages"][0]["name"], "new two");
        assert_eq!(taken["stages"][1]["name"], "one");
    }
}
