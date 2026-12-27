//! Which functions on a layer are being changed: a change inside a method on the same layer marks the method, not also
//! the class around it; the class is marked for changes in its own lines. Changes in a task's worktree come first.
use super::watch::Changes;
use archmap_infra::changes::touched_spans;
use serde_json::Value;
use std::collections::HashMap;

type Span = (u64, u64);
type Marks = HashMap<String, HashMap<Span, &'static str>>;

fn span(map: &serde_json::Map<String, Value>) -> Option<(&str, Span)> {
    let file = map.get("file")?.as_str()?;
    let line = map.get("line")?.as_u64()?;
    let end = map.get("endLine")?.as_u64()?;
    Some((file, (line, end.max(line))))
}

fn spans(value: &Value, out: &mut HashMap<String, Vec<Span>>) {
    match value {
        Value::Array(items) => items.iter().for_each(|v| spans(v, out)),
        Value::Object(map) => {
            if let Some((file, range)) = span(map) {
                out.entry(file.to_owned()).or_default().push(range);
            }
            map.values().for_each(|v| spans(v, out));
        }
        _ => {}
    }
}

/// Resolve each file once per source. A task takes priority only over work
/// that touched the same definition, even when the hunks overlap.
pub(super) fn mark(value: &mut Value, changes: &Changes) {
    if changes.is_empty() {
        return;
    }
    let mut all = HashMap::new();
    spans(value, &mut all);
    let mut marks = Marks::new();
    for (file, spans) in all {
        let Some(ranges) = changes.get(&file) else {
            continue;
        };
        let by_span = marks.entry(file).or_default();
        for kind in ["work", "task"] {
            let ranges: Vec<_> = ranges
                .iter()
                .filter_map(|&(a, b, k)| (k == kind).then_some((a, b)))
                .collect();
            if !ranges.is_empty() {
                for hit in touched_spans(&spans, &ranges).0 {
                    by_span.insert(hit, kind);
                }
            }
        }
    }
    mark_among(value, &marks);
}

fn mark_among(value: &mut Value, marks: &Marks) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(|v| mark_among(v, marks)),
        Value::Object(map) => {
            if let Some((file, range)) = span(map)
                && let Some(&kind) = marks.get(file).and_then(|m| m.get(&range))
            {
                map.insert("changed".into(), kind.into());
            }
            map.values_mut().for_each(|v| mark_among(v, marks));
        }
        _ => {}
    }
}
