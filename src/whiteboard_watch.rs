use std::{collections::HashMap, sync::Arc};

use gpui_whiteboard::Element;
use rusqlite::{Connection, OptionalExtension as _, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::{
    collaboration::Region,
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult, format_revision, parse_id},
};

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
    CREATE TABLE IF NOT EXISTS whiteboard_change_floor (
        singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
        discarded_through INTEGER NOT NULL DEFAULT 0
    );
    INSERT OR IGNORE INTO whiteboard_change_floor (singleton) VALUES (1);
    CREATE TRIGGER IF NOT EXISTS purge_whiteboard_change_log AFTER DELETE ON block_identities BEGIN
        DELETE FROM whiteboard_change_log WHERE board = OLD.public_id;
    END;
";

const RETAINED_CHANGES: usize = 2048;
const PAGE: usize = 32;
const AFFECTED_LIMIT: usize = 64;

#[derive(Serialize, Deserialize)]
struct AffectedElement {
    element: String,
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Affected {
    elements: Vec<AffectedElement>,
    truncated: bool,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct BoardChange {
    pub cursor: String,
    change_id: String,
    document: String,
    board: String,
    revision: String,
    origin: String,
    affected: Affected,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WatchBatch {
    pub from_cursor: String,
    pub cursor: String,
    pub revision: String,
    pub changes: Vec<BoardChange>,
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
    },
}

impl WatchRequest {
    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse, StoreError> {
        self.execute_scoped(store, None)
    }

    pub(crate) fn execute_scoped(
        self,
        store: &Store,
        scoped: Option<(Region, &str)>,
    ) -> Result<DocumentResponse, StoreError> {
        let Self::WhiteboardWatchPoll {
            document,
            board,
            since,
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
        let sequence = if let Some((_, baseline)) = scoped {
            let Some(floor) = parse_cursor(baseline, board) else {
                return Ok(DocumentResponse::error(
                    "session_invalid",
                    "the session has no usable watch baseline",
                ));
            };
            if sequence.is_some_and(|sequence| sequence < floor) {
                return Ok(DocumentResponse::error(
                    "session_reset_required",
                    "restart this session's watch without --since",
                ));
            }
            Some(sequence.unwrap_or(floor))
        } else {
            sequence
        };
        Ok(
            match store.read_whiteboard_changes(document, board, sequence)? {
                Ok(mut batch) => {
                    if let Some((region, _)) = scoped {
                        batch.changes.retain_mut(|change| {
                            change.affected.elements.retain_mut(|delta| {
                                delta.before =
                                    delta.before.filter(|bounds| region.contains(*bounds));
                                delta.after = delta.after.filter(|bounds| region.contains(*bounds));
                                delta.before.is_some() || delta.after.is_some()
                            });
                            !change.affected.elements.is_empty()
                        });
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

fn bounds(element: &Element) -> Option<[f32; 4]> {
    let (left, top, right, bottom) = element.world_bounds();
    let values = [left, top, right - left, bottom - top];
    values.into_iter().all(f32::is_finite).then_some(values)
}

impl Affected {
    pub(crate) fn between(before: &[Arc<Element>], after: &[Arc<Element>]) -> Option<Self> {
        if before.len() == after.len() && before.iter().zip(after).all(|(a, b)| Arc::ptr_eq(a, b)) {
            return None;
        }
        let mut affected = Self {
            elements: Vec::new(),
            truncated: false,
        };
        let mut old = before
            .iter()
            .enumerate()
            .map(|(i, item)| (item.id, (i, item)))
            .collect::<HashMap<_, _>>();
        for (position, item) in after.iter().enumerate() {
            let prior = old.remove(&item.id);
            if let Some((prev_position, prev)) = prior
                && prev_position == position
                && (Arc::ptr_eq(prev, item) || prev == item)
            {
                continue;
            }
            affected.push(item.id, prior.map(|(_, item)| item.as_ref()), Some(item));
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
        let old = before.and_then(bounds);
        let new = after.and_then(bounds);
        if old.is_none() && before.is_some() || new.is_none() && after.is_some() {
            self.truncated = true;
        }
        self.elements.push(AffectedElement {
            element: format!("el_{id}"),
            before: old,
            after: new,
        });
    }
}

pub(crate) fn record_human_changes(
    transaction: &Transaction<'_>,
    changes: Vec<(i64, Affected)>,
) -> Result<(), StoreError> {
    if changes.is_empty() {
        return Ok(());
    }
    let mut append = transaction.prepare(
        "INSERT INTO whiteboard_change_log (board, document, revision, origin, affected_json)
         SELECT bi.public_id, di.id, v.revision, 'human', ?2
         FROM blocks b JOIN block_identities bi ON bi.block_id = b.id
         JOIN document_identities di ON di.document_id = b.document_id
         JOIN document_content_versions v ON v.document_id = b.document_id
         WHERE b.id = ?1 AND b.kind = 'whiteboard'",
    )?;
    for (block_row, affected) in changes {
        append.execute(params![block_row, serde_json::to_string(&affected)?])?;
    }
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
    let ready: bool = snapshot.query_row(
        "SELECT count(*) = 2 FROM sqlite_schema WHERE type = 'table'
         AND name IN ('whiteboard_change_log', 'whiteboard_change_floor')",
        [],
        |row| row.get(0),
    )?;
    if !ready {
        return Ok(Err(WatchError::NeedsUpgrade));
    }
    let revision = snapshot
        .query_row(
            "SELECT v.revision FROM blocks b
         JOIN block_identities bi ON bi.block_id = b.id
         JOIN document_identities di ON di.document_id = b.document_id
         JOIN document_content_versions v ON v.document_id = b.document_id
         WHERE bi.public_id = ?1 AND di.id = ?2 AND b.kind = 'whiteboard'",
            params![board, document],
            |row| row.get(0),
        )
        .optional()?;
    let Some(revision) = revision else {
        return Ok(Err(WatchError::NotFound));
    };
    let floor: i64 = snapshot.query_row(
        "SELECT discarded_through FROM whiteboard_change_floor WHERE singleton = 1",
        [],
        |row| row.get(0),
    )?;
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
            "SELECT sequence, revision, origin, affected_json FROM whiteboard_change_log
             WHERE board = ?1 AND sequence > ?2 ORDER BY sequence LIMIT ?3",
        )?;
        let mut rows = statement.query(params![board, after, PAGE])?;
        while let Some(row) = rows.next()? {
            let sequence: i64 = row.get(0)?;
            changes.push(BoardChange {
                cursor: cursor(board, sequence),
                change_id: format!("chg_{sequence}"),
                document: format!("doc_{document}"),
                board: format!("blk_{board}"),
                revision: format_revision(document, row.get(1)?),
                origin: row.get(2)?,
                affected: serde_json::from_str(&row.get::<_, String>(3)?)?,
            });
        }
    }
    // Only jump over unrelated events when no matching event remains in this snapshot.
    let checkpoint = if changes.len() == PAGE {
        changes
            .last()
            .map_or_else(|| cursor(board, latest), |change| change.cursor.clone())
    } else {
        cursor(board, latest)
    };
    Ok(Ok(WatchBatch {
        from_cursor: cursor(board, after.unwrap_or(latest)),
        cursor: checkpoint,
        revision: format_revision(document, revision),
        changes,
    }))
}
