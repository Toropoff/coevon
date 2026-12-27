//! One locked workspace file, with independent project records. A host may
//! share this file with other versions. Decode only the project being edited.
use super::Prefs;
use serde::de::{MapAccess, Visitor};
use serde::ser::SerializeMap;
use serde_json::value::RawValue;
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Write},
    path::{Path, PathBuf},
};

fn read(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Ok(bytes) => Ok(bytes),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(b"{}".to_vec()),
        Err(e) => Err(e),
    }
}

fn entries(bytes: &[u8]) -> io::Result<BTreeMap<PathBuf, &RawValue>> {
    struct Projects;
    impl<'de> Visitor<'de> for Projects {
        type Value = BTreeMap<PathBuf, &'de RawValue>;
        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("workspace settings indexed by project")
        }
        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut entries = BTreeMap::new();
            while let Some((path, row)) = map.next_entry::<PathBuf, &'de RawValue>()? {
                if entries.insert(path, row).is_some() {
                    return Err(serde::de::Error::custom(
                        "duplicate project in workspace settings",
                    ));
                }
            }
            Ok(entries)
        }
    }
    let mut input = serde_json::Deserializer::from_slice(bytes);
    let rows = serde::Deserializer::deserialize_map(&mut input, Projects)?;
    input.end()?;
    Ok(rows)
}

fn decode(row: &RawValue) -> io::Result<Prefs> {
    let mut prefs: Prefs = serde_json::from_str(row.get())?;
    prefs.identify_orders();
    Ok(prefs)
}

pub fn load_project(path: &Path, key: &Path) -> io::Result<Option<Prefs>> {
    entries(&read(path)?)?.remove(key).map(decode).transpose()
}

#[cfg(test)]
pub fn load_settings(path: &Path) -> io::Result<BTreeMap<PathBuf, Prefs>> {
    entries(&read(path)?)?
        .into_iter()
        .map(|(key, row)| Ok((key, decode(row)?)))
        .collect()
}

pub fn update_settings(
    path: &Path,
    key: &Path,
    edit: impl FnOnce(&mut Option<Prefs>) -> io::Result<()>,
) -> io::Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    fs::create_dir_all(dir)?;
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))?;
    lock.lock()?;
    let bytes = read(path)?;
    let mut others = entries(&bytes)?;
    let mut prefs = others.remove(key).map(decode).transpose()?;
    edit(&mut prefs)?;
    let Some(prefs) = prefs else { return Ok(()) };
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    {
        let mut output = io::BufWriter::new(file.as_file_mut());
        let mut writer = serde_json::Serializer::pretty(&mut output);
        let mut rows = serde::Serializer::serialize_map(&mut writer, Some(others.len() + 1))?;
        for (path, original) in others {
            rows.serialize_entry(&path, original)?;
        }
        rows.serialize_entry(key, &prefs)?;
        rows.end()?;
        output.flush()?;
    }
    file.as_file().sync_all()?;
    // Another program can replace the file without taking our lock. A
    // temporary sharing violation may delay the rename, never replay edit().
    archmap_infra::map_edit::persist_checked(file, path, || {
        if read(path)? == bytes {
            Ok(())
        } else {
            Err(super::conflict())
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn external_replacement_during_edit_cannot_be_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workspace.json");
        fs::write(&file, b"{}").unwrap();
        let other = br#"{"other":{"unrecognized":true}}"#;
        let saved = update_settings(&file, Path::new("p"), |prefs| {
            *prefs = Some(Prefs::default());
            fs::write(&file, other)
        });
        assert!(
            saved
                .unwrap_err()
                .get_ref()
                .is_some_and(|cause| cause.is::<super::super::PrefsConflict>())
        );
        assert_eq!(fs::read(&file).unwrap(), other);
    }

    #[cfg(windows)]
    #[test]
    fn brief_reader_does_not_drop_a_save_or_repeat_the_edit() {
        use std::{os::windows::fs::OpenOptionsExt, thread, time::Duration};
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("workspace.json");
        fs::write(&file, b"{}").unwrap();
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(3)
            .open(&file)
            .unwrap();
        let mut edits = 0;
        thread::scope(|scope| {
            let result = update_settings(&file, Path::new("p"), |prefs| {
                edits += 1;
                let mut value = Prefs::default();
                value.chat.draft = "keep this draft".into();
                *prefs = Some(value);
                scope.spawn(move || {
                    thread::sleep(Duration::from_millis(80));
                    drop(reader);
                });
                Ok(())
            });
            result.unwrap();
        });
        assert_eq!(edits, 1);
        assert_eq!(
            load_project(&file, Path::new("p"))
                .unwrap()
                .unwrap()
                .chat
                .draft,
            "keep this draft"
        );
    }

    #[test]
    fn saving_one_project_does_not_decode_or_rewrite_another_projects_history() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("workspace.json");
        let foreign = r#"{"todos":{"vNext":true}, "untouched":123.4500}"#;
        let active = json!({"panel":{"extra":true}, "chat":{"experiment":4, "turns":[{
            "user":"ask", "response":"reply", "actual":"local", "failed":false,
            "session":1, "mode":"Ask", "model":"test", "foreignUsage":[3,2,1]
        }]}, "todos":[{"step":"A1", "note":"keep", "checked":true, "labels":["user"]}]});
        let text = format!(r#"{{"other":{foreign},"active":{active}}}"#);
        fs::write(&file, &text).unwrap();
        let key = Path::new("active");
        assert!(load_project(&file, Path::new("other")).is_err());
        assert_eq!(load_project(&file, key).unwrap().unwrap().todos.len(), 1);
        assert_eq!(fs::read_to_string(&file).unwrap(), text);
        update_settings(&file, key, |entry| {
            entry.as_mut().unwrap().chat.draft = "edited".into();
            Ok(())
        })
        .unwrap();
        let saved = fs::read_to_string(&file).unwrap();
        assert!(saved.contains(foreign));
        let all: Value = serde_json::from_str(&saved).unwrap();
        let after = &all["active"];
        assert_eq!(after["chat"]["draft"], "edited");
        for path in [
            "/panel",
            "/chat/experiment",
            "/chat/turns/0/foreignUsage",
            "/todos/0/labels",
        ] {
            assert_eq!(after.pointer(path), active.pointer(path), "{path}");
        }
    }

    #[test]
    fn invalid_selected_records_and_ambiguous_files_cannot_be_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("workspace.json");
        for raw in [
            r#"{"p":{"todos":{}}}"#,
            r#"{"p":null}"#,
            r#"{"p":{},"p":{}}"#,
            r#"{"p":{},"other":{]"#,
            r#"{"p":{}} {}"#,
        ] {
            fs::write(&file, raw).unwrap();
            let key = Path::new("p");
            assert!(load_project(&file, key).is_err(), "{raw}");
            assert!(
                update_settings(&file, key, |entry| {
                    *entry = Some(Prefs::default());
                    Ok(())
                })
                .is_err(),
                "{raw}"
            );
            assert_eq!(fs::read_to_string(&file).unwrap(), raw);
        }
    }

    #[test]
    fn both_windows_keep_the_same_ids_when_migrating_identical_orders() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("workspace.json");
        let basket = json!({"step":"A1", "note":"repeat", "checked":true,
            "legacy_item":{"ids":["A1"],"note":"repeat"}});
        fs::write(&file, json!({"p":{"todos":[basket,basket]}}).to_string()).unwrap();
        let key = Path::new("p");
        let read = || load_project(&file, key).unwrap().unwrap();
        let mut a = read();
        let mut b = read();
        let original = a.snapshot();
        let saved = b.snapshot();
        assert_eq!(a.todos, b.todos);
        assert_ne!(a.todos[0].order_id, a.todos[1].order_id);
        let doc = serde_json::from_value(json!({"project":"shop","stages":[]})).unwrap();
        a.todos[0].rewrite("edited".into()).unwrap();
        a.todos.swap(0, 1);
        b.todos[0].checked = false;
        super::super::save_changes(&file, key, &original, &a, &doc).unwrap();
        super::super::save_changes(&file, key, &saved, &b, &doc).unwrap();
        let after = read();
        assert_eq!(after.todos[0], b.todos[1]);
        let changed = &after.todos[1];
        assert_eq!(changed.note, "edited");
        assert_eq!(changed.legacy_item.as_ref().unwrap().note, "edited");
        assert_eq!(changed.order_id, b.todos[0].order_id);
        assert!(!changed.checked);
        let bytes = fs::read(&file).unwrap();
        b.todos[0].rewrite("overwrite".into()).unwrap();
        assert!(super::super::save_changes(&file, key, &saved, &b, &doc).is_err());
        assert_eq!(fs::read(&file).unwrap(), bytes);
    }
}
