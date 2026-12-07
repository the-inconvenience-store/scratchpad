use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use gpui_whiteboard::Element;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::{
    collaboration::Region,
    collaboration::assignments::{AssignmentNotice, AssignmentRoute},
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult, format_revision, parse_id},
};

pub(crate) mod journal;

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS whiteboard_change_log (
        sequence INTEGER PRIMARY KEY AUTOINCREMENT,
        board INTEGER NOT NULL,
        document INTEGER NOT NULL,
        revision INTEGER NOT NULL,
        origin TEXT NOT NULL,
        affected_json TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS whiteboard_changes_by_board ON whiteboard_change_log(board, sequence);
    CREATE TABLE IF NOT EXISTS whiteboard_change_inverse (
        sequence INTEGER PRIMARY KEY REFERENCES whiteboard_change_log(sequence) ON DELETE CASCADE,
        recovery_json TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS whiteboard_revert_receipts (
        request_key TEXT PRIMARY KEY NOT NULL,
        original_change INTEGER NOT NULL,
        response_json TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS whiteboard_change_floor (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        discarded_through INTEGER NOT NULL DEFAULT 0
    );
    INSERT OR IGNORE INTO whiteboard_change_floor (singleton) VALUES (1);
    CREATE TRIGGER IF NOT EXISTS purge_whiteboard_change_log AFTER DELETE ON block_identities BEGIN
        DELETE FROM whiteboard_change_log WHERE board = OLD.public_id;
    END;
    CREATE TABLE IF NOT EXISTS workspace_journal_purge_floor (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        discarded_through INTEGER NOT NULL DEFAULT 0
    );
    INSERT OR IGNORE INTO workspace_journal_purge_floor (singleton) VALUES (1);
    CREATE TRIGGER IF NOT EXISTS advance_workspace_purge_floor BEFORE DELETE ON block_identities BEGIN
        UPDATE workspace_journal_purge_floor
        SET discarded_through = max(discarded_through, coalesce(
            (SELECT max(sequence) FROM whiteboard_change_log WHERE board = OLD.public_id), 0
        )) WHERE singleton = 1;
    END;
";

const RETAINED_CHANGES: usize = 2048;
const PAGE: usize = 32;
const AFFECTED_LIMIT: usize = 64;

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct AffectedElement {
    pub(crate) element: String,
    pub(crate) before: Option<[f32; 4]>,
    pub(crate) after: Option<[f32; 4]>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    before_edges: Option<(f32, f32, f32, f32)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    after_edges: Option<(f32, f32, f32, f32)>,
}

#[derive(Default, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct Affected {
    pub(crate) elements: Vec<AffectedElement>,
    pub(crate) truncated: bool,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct BoardChange {
    pub cursor: String,
    change_id: String,
    pub(crate) document: String,
    pub(crate) board: String,
    pub(crate) revision: String,
    pub(crate) origin: String,
    pub(crate) affected: Affected,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) committed_at_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    session: Option<JournalSession>,
    #[serde(skip)]
    route: Option<AssignmentRoute>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) assignment: Option<AssignmentNotice>,
}

#[derive(Clone, Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct JournalSession {
    pub id: String,
    pub author: String,
}

#[derive(Deserialize)]
struct JournalMetadata {
    #[serde(flatten)]
    affected: Affected,
    committed_at_ms: Option<i64>,
    session: Option<JournalSession>,
    assignment: Option<AssignmentRoute>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WatchBatch {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub from_cursor: Option<String>,
    pub cursor: String,
    pub revision: String,
    pub changes: Vec<BoardChange>,
    #[serde(default)]
    pub defer_digest: bool,
    #[serde(default)]
    pub has_more: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_epoch: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) assignment_through: Option<i64>,
    #[serde(skip)]
    pub board_row: i64,
}

pub(crate) enum WatchError {
    NotFound,
    Expired,
    Future,
    NeedsUpgrade,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum WatchRequest {
    WhiteboardWatchPoll {
        document: String,
        board: String,
        since: Option<String>,
        #[serde(default)]
        resume_assignments: bool,
        #[serde(default)]
        assignment_after: Option<i64>,
    },
}

impl WatchRequest {
    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse, StoreError> {
        self.execute_scoped(store, None)
    }

    pub(crate) fn execute_scoped(
        self,
        store: &Store,
        scoped: Option<(Region, &str, &str)>,
    ) -> Result<DocumentResponse, StoreError> {
        let Self::WhiteboardWatchPoll {
            document,
            board,
            since,
            resume_assignments,
            assignment_after,
        } = self;
        let (Some(document), Some(board)) = (parse_id(&document, "doc_"), parse_id(&board, "blk_"))
        else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a document ID and Whiteboard Block ID",
            ));
        };
        let sequence = if let Some(since) = since {
            let Some(sequence) = parse_cursor(&since, board) else {
                return Ok(DocumentResponse::error(
                    "invalid_input",
                    "use a cursor from a watch on this Whiteboard",
                ));
            };
            Some(sequence)
        } else {
            None
        };
        let human_floor = if let Some((_, baseline, _)) = scoped {
            let Some(floor) = parse_cursor(baseline, board) else {
                return Ok(DocumentResponse::error(
                    "session_invalid",
                    "the session has no usable watch baseline",
                ));
            };
            if !resume_assignments && sequence.is_some_and(|sequence| sequence < floor) {
                return Ok(DocumentResponse::error(
                    "session_reset_required",
                    "restart this session's watch without --since",
                ));
            }
            Some(floor)
        } else {
            None
        };
        let sequence = sequence.or(human_floor);
        Ok(
            match store.read_whiteboard_changes(document, board, sequence)? {
                Ok(mut batch) => {
                    batch.changes.retain_mut(|change| {
                        if let Some(route) = change.route.take() {
                            if resume_assignments {
                                return false;
                            }
                            if scoped.is_some_and(|(region, _, session)| {
                                route.session == session
                                    && region.contains(route.notice.anchor.bounds)
                            }) {
                                change.assignment = Some(route.notice);
                                return true;
                            }
                            return false;
                        }
                        human_floor.is_none_or(|floor| {
                            change.origin == "human"
                                && parse_cursor(&change.cursor, board)
                                    .is_some_and(|sequence| sequence > floor)
                        })
                    });
                    for change in &mut batch.changes {
                        if !change.affected.expose(scoped.map(|(region, _, _)| region)) {
                            return Ok(DocumentResponse::error(
                                "snapshot_required",
                                "a change contains incomplete geometry; inspect the authorized area and resume from its watch_cursor",
                            ));
                        }
                    }
                    if scoped.is_some() {
                        batch.changes.retain(|change| {
                            change.assignment.is_some() || !change.affected.elements.is_empty()
                        });
                    }
                    if resume_assignments
                        && let Some((region, _, session)) = scoped
                        && let Some(through) = parse_cursor(&batch.cursor, board)
                    {
                        let after = assignment_after.unwrap_or(0);
                        if through > after {
                            for (sequence, notice) in store.pending_assignment_notices(
                                batch.board_row,
                                session,
                                after,
                                through,
                            )? {
                                if !region.contains(notice.anchor.bounds) {
                                    continue;
                                }
                                batch.changes.push(BoardChange {
                                    cursor: cursor(board, sequence),
                                    change_id: change_id(sequence),
                                    document: format!("doc_{document}"),
                                    board: format!("blk_{board}"),
                                    revision: batch.revision.clone(),
                                    origin: "assignment".into(),
                                    affected: Affected::default(),
                                    committed_at_ms: None,
                                    session: None,
                                    route: None,
                                    assignment: Some(notice),
                                });
                            }
                            batch
                                .changes
                                .sort_by_key(|change| parse_cursor(&change.cursor, board));
                        }
                        batch.assignment_through = Some(through.max(after));
                    }
                    DocumentResponse::new(DocumentResult::Watch { watch: batch })
                }
                Err(WatchError::NotFound) => {
                    DocumentResponse::error("not_found", "Whiteboard not found in this document")
                }
                Err(WatchError::Expired) => DocumentResponse::error(
                    "cursor_expired",
                    "inspect the Whiteboard again and resume from the result's watch_cursor",
                ),
                Err(WatchError::NeedsUpgrade) => DocumentResponse::error(
                    "workspace_upgrade_required",
                    "open Scratchpad to upgrade the workspace before starting watch",
                ),
                Err(WatchError::Future) => DocumentResponse::error(
                    "invalid_input",
                    "cursor is ahead of the current change log",
                ),
            },
        )
    }
}

fn dimensions((left, top, right, bottom): (f32, f32, f32, f32)) -> Option<[f32; 4]> {
    let dims = [left, top, right - left, bottom - top];
    dims.into_iter().all(f32::is_finite).then_some(dims)
}

impl Affected {
    pub(crate) fn restrict_receipt_to(&mut self, region: Region) {
        self.elements.retain(|element| {
            [element.before_edges, element.after_edges]
                .into_iter()
                .flatten()
                .any(|edges| region.contains_edges(edges))
        });
    }

    fn expose(&mut self, scope: Option<Region>) -> bool {
        if scope.is_some() && self.truncated {
            return false;
        }
        let mut complete = true;
        self.elements.retain_mut(|element| {
            let before_edges = element.before_edges.take();
            let after_edges = element.after_edges.take();
            if let Some(scope) = scope {
                complete &= element.before.is_none() || before_edges.is_some();
                complete &= element.after.is_none() || after_edges.is_some();
                element.before = element
                    .before
                    .filter(|_| before_edges.is_some_and(|edges| scope.contains_edges(edges)));
                element.after = element
                    .after
                    .filter(|_| after_edges.is_some_and(|edges| scope.contains_edges(edges)));
                element.before.is_some() || element.after.is_some()
            } else {
                true
            }
        });
        complete
    }

    pub(crate) fn between(before: &[Arc<Element>], after: &[Arc<Element>]) -> Option<Self> {
        if before.len() == after.len() && before.iter().zip(after).all(|(a, b)| Arc::ptr_eq(a, b)) {
            return None;
        }
        let mut affected = Self {
            elements: Vec::new(),
            truncated: false,
        };
        let remaining = after.iter().map(|item| item.id).collect::<HashSet<_>>();
        let old_positions = before
            .iter()
            .filter(|item| remaining.contains(&item.id))
            .enumerate()
            .map(|(position, item)| (item.id, position))
            .collect::<HashMap<_, _>>();
        let mut old = before
            .iter()
            .map(|item| (item.id, item))
            .collect::<HashMap<_, _>>();
        let mut position = 0;
        for item in after {
            let prior = old.remove(&item.id);
            let same_position = prior.is_some() && old_positions.get(&item.id) == Some(&position);
            position += usize::from(prior.is_some());
            if let Some(prev) = prior
                && same_position
                && (Arc::ptr_eq(prev, item) || prev == item)
            {
                continue;
            }
            affected.push(item.id, prior.map(Arc::as_ref), Some(item));
            if affected.elements.len() == AFFECTED_LIMIT && affected.truncated {
                return Some(affected);
            }
        }
        for item in before.iter().filter(|item| old.contains_key(&item.id)) {
            affected.push(item.id, Some(item), None);
            if affected.elements.len() == AFFECTED_LIMIT && affected.truncated {
                break;
            }
        }
        (!affected.elements.is_empty()).then_some(affected)
    }

    fn push(&mut self, id: u64, before: Option<&Element>, after: Option<&Element>) {
        if self.elements.len() == AFFECTED_LIMIT {
            self.truncated = true;
            return;
        }
        let before_edges = before.map(Element::world_bounds);
        let after_edges = after.map(Element::world_bounds);
        let old = before_edges.and_then(dimensions);
        let new = after_edges.and_then(dimensions);
        if old.is_none() && before.is_some() || new.is_none() && after.is_some() {
            self.truncated = true;
        }
        self.elements.push(AffectedElement {
            element: format!("el_{id}"),
            before: old,
            after: new,
            before_edges: before_edges.filter(|_| old.is_some()),
            after_edges: after_edges.filter(|_| new.is_some()),
        });
    }
}

pub(crate) struct JournalChange {
    pub row: i64,
    pub affected: Affected,
    pub recovery: Option<String>,
}

pub(crate) fn record_changes(
    transaction: &Transaction<'_>,
    changes: &[JournalChange],
    origin: &'static str,
    session: Option<&JournalSession>,
) -> Result<Option<i64>, StoreError> {
    if changes.is_empty() {
        return Ok(None);
    }
    let mut append = transaction.prepare(
        "INSERT INTO whiteboard_change_log (board, document, revision, origin, affected_json)
         SELECT bi.public_id, di.id, v.revision, ?4,
                json_set(?2, '$.committed_at_ms', ?3, '$.session', json(?5))
         FROM blocks b JOIN block_identities bi ON bi.block_id = b.id
         JOIN document_identities di ON di.document_id = b.document_id
         JOIN document_content_versions v ON v.document_id = b.document_id
         WHERE b.id = ?1 AND b.kind = 'whiteboard'",
    )?;
    let committed_at_ms = chrono::Utc::now().timestamp_millis();
    let session = session.map(serde_json::to_string).transpose()?;
    let mut last = None;
    for change in changes {
        if append.execute(params![
            change.row,
            serde_json::to_string(&change.affected)?,
            committed_at_ms,
            origin,
            session,
        ])? != 0
        {
            last = Some(transaction.last_insert_rowid());
            if let Some(recovery) = &change.recovery {
                transaction.execute(
                    "INSERT INTO whiteboard_change_inverse (sequence, recovery_json) VALUES (?1, ?2)",
                    params![last, recovery],
                )?;
            }
        }
    }
    prune_changes(transaction)?;
    Ok(last)
}

pub(crate) fn record_assignment(
    transaction: &Transaction<'_>,
    board: i64,
    route: AssignmentRoute,
) -> Result<i64, StoreError> {
    let data = serde_json::json!({"elements":[],"truncated":false,"assignment":route});
    transaction.execute(
        "INSERT INTO whiteboard_change_log(board,document,revision,origin,affected_json)
         SELECT bi.public_id,di.id,v.revision,'assignment',?2
         FROM blocks b JOIN block_identities bi ON bi.block_id=b.id
         JOIN document_identities di ON di.document_id=b.document_id
         JOIN document_content_versions v ON v.document_id=b.document_id WHERE b.id=?1",
        params![board, serde_json::to_string(&data)?],
    )?;
    let sequence = transaction.last_insert_rowid();
    prune_changes(transaction)?;
    Ok(sequence)
}

fn prune_changes(transaction: &Transaction<'_>) -> Result<(), StoreError> {
    let cutoff: Option<i64> = transaction
        .query_row(
            "SELECT sequence FROM whiteboard_change_log ORDER BY sequence DESC LIMIT 1 OFFSET ?1",
            [RETAINED_CHANGES],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(cutoff) = cutoff {
        transaction.execute(
            "DELETE FROM whiteboard_change_log WHERE sequence <= ?1",
            [cutoff],
        )?;
        transaction.execute(
            "UPDATE whiteboard_change_floor SET discarded_through = ?1 WHERE singleton = 1",
            [cutoff],
        )?;
    }
    Ok(())
}

fn parse_cursor(value: &str, board: i64) -> Option<i64> {
    let (scope, sequence) = value.strip_prefix("watch_")?.split_once('_')?;
    let sequence: i64 = sequence.parse().ok()?;
    (scope.parse::<i64>().ok()? == board && sequence >= 0).then_some(sequence)
}

pub(crate) fn cursor(board: i64, sequence: i64) -> String {
    format!("watch_{board}_{sequence}")
}

pub(crate) fn change_id(sequence: i64) -> String {
    format!("chg_{sequence}")
}

pub(crate) fn latest_sequence(connection: &Connection) -> Result<i64, StoreError> {
    Ok(connection.query_row(
        "SELECT coalesce((SELECT seq FROM sqlite_sequence WHERE name = 'whiteboard_change_log'), 0)",
        [], |row| row.get(0),
    )?)
}

pub(crate) fn read(
    connection: &mut Connection,
    document: i64,
    board: i64,
    after: Option<i64>,
) -> Result<Result<WatchBatch, WatchError>, StoreError> {
    let snapshot = connection.transaction()?;
    if !change_log_ready(&snapshot)? {
        return Ok(Err(WatchError::NeedsUpgrade));
    }
    let target = snapshot
        .query_row(
            "SELECT v.revision, b.id FROM blocks b
         JOIN block_identities bi ON bi.block_id = b.id
         JOIN document_identities di ON di.document_id = b.document_id
         JOIN document_content_versions v ON v.document_id = b.document_id
         WHERE bi.public_id = ?1 AND di.id = ?2 AND b.kind = 'whiteboard'",
            params![board, document],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((revision, board_row)) = target else {
        return Ok(Err(WatchError::NotFound));
    };
    let floor = retained_floor(&snapshot)?;
    let latest = latest_sequence(&snapshot)?;
    let mut changes = Vec::new();
    if let Some(after) = after {
        if after < floor {
            return Ok(Err(WatchError::Expired));
        }
        if after > latest {
            return Ok(Err(WatchError::Future));
        }
        let mut statement = snapshot.prepare(
            "SELECT sequence, document, board, revision, origin, affected_json FROM whiteboard_change_log
             WHERE board = ?1 AND document = ?2 AND sequence > ?3 ORDER BY sequence LIMIT ?4",
        )?;
        let mut rows = statement.query(params![board, document, after, PAGE])?;
        while let Some(row) = rows.next()? {
            changes.push(BoardChange::read(row, |sequence| cursor(board, sequence))?);
        }
    }
    // Only jump over unrelated events when no matching event remains in this snapshot.
    let has_more = changes.len() == PAGE;
    let checkpoint = if has_more {
        changes
            .last()
            .map_or_else(|| cursor(board, latest), |change| change.cursor.clone())
    } else {
        cursor(board, latest)
    };
    Ok(Ok(WatchBatch {
        from_cursor: Some(cursor(board, after.unwrap_or(latest))),
        cursor: checkpoint,
        revision: format_revision(document, revision),
        changes,
        defer_digest: false,
        has_more,
        session_epoch: None,
        assignment_through: None,
        board_row,
    }))
}

impl BoardChange {
    fn read(
        row: &rusqlite::Row<'_>,
        cursor: impl FnOnce(i64) -> String,
    ) -> Result<Self, StoreError> {
        let sequence = row.get(0)?;
        let document: i64 = row.get(1)?;
        let board: i64 = row.get(2)?;
        let metadata: JournalMetadata = serde_json::from_str(&row.get::<_, String>(5)?)?;
        Ok(Self {
            cursor: cursor(sequence),
            change_id: change_id(sequence),
            document: format!("doc_{document}"),
            board: format!("blk_{board}"),
            revision: format_revision(document, row.get(3)?),
            origin: row.get(4)?,
            affected: metadata.affected,
            committed_at_ms: metadata.committed_at_ms,
            session: metadata.session,
            route: metadata.assignment,
            assignment: None,
        })
    }
}

fn change_log_ready(connection: &Connection) -> Result<bool, StoreError> {
    Ok(connection.query_row(
        "SELECT count(*) = 2 FROM sqlite_schema WHERE type = 'table'
         AND name IN ('whiteboard_change_log', 'whiteboard_change_floor')",
        [],
        |row| row.get(0),
    )?)
}

fn retained_floor(connection: &Connection) -> Result<i64, StoreError> {
    Ok(connection.query_row(
        "SELECT discarded_through FROM whiteboard_change_floor WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scoped_watch_uses_exact_edges_before_rounding_dimensions() {
        let edges = (-1.0, 0.0, 0.00000001, 1.0);
        let mut changes = Affected {
            elements: vec![AffectedElement {
                element: "el_1".to_owned(),
                before: None,
                after: dimensions(edges),
                before_edges: None,
                after_edges: Some(edges),
            }],
            truncated: false,
        };
        assert_eq!(changes.elements[0].after, Some([-1.0, 0.0, 1.0, 1.0]));
        assert!(changes.expose(Some(Region([-2.0, 0.0, 2.0, 2.0]))));
        assert!(changes.elements.is_empty());
    }

    #[test]
    fn incomplete_scoped_changes_require_a_fresh_snapshot() {
        let mut changes = Affected {
            elements: Vec::new(),
            truncated: true,
        };
        assert!(!changes.expose(Some(Region([0.0, 0.0, 10.0, 10.0]))));
        assert!(changes.expose(None));
    }

    #[test]
    fn resume_replays_only_targeted_assignments_before_the_new_human_baseline() -> anyhow::Result<()>
    {
        use crate::{
            collaboration::assignments::{AssignmentAnchor, AssignmentTarget},
            model::{Block, BlockKind},
        };
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        let mut blocks = store.save(vec![Block {
            kind: BlockKind::Whiteboard,
            body: "{}".to_owned(),
            ..Block::empty_text()
        }])?;
        let document = store.load_documents()?[0].public_id;
        let catalog = store
            .block_catalog(document)?
            .ok_or_else(|| anyhow::anyhow!("missing document"))?;
        let board = parse_id(&catalog.blocks[0].id, "blk_")
            .ok_or_else(|| anyhow::anyhow!("missing board"))?;
        let baseline = || -> anyhow::Result<String> {
            store
                .read_whiteboard_changes(document, board, None)?
                .map(|batch| batch.cursor)
                .map_err(|_| anyhow::anyhow!("cannot read Whiteboard baseline"))
        };
        let checkpoint = baseline()?;
        let bounds = Region([0., 0., 100., 100.]);
        let anchor: AssignmentAnchor =
            serde_json::from_value(serde_json::json!({"bounds":bounds.0}))?;
        let board_row = blocks[0]
            .id
            .ok_or_else(|| anyhow::anyhow!("missing board row"))?;
        store.create_assignment(
            board_row,
            "reviewer".into(),
            "Reviewer",
            anchor,
            "Read explicitly.",
        )?;
        let (denied, _) = store.access_assignment(
            AssignmentTarget {
                board: board_row,
                document: document + 1,
                session: "reviewer",
                id: 1,
                region: bounds,
            },
            None,
        )?;
        assert!(
            matches!(denied.result,DocumentResult::Error(error) if error.error.code=="scope_denied")
        );
        blocks[0].body=r#"{"elements":[{"id":1,"kind":{"rect":{"x":10.0,"y":10.0,"w":10.0,"h":10.0,"width":1.0}}}]}"#.to_owned();
        store.save(blocks)?;
        let resumed = baseline()?;
        let request = |since: &str, assignment_after| WatchRequest::WhiteboardWatchPoll {
            document: format!("doc_{document}"),
            board: format!("blk_{board}"),
            since: Some(since.to_owned()),
            resume_assignments: true,
            assignment_after,
        };
        let DocumentResult::Watch { watch } = request(&checkpoint, None)
            .execute_scoped(&store, Some((bounds, &resumed, "reviewer")))?
            .result
        else {
            anyhow::bail!("expected scoped watch page");
        };
        assert_eq!(watch.changes.len(), 1);
        assert_eq!(
            watch.changes[0]
                .assignment
                .as_ref()
                .map(|notice| notice.id.as_str()),
            Some("assignment_1")
        );
        let encoded = serde_json::to_string(&watch)?;
        assert!(!encoded.contains("Read explicitly."));
        let DocumentResult::Watch { watch } = request(&resumed, None)
            .execute_scoped(&store, Some((bounds, &resumed, "another-session")))?
            .result
        else {
            anyhow::bail!("expected second scoped watch page");
        };
        assert!(watch.changes.is_empty());
        let connection = rusqlite::Connection::open(directory.path().join("blocks.sqlite3"))?;
        let latest = parse_cursor(&resumed, board).ok_or_else(|| anyhow::anyhow!("bad cursor"))?;
        connection.execute("UPDATE whiteboard_change_log SET affected_json=json_set(affected_json,'$.truncated',json('true')) WHERE origin='human' AND sequence=?1",[latest])?;
        let no_geometry = request(&checkpoint, None)
            .execute_scoped(&store, Some((bounds, &checkpoint, "reviewer")))?;
        assert!(
            matches!(no_geometry.result,DocumentResult::Error(error) if error.error.code=="snapshot_required")
        );
        connection.execute(
            "DELETE FROM whiteboard_change_log WHERE origin='assignment'",
            [],
        )?;
        connection.execute(
            "UPDATE whiteboard_change_floor SET discarded_through=?1 WHERE singleton=1",
            [latest],
        )?;
        let old = request(&checkpoint, None)
            .execute_scoped(&store, Some((bounds, &resumed, "reviewer")))?;
        assert!(
            matches!(old.result,DocumentResult::Error(error) if error.error.code=="cursor_expired")
        );
        let DocumentResult::Watch { watch } = request(&resumed, None)
            .execute_scoped(&store, Some((bounds, &resumed, "reviewer")))?
            .result
        else {
            anyhow::bail!("expected recovered private handoffs");
        };
        assert_eq!(
            watch.changes[0]
                .assignment
                .as_ref()
                .map(|notice| notice.id.as_str()),
            Some("assignment_1")
        );
        let DocumentResult::Watch { watch } = request(&resumed, watch.assignment_through)
            .execute_scoped(&store, Some((bounds, &resumed, "reviewer")))?
            .result
        else {
            anyhow::bail!("expected ongoing Monitor watch page");
        };
        assert!(watch.changes.is_empty());
        Ok(())
    }
}
