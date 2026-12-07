use rusqlite::{Connection, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{BoardChange, PAGE, change_id, change_log_ready, latest_sequence, retained_floor};
use crate::{
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult, parse_id},
};

pub(crate) const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

#[derive(Serialize, JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum WorkspaceEvent<'a> {
    Ready {
        version: u32,
        cursor: &'a str,
    },
    Change {
        version: u32,
        #[serde(flatten)]
        change: &'a BoardChange,
    },
}

const MAX_HISTORY_PAGE: usize = 100;
pub(crate) const DEFAULT_HISTORY_PAGE: usize = 25;

macro_rules! changes {
    ($query:literal) => {
        concat!(
            "SELECT sequence, document, board, revision, origin, affected_json
                  FROM whiteboard_change_log ",
            $query
        )
    };
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum JournalRequest {
    ListWorkspaceHistory {
        before: Option<String>,
        limit: usize,
    },
    ShowWorkspaceChange {
        change: String,
    },
    PollWorkspaceWatch {
        since: Option<String>,
    },
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct HistoryList {
    pub history: HistoryPage,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct HistoryPage {
    pub changes: Vec<BoardChange>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct HistoryDetail {
    pub change: BoardChange,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WorkspaceWatchPage {
    pub from_cursor: String,
    pub cursor: String,
    pub changes: Vec<BoardChange>,
    pub has_more: bool,
}

fn workspace_cursor(sequence: i64) -> String {
    format!("workspace_{sequence}")
}

fn parse_cursor(cursor: &str) -> Option<i64> {
    let value = cursor.strip_prefix("workspace_")?.parse().ok()?;
    (value >= 0).then_some(value)
}

impl JournalRequest {
    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse, StoreError> {
        store.read_workspace_journal(self)
    }

    pub(crate) fn read(self, connection: &mut Connection) -> Result<DocumentResponse, StoreError> {
        let snapshot = connection.transaction()?;
        let ready: bool = snapshot.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_schema
                           WHERE type = 'trigger' AND name = 'advance_workspace_purge_floor')",
            [],
            |row| row.get(0),
        )?;
        if !ready || !change_log_ready(&snapshot)? {
            return Ok(DocumentResponse::error(
                "workspace_upgrade_required",
                "open Scratchpad to upgrade the workspace before reading its history",
            ));
        }
        let result = match self {
            Self::ListWorkspaceHistory { before, limit } => {
                if !(1..=MAX_HISTORY_PAGE).contains(&limit) {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "use a history page size of 1–100",
                    ));
                }
                let before = match before {
                    Some(before) => {
                        let Some(sequence) = parse_id(&before, "chg_") else {
                            return Ok(DocumentResponse::error(
                                "invalid_input",
                                "use the next_before change ID from sp history list",
                            ));
                        };
                        sequence
                    }
                    None => i64::MAX,
                };
                let mut query = snapshot.prepare(changes!(
                    "WHERE sequence < ?1 ORDER BY sequence DESC LIMIT ?2"
                ))?;
                let mut rows = query.query(params![before, limit + 1])?;
                let mut changes = Vec::new();
                let mut last = None;
                let mut next_before = None;
                while let Some(row) = rows.next()? {
                    if changes.len() == limit {
                        next_before = last.map(change_id);
                        break;
                    }
                    last = Some(row.get(0)?);
                    changes.push(public_change(row)?);
                }
                DocumentResult::HistoryList(HistoryList {
                    history: HistoryPage {
                        changes,
                        next_before,
                    },
                })
            }
            Self::ShowWorkspaceChange { change } => {
                let Some(sequence) = parse_id(&change, "chg_") else {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "use a change ID from sp history list or sp watch",
                    ));
                };
                let mut query = snapshot.prepare(changes!("WHERE sequence = ?1"))?;
                let mut rows = query.query([sequence])?;
                let Some(row) = rows.next()? else {
                    return Ok(DocumentResponse::error(
                        "not_found",
                        "change is missing, expired, or its Whiteboard was deleted",
                    ));
                };
                DocumentResult::HistoryDetail(HistoryDetail {
                    change: public_change(row)?,
                })
            }
            Self::PollWorkspaceWatch { since } => {
                let latest = latest_sequence(&snapshot)?;
                let after = match since {
                    Some(since) => {
                        let Some(sequence) = parse_cursor(&since) else {
                            return Ok(DocumentResponse::error(
                                "invalid_input",
                                "use a workspace cursor from sp watch, not a Whiteboard cursor",
                            ));
                        };
                        let purge_floor: i64 = snapshot.query_row(
                            "SELECT discarded_through FROM workspace_journal_purge_floor WHERE singleton = 1",
                            [], |row| row.get(0),
                        )?;
                        if sequence < retained_floor(&snapshot)?.max(purge_floor) {
                            return Ok(DocumentResponse::error(
                                "cursor_expired",
                                "restart sp watch without --since, save its ready cursor, then reconcile with current Whiteboard snapshots",
                            ));
                        }
                        if sequence > latest {
                            return Ok(DocumentResponse::error(
                                "invalid_input",
                                "workspace cursor is ahead of the committed journal",
                            ));
                        }
                        sequence
                    }
                    None => latest,
                };
                let mut changes = Vec::new();
                let mut has_more = false;
                if after < latest {
                    let mut query = snapshot
                        .prepare(changes!("WHERE sequence > ?1 ORDER BY sequence LIMIT ?2"))?;
                    let mut rows = query.query(params![after, PAGE + 1])?;
                    while let Some(row) = rows.next()? {
                        if changes.len() == PAGE {
                            has_more = true;
                            break;
                        }
                        changes.push(public_change(row)?);
                    }
                }
                let cursor = changes
                    .last()
                    .filter(|_| has_more)
                    .map_or_else(|| workspace_cursor(latest), |change| change.cursor.clone());
                DocumentResult::WorkspaceWatch {
                    workspace_watch: WorkspaceWatchPage {
                        from_cursor: workspace_cursor(after),
                        cursor,
                        changes,
                        has_more,
                    },
                }
            }
        };
        Ok(DocumentResponse::new(result))
    }
}

fn public_change(row: &rusqlite::Row<'_>) -> Result<BoardChange, StoreError> {
    let mut change = BoardChange::read(row, workspace_cursor)?;
    change.affected.expose(None);
    Ok(change)
}
