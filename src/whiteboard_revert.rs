use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
};

use gpui_whiteboard::{Element, ElementKind, Scene};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{whiteboard_apply::PublicAffected, workspace::parse_id};

// A large paste remains visible in the journal without retaining unbounded
// preimages. Normal typed batches fit well below this per-change limit.
const MAX_RECOVERY_BYTES: usize = 1024 * 1024;

#[derive(Deserialize, Serialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum HistoryRequest {
    RevertWhiteboardChange { change: String, key: Option<String> },
}

pub(crate) struct RevertRequest<'a> {
    pub change: i64,
    pub key: Option<&'a str>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct RevertReport {
    pub reverted_change: String,
    pub document: String,
    pub board: String,
    pub revision: String,
    pub change_id: Option<String>,
    pub dry_run: bool,
    pub affected: PublicAffected,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<crate::whiteboard_layout::LayoutDelta>,
}

#[derive(Deserialize, Serialize, JsonSchema)]
pub(crate) struct RevertReply {
    pub revert: RevertReport,
}

impl HistoryRequest {
    pub(crate) fn prepare(&self) -> Result<RevertRequest<'_>, &'static str> {
        let Self::RevertWhiteboardChange { change, key } = self;
        let change = parse_id(change, "chg_")
            .ok_or("provide a Whiteboard change ID from sp whiteboard watch")?;
        let key = key.as_deref();
        if key.is_some_and(|key| key.trim().is_empty() || key.len() > 128) {
            return Err("the idempotency key must contain 1–128 bytes");
        }
        Ok(RevertRequest { change, key })
    }

    pub(crate) fn is_write(&self) -> bool {
        matches!(self, Self::RevertWhiteboardChange { key: Some(_), .. })
    }
}

pub(crate) fn parse_cli(args: &[OsString]) -> Option<HistoryRequest> {
    let [verb, change, flags @ ..] = args else {
        return None;
    };
    if verb != "revert" {
        return None;
    }
    let change = change.to_str()?.to_owned();
    let flags = if flags.last().is_some_and(|arg| arg == "--json") {
        &flags[..flags.len() - 1]
    } else {
        flags
    };
    let key = match flags {
        [flag] if flag == "--dry-run" => None,
        [flag, key] if flag == "--idempotency-key" => Some(key.to_str()?.to_owned()),
        _ => return None,
    };
    Some(HistoryRequest::RevertWhiteboardChange { change, key })
}

/// Exact changed records and the order context needed to restore them, not
/// a former camera or a full-board scene.
#[derive(Deserialize, Serialize)]
pub(crate) struct Recovery<T = Element> {
    records: Vec<Record<T>>,
    order: OrderContext,
    anchors: Vec<AnchorGuard>,
}

#[derive(Deserialize, Serialize)]
struct Record<T> {
    id: u64,
    before: Option<T>,
    after: Option<T>,
}

#[derive(Deserialize, Serialize)]
struct OrderContext {
    before: Vec<u64>,
    after: Vec<u64>,
    positioned: Vec<u64>,
}

#[derive(Deserialize, Serialize)]
struct AnchorGuard {
    edge: u64,
    target: u64,
    connector: usize,
    digest: Option<[u8; 32]>,
}

pub(crate) struct RestoredOrder {
    original: Vec<u64>,
    steps: Vec<OrderStep>,
}

struct OrderStep {
    element: u64,
    original_index: usize,
    crossings: Vec<(u64, bool)>,
}

impl RestoredOrder {
    pub(crate) fn subjects(&self) -> Vec<u64> {
        self.steps.iter().map(|step| step.element).collect()
    }

    pub(crate) fn project(&self, elements: &mut Vec<Element>) -> bool {
        if self.steps.is_empty() {
            return true;
        }
        let ids: HashSet<_> = self.steps.iter().map(|step| step.element).collect();
        // Drain the restored records first; they cannot serve as anchors
        // until their own position has been projected.
        let mut moving: HashMap<_, _> = elements
            .extract_if(.., |element| ids.contains(&element.id))
            .map(|element| (element.id, element))
            .collect();
        for step in &self.steps {
            let Some(element) = moving.remove(&step.element) else {
                continue;
            };
            let indexes = ranks(elements.iter().map(|item| item.id));
            let mut lower = 0;
            let mut upper = elements.len();
            for &(id, was_left) in &step.crossings {
                if let Some(&index) = indexes.get(&id) {
                    if was_left {
                        lower = lower.max(index + 1);
                    } else {
                        upper = upper.min(index);
                    }
                }
            }
            if lower > upper {
                return false;
            }
            // New elements never become inverse anchors, including when
            // projecting the same restoration into older Undo snapshots.
            let right = self.original[step.original_index + 1..]
                .iter()
                .find_map(|id| indexes.get(id));
            let left = self.original[..step.original_index]
                .iter()
                .rev()
                .find_map(|id| indexes.get(id));
            let insert = right
                .copied()
                .or_else(|| left.map(|left| left + 1))
                .unwrap_or(0);
            elements.insert(insert.clamp(lower, upper), element);
        }
        true
    }
}

impl OrderContext {
    fn inverse(self, current: &HashMap<u64, (usize, &Element)>) -> Result<RestoredOrder, String> {
        let before = ranks(self.before.iter().copied());
        let after = ranks(self.after.iter().copied());
        let mut steps = Vec::new();
        for id in self.positioned {
            let old_at = before.get(&id).copied();
            let new_at = after.get(&id).copied();
            let mut crossings = Vec::new();
            if let Some(new_at) = new_at {
                let actual = current[&id].0;
                for (other, before_at) in &before {
                    let Some(&new_other) = after.get(other) else {
                        continue;
                    };
                    if *other == id
                        || old_at
                            .is_some_and(|old_at| (*before_at < old_at) == (new_other < new_at))
                    {
                        continue;
                    }
                    if current
                        .get(other)
                        .is_some_and(|(position, _)| (*position < actual) != (new_other < new_at))
                    {
                        return Err(format!(
                            "element el_{id} was reordered after the named change"
                        ));
                    }
                    if let Some(old_at) = old_at {
                        crossings.push((*other, *before_at < old_at));
                    }
                }
            }
            if let Some(original_index) = old_at {
                steps.push(OrderStep {
                    element: id,
                    original_index,
                    crossings,
                });
            }
        }
        steps.sort_unstable_by_key(|step| step.original_index);
        Ok(RestoredOrder {
            original: self.before,
            steps,
        })
    }
}

fn ranks(ids: impl Iterator<Item = u64>) -> HashMap<u64, usize> {
    ids.enumerate().map(|(index, id)| (id, index)).collect()
}

impl Recovery<Element> {
    pub(crate) fn encode(
        before: &[std::sync::Arc<Element>],
        after: &[std::sync::Arc<Element>],
        subjects: Option<&[u64]>,
    ) -> Result<Option<String>, serde_json::Error> {
        let old: HashMap<_, _> = before.iter().map(|item| (item.id, item.as_ref())).collect();
        let new: HashMap<_, _> = after.iter().map(|item| (item.id, item.as_ref())).collect();
        let mut positioned: HashSet<_> = old
            .keys()
            .filter(|id| !new.contains_key(id))
            .copied()
            .collect();
        let old_order: Vec<_> = before
            .iter()
            .filter(|item| new.contains_key(&item.id))
            .map(|item| item.id)
            .collect();
        let new_order: Vec<_> = after
            .iter()
            .filter(|item| old.contains_key(&item.id))
            .map(|item| item.id)
            .collect();
        if old_order != new_order {
            let old_ranks = ranks(old_order.iter().copied());
            let new_ranks = ranks(new_order.iter().copied());
            if let Some(subjects) = subjects {
                for &id in subjects {
                    let (Some(&left), Some(&right)) = (old_ranks.get(&id), new_ranks.get(&id))
                    else {
                        continue;
                    };
                    if old_order
                        .iter()
                        .copied()
                        .any(|other| (old_ranks[&other] < left) != (new_ranks[&other] < right))
                    {
                        positioned.insert(id);
                    }
                }
            } else {
                positioned.extend(
                    new_order
                        .into_iter()
                        .enumerate()
                        .filter_map(|(rank, id)| (old_ranks[&id] != rank).then_some(id)),
                );
            }
        }
        let mut records = Vec::new();
        for item in after {
            let before = old.get(&item.id).copied();
            if !same_record(before, Some(item.as_ref())) || positioned.contains(&item.id) {
                records.push(Record {
                    id: item.id,
                    before,
                    after: Some(item.as_ref()),
                });
            }
        }
        records.extend(
            before
                .iter()
                .filter(|item| !new.contains_key(&item.id))
                .map(|item| Record {
                    id: item.id,
                    before: Some(item.as_ref()),
                    after: None,
                }),
        );
        let anchors = records
            .iter()
            .filter_map(|item| item.before)
            .flat_map(|edge| connector_guards(edge, |id| old.get(&id).copied()))
            .collect();
        let order = if positioned.is_empty() {
            OrderContext {
                before: Vec::new(),
                after: Vec::new(),
                positioned: Vec::new(),
            }
        } else {
            let mut positioned: Vec<_> = positioned.into_iter().collect();
            positioned.sort_unstable();
            OrderContext {
                before: before.iter().map(|item| item.id).collect(),
                after: after.iter().map(|item| item.id).collect(),
                positioned,
            }
        };
        let recovery = Recovery {
            records,
            order,
            anchors,
        };
        let encoded = serde_json::to_string(&recovery)?;
        Ok((encoded.len() <= MAX_RECOVERY_BYTES).then_some(encoded))
    }

    pub(crate) fn reverse(self, scene: &mut Scene) -> Result<RestoredOrder, String> {
        let current: HashMap<_, _> = scene
            .elements
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id, (index, item)))
            .collect();
        for item in &self.records {
            if !same_record(
                current.get(&item.id).map(|(_, element)| *element),
                item.after.as_ref(),
            ) {
                return Err(format!(
                    "element el_{} changed after the named change",
                    item.id
                ));
            }
        }
        let order = self.order.inverse(&current)?;
        let touched: HashSet<_> = self.records.iter().map(|item| item.id).collect();
        let guards = self
            .anchors
            .into_iter()
            .chain(
                scene
                    .elements
                    .iter()
                    .filter(|element| !touched.contains(&element.id))
                    .flat_map(|edge| {
                        connector_guards(edge, |id| current.get(&id).map(|(_, element)| *element))
                    })
                    .filter(|guard| touched.contains(&guard.target)),
            )
            .collect::<Vec<_>>();
        let mut prior: HashMap<_, _> = self
            .records
            .into_iter()
            .map(|item| (item.id, item.before))
            .collect();
        scene.elements.retain_mut(|element| {
            if let Some(before) = prior.remove(&element.id) {
                let Some(before) = before else {
                    return false;
                };
                *element = before;
            }
            true
        });
        scene.elements.extend(prior.into_values().flatten());
        if !order.project(&mut scene.elements) {
            return Err("later paint order conflicts with the recorded positions".into());
        }
        validate_connectors(&scene.elements, &guards)?;
        Ok(order)
    }
}

fn same_record(found: Option<&Element>, expected: Option<&Element>) -> bool {
    match (found, expected) {
        (None, None) => true,
        (Some(found), Some(expected)) => found.content_eq(expected),
        _ => false,
    }
}

fn connector_guards<'a>(
    edge: &Element,
    lookup: impl Fn(u64) -> Option<&'a Element>,
) -> impl Iterator<Item = AnchorGuard> {
    let anchors = match &edge.kind {
        ElementKind::Line(segment) | ElementKind::Arrow(segment) => {
            [segment.start_anchor, segment.end_anchor]
        }
        _ => [None, None],
    };
    anchors
        .into_iter()
        .flatten()
        .map(move |anchor| AnchorGuard {
            edge: edge.id,
            target: anchor.element_id,
            connector: anchor.connector,
            digest: anchor_digest(lookup(anchor.element_id), anchor.connector),
        })
}

fn anchor_digest(element: Option<&Element>, connector: usize) -> Option<[u8; 32]> {
    let element = element?;
    let mut hash = Sha256::new();
    if let ElementKind::Text(text) = &element.kind {
        element.connector_position(connector)?;
        hash.update(b"text");
        for value in [text.x, text.y, text.size, text.rotation] {
            hash.update(value.to_bits().to_be_bytes());
        }
        hash.update(text.content.as_bytes());
    } else {
        hash.update(b"point");
        for value in element.connector_position(connector)? {
            hash.update(value.to_bits().to_be_bytes());
        }
    }
    Some(hash.finalize().into())
}

fn validate_connectors(elements: &[Element], guards: &[AnchorGuard]) -> Result<(), String> {
    let lookup: HashMap<_, _> = elements
        .iter()
        .map(|element| (element.id, element))
        .collect();
    for guard in guards {
        if guard.digest.is_none()
            || guard.digest != anchor_digest(lookup.get(&guard.target).copied(), guard.connector)
        {
            return Err(format!(
                "connector el_{} depends on an element that changed",
                guard.edge
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::whiteboard_apply::{AppliedPatch, WhiteboardPatch};
    use serde_json::{Value, json};
    use std::sync::Arc;

    fn apply(scene: &mut Scene, ops: Value) -> anyhow::Result<AppliedPatch> {
        let patch: WhiteboardPatch = serde_json::from_value(json!({"version": 1, "ops": ops}))?;
        patch.apply(scene).map_err(anyhow::Error::msg)
    }

    fn shape(x: f32) -> Value {
        json!({"op":"create","element":{"kind":"rect","bounds":{"x":x,"y":100,"width":80,"height":40}}})
    }

    fn snapshot(scene: &Scene) -> Vec<Arc<Element>> {
        scene.elements.iter().cloned().map(Arc::new).collect()
    }

    fn journal_record(
        before: &[Arc<Element>],
        after: &Scene,
        changes: &AppliedPatch,
    ) -> anyhow::Result<Recovery> {
        let recovery = Recovery::encode(before, &snapshot(after), Some(&changes.order_subjects))?
            .ok_or_else(|| anyhow::anyhow!("missing inverse data"))?;
        Ok(serde_json::from_str(&recovery)?)
    }

    #[test]
    fn inverse_restores_deleted_identity_and_order_around_a_later_insertion() -> anyhow::Result<()>
    {
        let mut scene = Scene::default();
        apply(&mut scene, json!([shape(100.), shape(250.), shape(400.)]))?;
        let before = snapshot(&scene);
        let edits = apply(
            &mut scene,
            json!([
                {"op":"delete","id":"el_1"},
                {"op":"reorder","id":"el_2","position":{"before":"el_0"}}
            ]),
        )?;
        let recovery = journal_record(&before, &scene, &edits)?;
        apply(&mut scene, json!([shape(560.)]))?;
        let later = scene.elements.last().cloned();
        recovery.reverse(&mut scene).map_err(anyhow::Error::msg)?;
        assert_eq!(snapshot(&scene)[..3], before);
        assert_eq!(scene.elements.last(), later.as_ref());
        assert_eq!(scene.next_element_id, 4);
        Ok(())
    }

    #[test]
    fn inverse_refuses_to_orphan_a_connector_created_later() -> anyhow::Result<()> {
        let mut scene = Scene::default();
        apply(&mut scene, json!([shape(100.)]))?;
        let before = snapshot(&scene);
        let added = apply(&mut scene, json!([shape(400.)]))?;
        let recovery = journal_record(&before, &scene, &added)?;
        apply(
            &mut scene,
            json!([{"op":"connect","from":{"id":"el_0","side":"right"},"to":{"id":"el_1","side":"left"}}]),
        )?;
        assert!(recovery.reverse(&mut scene.clone()).is_err());
        Ok(())
    }
    #[test]
    fn inverse_captures_the_reorder_even_when_the_forward_anchor_was_deleted() -> anyhow::Result<()>
    {
        let mut scene = Scene::default();
        apply(&mut scene, json!([shape(100.), shape(250.), shape(400.)]))?;
        let before = snapshot(&scene);
        let edits = apply(
            &mut scene,
            json!([
                {"op":"reorder","id":"el_0","position":{"after":"el_2"}},
                {"op":"delete","id":"el_2"}
            ]),
        )?;
        journal_record(&before, &scene, &edits)?
            .reverse(&mut scene)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(snapshot(&scene), before);
        Ok(())
    }

    #[test]
    fn inverse_preserves_incidental_neighbor_reordering() -> anyhow::Result<()> {
        let mut scene = Scene::default();
        apply(
            &mut scene,
            json!([shape(100.), shape(210.), shape(330.), shape(480.)]),
        )?;
        let before = snapshot(&scene);
        let edits = apply(
            &mut scene,
            json!([{"op":"reorder","id":"el_2","position":{"before":"el_1"}}]),
        )?;
        let recovery = journal_record(&before, &scene, &edits)?;
        apply(
            &mut scene,
            json!([{"op":"reorder","id":"el_0","position":{"after":"el_3"}}]),
        )?;
        recovery.reverse(&mut scene).map_err(anyhow::Error::msg)?;
        assert_eq!(
            scene
                .elements
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![1, 2, 3, 0]
        );
        Ok(())
    }

    #[test]
    fn restoration_finds_more_distant_anchors_and_projects_into_native_history()
    -> anyhow::Result<()> {
        let mut scene = Scene::default();
        apply(
            &mut scene,
            json!([shape(100.), shape(210.), shape(330.), shape(480.)]),
        )?;
        let before = snapshot(&scene);
        let edits = apply(&mut scene, json!([{"op":"delete","id":"el_1"}]))?;
        let recovery = journal_record(&before, &scene, &edits)?;
        apply(
            &mut scene,
            json!([{"op":"delete","id":"el_0"},{"op":"delete","id":"el_2"}]),
        )?;
        let order = recovery.reverse(&mut scene).map_err(anyhow::Error::msg)?;
        assert_eq!(
            scene
                .elements
                .iter()
                .map(|item| item.id)
                .collect::<Vec<_>>(),
            vec![1, 3]
        );
        let mut undo = [0, 2, 3, 1]
            .into_iter()
            .map(|id| before[id].as_ref().clone())
            .collect();
        assert!(order.project(&mut undo));
        assert_eq!(
            undo,
            before
                .iter()
                .map(|item| item.as_ref().clone())
                .collect::<Vec<_>>()
        );
        Ok(())
    }

    #[test]
    fn inverse_restores_native_text_connectors_without_ephemeral_metrics() -> anyhow::Result<()> {
        let mut scene = Scene::default();
        apply(
            &mut scene,
            json!([
                {"op":"create","element":{"kind":"text","x":100.,"y":100.,"text":"Wide WWW","size":18.}},
                shape(400.)
            ]),
        )?;
        if let ElementKind::Text(text) = &mut scene.elements[0].kind {
            text.measured_w = 144.;
            text.measured_h = 26.;
        }
        apply(
            &mut scene,
            json!([{"op":"connect","from":{"id":"el_0","side":"right"},"to":{"id":"el_1","side":"left"}}]),
        )?;
        let before = snapshot(&scene);
        let edits = apply(&mut scene, json!([{"op":"delete","id":"el_2"}]))?;
        let recovery = journal_record(&before, &scene, &edits)?;
        let mut persisted: Scene = serde_json::from_str(&serde_json::to_string(&scene)?)?;
        recovery
            .reverse(&mut persisted)
            .map_err(anyhow::Error::msg)?;
        assert_eq!(persisted.elements[2], *before[2]);
        Ok(())
    }
}
