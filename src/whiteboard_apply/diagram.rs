use std::collections::{HashMap, HashSet, VecDeque};

use schemars::JsonSchema;
use serde::Deserialize;

use super::{
    Endpoint, MAX_OPS, NewElement, Operation, Rect, Side, WhiteboardPatch, valid_reference,
    valid_text,
};

/// A diagram with unique node and optional edge IDs. Use at most 128 nodes
/// and edges combined. Every edge connects two distinct nodes in this diagram.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Diagram {
    #[schemars(range(min = 1, max = 1))]
    version: u32,
    #[serde(default)]
    origin: [f32; 2],
    #[schemars(length(min = 1, max = 128))]
    nodes: Vec<Node>,
    #[serde(default)]
    #[schemars(length(max = 127))]
    edges: Vec<Edge>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Node {
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$"))]
    id: String,
    label: String,
    #[serde(default)]
    shape: Shape,
}

#[derive(Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Shape {
    #[default]
    Rect,
    Diamond,
    Ellipse,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Edge {
    #[schemars(length(min = 1, max = 64), regex(pattern = r"^[A-Za-z0-9_-]+$"))]
    /// Optional receipt reference, unique across nodes and edges.
    id: Option<String>,
    /// ID of the source node in this diagram.
    from: String,
    /// ID of a different target node in this diagram.
    to: String,
}

impl Diagram {
    pub(crate) fn into_patch(self) -> Result<WhiteboardPatch, String> {
        let count = self.nodes.len();
        let operation_count = count.saturating_add(self.edges.len());
        if self.version != 1 || count == 0 || operation_count > MAX_OPS {
            return Err(format!(
                "provide a version 1 diagram with at least one node and at most {MAX_OPS} total nodes and edges"
            ));
        }
        let mut nodes = HashMap::with_capacity(count);
        for (index, node) in self.nodes.iter().enumerate() {
            if !valid_reference(&node.id) || nodes.insert(node.id.as_str(), index).is_some() {
                return Err(format!(
                    "invalid or duplicate diagram node ID: {:?}",
                    node.id
                ));
            }
        }
        let mut edges = HashSet::new();
        let mut incoming = vec![0; count];
        let mut outgoing = vec![Vec::new(); count];
        let mut connections = Vec::with_capacity(self.edges.len());
        for edge in &self.edges {
            if let Some(id) = &edge.id
                && (!valid_reference(id)
                    || nodes.contains_key(id.as_str())
                    || !edges.insert(id.as_str()))
            {
                return Err(format!("invalid or duplicate diagram edge ID: {id:?}"));
            }
            let find = |id: &str| {
                nodes
                    .get(id)
                    .copied()
                    .ok_or_else(|| format!("diagram edge references unknown node {id:?}"))
            };
            let from = find(&edge.from)?;
            let to = find(&edge.to)?;
            if from == to {
                return Err(format!(
                    "diagram edges must connect distinct nodes: {:?}",
                    edge.from
                ));
            }
            outgoing[from].push(to);
            incoming[to] += 1;
            connections.push((from, to));
        }
        let mut queue: VecDeque<_> = (0..count).filter(|&id| incoming[id] == 0).collect();
        let mut columns = vec![0; count];
        let mut last = None;
        while let Some(id) = queue.pop_front() {
            let column = columns[id];
            last = Some(last.map_or(column, |seen: usize| seen.max(column)));
            for &target in &outgoing[id] {
                columns[target] = columns[target].max(column + 1);
                incoming[target] -= 1;
                if incoming[target] == 0 {
                    queue.push_back(target);
                }
            }
        }
        // Remaining nodes belong to or are downstream of a cycle. Keep them
        // in input order, in the next column rather than dropping their edges.
        for (id, column) in columns.iter_mut().enumerate() {
            if incoming[id] != 0 {
                *column = last.map_or(0, |column| column + 1);
            }
        }
        let mut rows = vec![0; count];
        let first_node = self.nodes[0].id.clone();
        let mut ops = Vec::with_capacity(operation_count);
        for (node, &column) in self.nodes.into_iter().zip(&columns) {
            let row = &mut rows[column];
            let bounds = Rect {
                x: self.origin[0] + 230. * column as f32,
                y: self.origin[1] + 108. * *row as f32,
                width: 144.,
                height: 64.,
                rotation: None,
            };
            bounds.apply(2., 0.)?;
            if !valid_text(&node.label) {
                return Err(format!("diagram label for {:?} exceeds 16 KiB", node.id));
            }
            *row += 1;
            let label = Some(node.label);
            let element = match node.shape {
                Shape::Rect => NewElement::Rect { bounds, label },
                Shape::Diamond => NewElement::Diamond { bounds, label },
                Shape::Ellipse => NewElement::Ellipse { bounds, label },
            };
            ops.push(Operation::Create {
                reference: Some(node.id),
                element,
            });
        }
        for (edge, (from, to)) in self.edges.into_iter().zip(connections) {
            let (source, target) = match columns[from].cmp(&columns[to]) {
                std::cmp::Ordering::Less if columns[to] - columns[from] > 1 => {
                    (Side::Top, Side::Top)
                }
                std::cmp::Ordering::Less => (Side::Right, Side::Left),
                std::cmp::Ordering::Greater => (Side::Left, Side::Right),
                std::cmp::Ordering::Equal if from < to => (Side::Bottom, Side::Top),
                std::cmp::Ordering::Equal => (Side::Top, Side::Bottom),
            };
            ops.push(Operation::Connect {
                reference: edge.id,
                from: Endpoint::Created {
                    reference: edge.from,
                    side: source,
                },
                to: Endpoint::Created {
                    reference: edge.to,
                    side: target,
                },
                dashed: false,
                behind: Some(first_node.clone()),
            });
        }
        Ok(WhiteboardPatch {
            version: self.version,
            ops,
        })
    }
}
