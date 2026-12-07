use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::Serialize;

use crate::{whiteboard_watch::BoardChange, workspace::VERSION};

const QUIET: i64 = 1500;
const MAX_WAIT: i64 = 8000;
const MAX_ELEMENTS: usize = 64;

#[derive(JsonSchema, Serialize)]
pub(crate) struct WhiteboardDigest {
    version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    from_cursor: String,
    cursor: String,
    document: String,
    board: String,
    revision: String,
    origins: [&'static str; 1],
    affected: DigestEffects,
}

#[derive(Clone, Copy, Default)]
pub(crate) enum DigestTrigger {
    #[default]
    Any,
    Added,
    Moved,
    Removed,
}

impl DigestTrigger {
    pub(crate) fn parse(flag: &str) -> Option<Self> {
        Some(match flag {
            "any" => Self::Any,
            "added" => Self::Added,
            "moved" => Self::Moved,
            "removed" => Self::Removed,
            _ => return None,
        })
    }

    pub(crate) fn matches(self, digest: &WhiteboardDigest) -> bool {
        digest.affected.elements.iter().any(|element| match self {
            Self::Any => true,
            Self::Added => element.before.is_none() && element.after.is_some(),
            Self::Moved => matches!((element.before, element.after), (Some(before), Some(after)) if before != after),
            Self::Removed => element.before.is_some() && element.after.is_none(),
        }) || matches!(self, Self::Any)
    }
}

#[derive(JsonSchema, Serialize)]
struct DigestEffects {
    elements: Vec<DigestElement>,
    truncated: bool,
}

#[derive(JsonSchema, Serialize)]
struct DigestElement {
    element: String,
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
}

struct GeometryDelta {
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
    removed_from: Option<[f32; 4]>,
}

struct Pending {
    first: i64,
    last: i64,
    from_cursor: String,
    cursor: String,
    document: String,
    board: String,
    revision: String,
    elements: BTreeMap<String, GeometryDelta>,
    truncated: bool,
}

#[derive(Default)]
pub(crate) struct DigestBuffer(Option<Pending>);

impl DigestBuffer {
    pub(crate) fn observe(&mut self, now: i64, prior: &str, change: BoardChange) {
        if change.origin != "human" {
            return;
        }
        let pending = match &mut self.0 {
            Some(pending) => {
                pending.last = pending.last.max(now);
                pending.cursor = change.cursor;
                pending.revision = change.revision;
                pending
            }
            None => self.0.insert(Pending {
                first: now,
                last: now,
                from_cursor: prior.to_owned(),
                cursor: change.cursor,
                document: change.document,
                board: change.board,
                revision: change.revision,
                elements: BTreeMap::new(),
                truncated: false,
            }),
        };
        pending.truncated |= change.affected.truncated;
        for element in change.affected.elements {
            if let Some(delta) = pending.elements.get_mut(&element.element) {
                delta.after = element.after;
                if element.after.is_none() {
                    delta.removed_from = element.before;
                }
            } else if pending.elements.len() < MAX_ELEMENTS {
                pending.elements.insert(
                    element.element,
                    GeometryDelta {
                        before: element.before,
                        after: element.after,
                        removed_from: None,
                    },
                );
            } else {
                pending.truncated = true;
            }
        }
    }

    pub(crate) fn take_due(&mut self, now: i64, defer: bool) -> Option<WhiteboardDigest> {
        let pending = self.0.as_ref()?;
        if defer
            || (now.saturating_sub(pending.last) < QUIET
                && now.saturating_sub(pending.first) < MAX_WAIT)
        {
            return None;
        }
        self.flush()
    }

    pub(crate) fn flush(&mut self) -> Option<WhiteboardDigest> {
        let pending = self.0.take()?;
        let elements = pending
            .elements
            .into_iter()
            .map(|(element, delta)| DigestElement {
                element,
                before: delta.before.or_else(|| {
                    delta
                        .after
                        .is_none()
                        .then_some(delta.removed_from)
                        .flatten()
                }),
                after: delta.after,
            })
            .collect();
        Some(WhiteboardDigest {
            version: VERSION,
            kind: "digest",
            from_cursor: pending.from_cursor,
            cursor: pending.cursor,
            document: pending.document,
            board: pending.board,
            revision: pending.revision,
            origins: ["human"],
            affected: DigestEffects {
                elements,
                truncated: pending.truncated,
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(
        sequence: usize,
        origin: &str,
        before: f32,
        after: f32,
    ) -> serde_json::Result<BoardChange> {
        serde_json::from_value(serde_json::json!({
            "cursor": format!("watch_1_{sequence}"), "change_id": format!("chg_{sequence}"),
            "document": "doc_1", "board": "blk_1", "revision": format!("rev_1_{sequence}"),
            "origin": origin, "affected": {"truncated": false, "elements": [
                {"element": "el_7", "before": [before, 0.0, 1.0, 1.0], "after": [after, 0.0, 1.0, 1.0]}
            ]},
        }))
    }

    #[test]
    fn a_human_burst_coalesces_without_agent_edits_extending_the_quiet_window() -> anyhow::Result<()>
    {
        let start = 0;
        let mut buffer = DigestBuffer::default();
        buffer.observe(start, "watch_1_0", event(1, "human", 0., 1.)?);
        buffer.observe(start + 500, "watch_1_1", event(2, "human", 1., 3.)?);
        buffer.observe(start + 1750, "watch_1_2", event(3, "agent", 3., 45.)?);
        assert!(buffer.take_due(start + 1999, false).is_none());
        let at_quiet = start + 2000;
        let digest = buffer
            .take_due(at_quiet, false)
            .ok_or_else(|| anyhow::anyhow!("quiet window elapsed"))?;
        assert_eq!(
            (digest.from_cursor.as_str(), digest.cursor.as_str()),
            ("watch_1_0", "watch_1_2")
        );
        assert_eq!(digest.affected.elements.len(), 1);
        assert_eq!(digest.affected.elements[0].before, Some([0., 0., 1., 1.]));
        assert_eq!(digest.affected.elements[0].after, Some([3., 0., 1., 1.]));
        buffer.observe(at_quiet, "watch_1_3", event(4, "agent", 45., 80.)?);
        assert!(buffer.take_due(at_quiet + MAX_WAIT, false).is_none());
        Ok(())
    }

    #[test]
    fn continuous_edits_flush_at_the_deadline_unless_a_gesture_is_unsettled() -> anyhow::Result<()>
    {
        let start = 0;
        let fill = || -> anyhow::Result<DigestBuffer> {
            let mut buffer = DigestBuffer::default();
            for index in 0..8_i64 {
                let now = start + index * 1000;
                buffer.observe(
                    now,
                    "watch_1_0",
                    event(index as usize + 1, "human", 0., 1.)?,
                );
                assert!(buffer.take_due(now, false).is_none());
            }
            Ok(buffer)
        };
        let deadline = start + MAX_WAIT;
        let mut continuous = fill()?;
        assert!(continuous.take_due(deadline - 1, false).is_none());
        assert!(continuous.take_due(deadline, false).is_some());
        let mut dragging = fill()?;
        assert!(dragging.take_due(deadline, true).is_none());
        let released = deadline + 3000;
        assert!(dragging.take_due(released, true).is_none());
        assert!(dragging.take_due(released, false).is_some());
        assert!(dragging.take_due(released, false).is_none());
        Ok(())
    }

    #[test]
    fn a_created_then_deleted_element_retains_its_last_world_bounds() -> anyhow::Result<()> {
        let mut buffer = DigestBuffer::default();
        let mut created = event(1, "human", 0., 1.)?;
        created.affected.elements[0].before = None;
        buffer.observe(0, "watch_1_0", created);
        let mut deleted = event(2, "human", 1., 0.)?;
        deleted.affected.elements[0].after = None;
        buffer.observe(100, "watch_1_1", deleted);
        let digest = buffer
            .take_due(1600, false)
            .ok_or_else(|| anyhow::anyhow!("quiet window elapsed"))?;
        assert_eq!(digest.affected.elements[0].before, Some([1., 0., 1., 1.]));
        assert_eq!(digest.affected.elements[0].after, None);
        Ok(())
    }
}
