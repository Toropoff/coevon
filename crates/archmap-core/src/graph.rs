use super::{Fields, MapDocument, Stage};
use serde_json::Value;
use std::collections::{HashMap, VecDeque};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Both,
}
#[derive(Clone, Debug)]
pub struct Edge {
    pub source: String,
    pub target: String,
    pub kind: String,
    pub label: String,
    pub trace_only: bool,
    pub metadata: Fields,
}
impl Edge {
    fn new(from: &str, to: &str, kind: &str, label: &str) -> Self {
        let mut metadata = Fields::new();
        for (k, v) in [("evidence", "manual"), ("certainty", "resolved")] {
            metadata.insert(k.into(), v.into());
        }
        metadata.insert("legacy".into(), false.into());
        Self {
            source: from.into(),
            target: to.into(),
            kind: kind.into(),
            label: label.into(),
            trace_only: false,
            metadata,
        }
    }
}
impl MapDocument {
    /// Map-declared relations. Inferred code-to-module relations belong to the adapter.
    pub fn edges(&self) -> Vec<Edge> {
        let mut uses = vec![];
        for n in self.nodes() {
            let mut mods = serde_json::Map::new();
            for m in &n.modules {
                let (id, how) = m.split_once(':').unwrap_or((m, "用"));
                mods.insert(id.into(), if how.is_empty() { "用" } else { how }.into());
            }
            for (module, how) in mods {
                let how = how.as_str().unwrap_or("用");
                let (a, b) = if matches!(how, "收" | "读" | "中断") {
                    (&module, &n.id)
                } else {
                    (&n.id, &module)
                };
                let mut edge = Edge::new(a, b, "uses", how);
                edge.metadata.insert("auto".into(), false.into());
                if how == "用" {
                    uses.push(edge.clone());
                    std::mem::swap(&mut edge.source, &mut edge.target);
                    edge.trace_only = true;
                }
                uses.push(edge);
            }
        }
        self.edges_with_uses(uses)
    }

    /// Compose the map with already resolved module uses, preserving trace order.
    pub fn edges_with_uses(&self, uses: Vec<Edge>) -> Vec<Edge> {
        let mut edges = vec![];
        for s in &self.stages {
            if !s.parallel {
                edges.extend(
                    s.nodes
                        .windows(2)
                        .map(|pair| Edge::new(&pair[0].id, &pair[1].id, "seq", "")),
                );
            }
        }
        let main: Vec<_> = self
            .stages
            .iter()
            .filter(|s| s.main && !s.nodes.is_empty())
            .collect();
        fn boundary(stage: &Stage, first: bool) -> &[super::Node] {
            if stage.parallel {
                &stage.nodes
            } else if first {
                &stage.nodes[..1]
            } else {
                &stage.nodes[stage.nodes.len() - 1..]
            }
        }
        // A system map (several repositories on one map) gives each system its own main path: the last main stage of
        // one repository does not hand off to the first of the next, only the connections found in the code join them.
        let per_system = self
            .extra
            .get("main_per_system")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        for pair in main.windows(2) {
            if per_system && pair[0].extra.get("system") != pair[1].extra.get("system") {
                continue;
            }
            for a in boundary(pair[0], false) {
                for b in boundary(pair[1], true) {
                    edges.push(Edge::new(
                        &a.id,
                        &b.id,
                        "handoff",
                        pair[0]
                            .extra
                            .get("handoff")
                            .and_then(Value::as_str)
                            .unwrap_or(""),
                    ));
                }
            }
        }
        // Resolve both ends of each declared link without scanning all stages again.
        let mut stages = HashMap::with_capacity(self.stages.len());
        for stage in &self.stages {
            stages.entry(stage.id.as_str()).or_insert(stage);
        }
        for (list, kind) in [("loops", "loop"), ("links", "link")] {
            for row in self
                .extra
                .get(list)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                if let (Some(from), Some(to)) = (row["from"].as_str(), row["to"].as_str()) {
                    let from = stages
                        .get(from)
                        .and_then(|s| s.nodes.last())
                        .map_or(from, |n| &n.id);
                    let to = stages
                        .get(to)
                        .and_then(|s| s.nodes.first())
                        .map_or(to, |n| &n.id);
                    let mut e = Edge::new(from, to, kind, row["label"].as_str().unwrap_or(""));
                    for key in [
                        "evidence",
                        "certainty",
                        "legacy",
                        "source",
                        "ref",
                        "at",
                        "evidence_details",
                    ] {
                        if let Some(v) = row.get(key) {
                            e.metadata.insert(
                                if key == "source" {
                                    "evidence_source"
                                } else {
                                    key
                                }
                                .into(),
                                v.clone(),
                            );
                        }
                    }
                    edges.push(e);
                }
            }
        }
        edges.extend(uses);
        for m in &self.modules {
            edges.extend(m.via.iter().map(|to| Edge::new(&m.id, to, "via", "经由")));
        }
        edges
    }
}
type Adjacency<'a> = HashMap<&'a str, Vec<(&'a str, &'a Edge)>>;
#[derive(Default)]
pub struct BusinessGraph<'a> {
    forward: Adjacency<'a>,
    backward: Adjacency<'a>,
    has_via: bool,
}
impl<'a> BusinessGraph<'a> {
    pub fn new(edges: &'a [Edge]) -> Self {
        let mut graph = Self::default();
        for e in edges.iter().filter(|e| e.kind != "loop") {
            graph
                .forward
                .entry(&e.source)
                .or_default()
                .push((&e.target, e));
            graph
                .backward
                .entry(&e.target)
                .or_default()
                .push((&e.source, e));
            graph.has_via |= e.kind == "via";
        }
        graph
    }
    pub fn trace(&self, start: &str, direction: Direction) -> Vec<(String, usize)> {
        self.trace_many([start], direction)
    }

    /// Union of the traces, excluding every selected start. Seeding the
    /// queue once keeps large overlapping ranges linear in the graph size.
    pub fn trace_many<'s>(
        &self,
        starts: impl IntoIterator<Item = &'s str>,
        direction: Direction,
    ) -> Vec<(String, usize)> {
        let (primary, opposite) = match direction {
            Direction::Up => (&self.backward, &self.forward),
            Direction::Down | Direction::Both => (&self.forward, &self.backward),
        };
        let both = direction == Direction::Both;
        // Reaching a module via a bridge enables return calls but disables
        // another bridge. Both arrivals matter, even at different depths.
        const DIRECT: u8 = 1;
        const VIA: u8 = 2;
        let mut seen = HashMap::new();
        let mut queue = VecDeque::new();
        for start in starts {
            if seen.insert(start, DIRECT | VIA).is_none() {
                queue.push_back((start, false, 0));
            }
        }
        let mut result = vec![];
        while let Some((node, via, depth)) = queue.pop_front() {
            // Via is the only edge followed against a one-way trace, never twice in a row.
            let reverse = if both || (self.has_via && !via) {
                opposite.get(node)
            } else {
                None
            };
            let reverse = reverse
                .into_iter()
                .flatten()
                .filter(|(_, edge)| both || edge.kind == "via");
            for &(dest, e) in primary.get(node).into_iter().flatten().chain(reverse) {
                if (via && e.kind == "via") || (e.trace_only && depth != 0 && !via) {
                    continue;
                }
                let arrived_via = e.kind == "via";
                let state = if arrived_via { VIA } else { DIRECT };
                let visits = seen.entry(dest).or_default();
                if *visits & state != 0 {
                    continue;
                }
                if *visits == 0 {
                    result.push((dest.to_owned(), depth + 1));
                }
                *visits |= state;
                queue.push_back((dest, arrived_via, depth + 1));
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn overlapping_selections_equal_the_nearest_of_the_independent_traces() {
        let mut edges = vec![
            Edge::new("start", "one", "seq", ""),
            Edge::new("one", "two", "via", ""),
            Edge::new("two", "three", "via", ""),
            Edge::new("two", "four", "uses", ""),
            Edge::new("four", "one", "link", ""),
            Edge::new("three", "start", "link", ""),
            Edge::new("four", "hidden", "loop", ""),
        ];
        edges[3].trace_only = true;
        let graph = BusinessGraph::new(&edges);
        let nodes = ["start", "one", "two", "three", "four", "absent"];
        for dir in [Direction::Up, Direction::Down, Direction::Both] {
            for mask in 0..1 << nodes.len() {
                let mut wanted = HashMap::new();
                let mut starts = Vec::new();
                for (i, id) in nodes.iter().enumerate() {
                    if mask & (1 << i) == 0 {
                        continue;
                    }
                    starts.extend([*id, *id]);
                    for (hit, depth) in graph.trace(id, dir) {
                        let best = wanted.entry(hit).or_insert(depth);
                        *best = (*best).min(depth);
                    }
                }
                for id in &starts {
                    wanted.remove(*id);
                }
                let got = graph.trace_many(starts, dir);
                assert_eq!(got.len(), wanted.len());
                assert_eq!(got.into_iter().collect::<HashMap<_, _>>(), wanted);
            }
        }
    }

    #[test]
    fn a_later_via_arrival_unlocks_a_return_call_without_changing_the_shortest_distance() {
        let mut back = Edge::new("X", "caller", "uses", "");
        back.trace_only = true;
        let mut edges = [
            Edge::new("start", "X", "uses", ""),
            Edge::new("start", "Y", "uses", ""),
            Edge::new("X", "Y", "via", ""),
            back,
        ];
        let expected = vec![("X".into(), 1), ("Y".into(), 1), ("caller".into(), 3)];
        assert_eq!(
            BusinessGraph::new(&edges).trace("start", Direction::Down),
            expected
        );
        for edge in &mut edges {
            std::mem::swap(&mut edge.source, &mut edge.target);
        }
        assert_eq!(
            BusinessGraph::new(&edges).trace("start", Direction::Up),
            expected
        );
    }

    #[test]
    fn a_second_bridge_needs_an_intervening_normal_edge() {
        let mut edges = vec![
            Edge::new("S", "X", "via", ""),
            Edge::new("X", "Z", "via", ""),
            Edge::new("Z", "S", "loop", ""),
        ];
        assert_eq!(
            BusinessGraph::new(&edges).trace("S", Direction::Both),
            [("X".into(), 1)]
        );
        edges.push(Edge::new("S", "Y", "link", ""));
        edges.push(Edge::new("Y", "X", "uses", ""));
        assert_eq!(
            BusinessGraph::new(&edges).trace("S", Direction::Down),
            [("X".into(), 1), ("Y".into(), 1), ("Z".into(), 3)]
        );
    }

    #[test]
    fn links_resolve_stage_boundaries_and_preserve_node_endpoints() {
        let map: MapDocument = serde_json::from_value(serde_json::json!({
            "project":"example",
            "stages":[{"id":"A","nodes":[{"id":"A1","title":"first"},{"id":"A2","title":"last"}]},
                      {"id":"B","nodes":[{"id":"B1","title":"next"}]}],
            "links":[{"from":"A","to":"B"},{"from":"B1","to":"A"}]
        }))
        .unwrap();
        let links: Vec<_> = map
            .edges()
            .into_iter()
            .filter(|e| e.kind == "link")
            .map(|e| (e.source, e.target))
            .collect();
        assert_eq!(
            links,
            [
                ("A2".to_owned(), "B1".to_owned()),
                ("B1".to_owned(), "A1".to_owned())
            ]
        );
    }
}
