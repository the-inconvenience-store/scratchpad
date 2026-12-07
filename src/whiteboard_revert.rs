use std::{
    collections::{HashMap, HashSet},
    ffi::OsString,
};

use gpui_whiteboard::{Element, ElementKind, RelativePlacement, Scene};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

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

/// Only exact changed records and relative positions are retained, not a
/// former camera, a full-board past scene, or absolute z-indices.
#[derive(Deserialize, Serialize)]
pub(crate) struct Recovery<T = Element> {
    records: Vec<Record<T>>,
    before_order: Vec<Slot>,
    after_order: Vec<Slot>,
}

#[derive(Deserialize, Serialize)]
struct Record<T> {
    id: u64,
    before: Option<T>,
    after: Option<T>,
}

#[derive(Deserialize, Serialize)]
struct Slot {
    id: u64,
    left: Option<u64>,
    right: Option<u64>,
}

impl Recovery<Element> {
    pub(crate) fn encode(
        before: &[std::sync::Arc<Element>],
        after: &[std::sync::Arc<Element>],
        placements: Option<&[RelativePlacement]>,
    ) -> Result<Option<String>, serde_json::Error> {
        let old: HashMap<_, _> = before.iter().map(|item| (item.id, item.as_ref())).collect();
        let new: HashMap<_, _> = after.iter().map(|item| (item.id, item.as_ref())).collect();
        let mut positioned: HashSet<_> = old
            .keys()
            .filter(|id| !new.contains_key(id))
            .chain(new.keys().filter(|id| !old.contains_key(id)))
            .copied()
            .collect();
        if let Some(placements) = placements {
            positioned.extend(
                placements
                    .iter()
                    .map(|placement| placement.element)
                    .filter(|id| old.contains_key(id) && new.contains_key(id)),
            );
        } else {
            // Native saves carry settled snapshots rather than tool operations.
            // Rank only surviving elements so a deletion doesn't claim every
            // later element moved.
            let ranks: HashMap<_, _> = before
                .iter()
                .filter(|item| new.contains_key(&item.id))
                .enumerate()
                .map(|(rank, item)| (item.id, rank))
                .collect();
            positioned.extend(
                after
                    .iter()
                    .filter(|item| old.contains_key(&item.id))
                    .enumerate()
                    .filter_map(|(rank, item)| (ranks[&item.id] != rank).then_some(item.id)),
            );
        }
        let mut records = Vec::new();
        for item in after {
            let before = old.get(&item.id).copied();
            if before != Some(item.as_ref()) || positioned.contains(&item.id) {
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
        let recovery = Recovery {
            records,
            before_order: slots(before, &positioned),
            after_order: slots(after, &positioned),
        };
        let encoded = serde_json::to_string(&recovery)?;
        Ok((encoded.len() <= MAX_RECOVERY_BYTES).then_some(encoded))
    }

    pub(crate) fn reverse(self, scene: &mut Scene) -> Result<Vec<RelativePlacement>, String> {
        let current: HashMap<_, _> = scene
            .elements
            .iter()
            .enumerate()
            .map(|(index, item)| (item.id, (index, item)))
            .collect();
        for item in &self.records {
            if current.get(&item.id).map(|(_, element)| *element) != item.after.as_ref() {
                return Err(format!(
                    "element el_{} changed after the named change",
                    item.id
                ));
            }
        }
        let mut previous = None;
        for slot in &self.after_order {
            let position = current[&slot.id].0;
            if previous.is_some_and(|p| p >= position)
                || slot
                    .left
                    .and_then(|id| current.get(&id))
                    .is_some_and(|(p, _)| *p >= position)
                || slot
                    .right
                    .and_then(|id| current.get(&id))
                    .is_some_and(|(p, _)| *p <= position)
            {
                return Err(format!(
                    "element el_{} was reordered after the named change",
                    slot.id
                ));
            }
            previous = Some(position);
        }
        let touched: HashSet<_> = self.records.iter().map(|item| item.id).collect();
        let moved: HashSet<_> = self.before_order.iter().map(|slot| slot.id).collect();
        let mut prior: HashMap<_, _> = self
            .records
            .into_iter()
            .map(|item| (item.id, item.before))
            .collect();
        scene.elements.retain_mut(|element| {
            if moved.contains(&element.id) {
                return false;
            }
            if let Some(before) = prior.remove(&element.id) {
                let Some(before) = before else {
                    return false;
                };
                *element = before;
            }
            true
        });
        let mut placements = Vec::new();
        let mut last_slot = None;
        for Slot { id, left, right } in self.before_order {
            let Some(Some(element)) = prior.remove(&id) else {
                return Err("stored inverse is incomplete".into());
            };
            let position = |neighbor| scene.elements.iter().position(|item| item.id == neighbor);
            let at_left = left.and_then(position);
            let at_right = right.and_then(position);
            if at_left
                .zip(at_right)
                .is_some_and(|(left, right)| left >= right)
            {
                return Err(format!(
                    "neighbors of el_{id} were reordered after the named change"
                ));
            }
            let insert = if let Some(right) = at_right {
                right
            } else if let Some((group_left, previous_id)) = last_slot
                && group_left == left
                && let Some(previous) = position(previous_id)
            {
                previous + 1
            } else {
                at_left.map_or_else(
                    || {
                        if left.is_none() {
                            0
                        } else {
                            scene.elements.len()
                        }
                    },
                    |at| at + 1,
                )
            };
            // Reuse the native external-publication placement seam for the
            // active view's independent Undo history.
            if let Some(neighbor) = scene.elements.get(insert) {
                placements.push(RelativePlacement {
                    element: id,
                    neighbor: neighbor.id,
                    before: true,
                });
            } else if let Some(neighbor) = scene.elements.last() {
                placements.push(RelativePlacement {
                    element: id,
                    neighbor: neighbor.id,
                    before: false,
                });
            }
            scene.elements.insert(insert, element);
            last_slot = Some((left, id));
        }
        validate_connectors(&scene.elements, &touched)?;
        Ok(placements)
    }
}

fn slots(elements: &[std::sync::Arc<Element>], positioned: &HashSet<u64>) -> Vec<Slot> {
    let mut slots = Vec::new();
    let mut left = None;
    let mut last_group = 0;
    for element in elements {
        if positioned.contains(&element.id) {
            slots.push(Slot {
                id: element.id,
                left,
                right: None,
            });
        } else {
            for slot in &mut slots[last_group..] {
                slot.right = Some(element.id);
            }
            last_group = slots.len();
            left = Some(element.id);
        }
    }
    slots
}

fn validate_connectors(elements: &[Element], touched: &HashSet<u64>) -> Result<(), String> {
    let lookup: HashMap<_, _> = elements
        .iter()
        .map(|element| (element.id, element))
        .collect();
    for element in elements {
        let segment = match &element.kind {
            ElementKind::Line(segment) | ElementKind::Arrow(segment) => segment,
            _ => continue,
        };
        for (anchor, point) in [
            (segment.start_anchor, [segment.x1, segment.y1]),
            (segment.end_anchor, [segment.x2, segment.y2]),
        ] {
            let Some(anchor) = anchor else {
                continue;
            };
            if (touched.contains(&anchor.element_id) || touched.contains(&element.id))
                && lookup
                    .get(&anchor.element_id)
                    .and_then(|target| target.connector_position(anchor.connector))
                    != Some(point)
            {
                return Err(format!(
                    "connector el_{} depends on an element that changed",
                    element.id
                ));
            }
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
        let recovery = Recovery::encode(before, &snapshot(after), Some(&changes.placements))?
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
}
