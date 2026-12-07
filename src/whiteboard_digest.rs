use std::{
    collections::BTreeMap,
    time::{Duration, Instant},
};

use serde::Serialize;

use crate::{whiteboard_watch::BoardChange, workspace::VERSION};

const QUIET: Duration = Duration::from_millis(1500);
const MAX_WAIT: Duration = Duration::from_secs(8);
const MAX_ELEMENTS: usize = 64;

#[derive(Serialize)]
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

#[derive(Serialize)]
struct DigestEffects {
    elements: Vec<DigestElement>,
    truncated: bool,
}

#[derive(Serialize)]
struct DigestElement {
    element: String,
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
}

struct GeometryDelta {
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
}

struct Pending {
    first: Instant,
    last: Instant,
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
    pub(crate) fn observe(&mut self, now: Instant, prior: &str, change: BoardChange) {
        if change.origin != "human" {
            return;
        }
        let pending = match &mut self.0 {
            Some(pending) => {
                pending.last = now;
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
            } else if pending.elements.len() < MAX_ELEMENTS {
                pending.elements.insert(
                    element.element,
                    GeometryDelta {
                        before: element.before,
                        after: element.after,
                    },
                );
            } else {
                pending.truncated = true;
            }
        }
    }

    pub(crate) fn take_due(&mut self, now: Instant, defer: bool) -> Option<WhiteboardDigest> {
        let pending = self.0.as_ref()?;
        if defer
            || (now.duration_since(pending.last) < QUIET
                && now.duration_since(pending.first) < MAX_WAIT)
        {
            return None;
        }
        let pending = self.0.take()?;
        let elements = pending
            .elements
            .into_iter()
            .map(|(element, delta)| DigestElement {
                element,
                before: delta.before,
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
        let start = Instant::now();
        let mut buffer = DigestBuffer::default();
        buffer.observe(start, "watch_1_0", event(1, "human", 0., 1.)?);
        buffer.observe(
            start + Duration::from_millis(500),
            "watch_1_1",
            event(2, "human", 1., 3.)?,
        );
        buffer.observe(
            start + Duration::from_millis(1750),
            "watch_1_2",
            event(3, "agent", 3., 45.)?,
        );
        assert!(
            buffer
                .take_due(start + Duration::from_millis(1999), false)
                .is_none()
        );
        let at_quiet = start + Duration::from_secs(2);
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
        let start = Instant::now();
        let fill = || -> anyhow::Result<DigestBuffer> {
            let mut buffer = DigestBuffer::default();
            for index in 0..8 {
                let now = start + Duration::from_secs(index);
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
        assert!(
            continuous
                .take_due(deadline - Duration::from_millis(1), false)
                .is_none()
        );
        assert!(continuous.take_due(deadline, false).is_some());
        let mut dragging = fill()?;
        assert!(dragging.take_due(deadline, true).is_none());
        let released = deadline + Duration::from_secs(3);
        assert!(dragging.take_due(released, true).is_none());
        assert!(dragging.take_due(released, false).is_some());
        assert!(dragging.take_due(released, false).is_none());
        Ok(())
    }
}
