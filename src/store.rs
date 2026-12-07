use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use gpui_whiteboard::{Camera, Element, Scene};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, params,
};
use sha2::{Digest as _, Sha256};
use thiserror::Error;

use crate::{
    block_structure::{
        Arrangement, BlockCatalog, BlockDeletion, BlockSplit, CatalogBlock, PublishedStructure,
        Rearrangement, Transfer, TransferReceipt, missing_block, missing_document,
    },
    documents::Document,
    model::{Block, BlockKind},
    search_cli::{SearchHit, SearchOverlay},
    whiteboard_apply::{ApplyReply, ApplyReport, GuardedApply, PublishedBoard, PublishedOrder},
    whiteboard_layout::LayoutDelta,
    whiteboard_revert::{Recovery, RevertReply, RevertReport, RevertRequest},
    whiteboard_watch::{self, Affected, JournalChange, WatchBatch, WatchError},
    workspace::{
        BlockUpdateReceipt, DocumentResponse, DocumentResult, format_revision, revision_conflict,
    },
};

const DATABASE_FILENAME: &str = "blocks.sqlite3";
const LEGACY_DATABASE_FILENAME: &str = "notes.sqlite3";
const BULK_SAVE_MAX_BYTES: usize = 2 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("could not create the Whiteboard image directory")]
    CreateWhiteboardImageDirectory(#[source] std::io::Error),
    #[error("could not migrate the legacy Scratchpad database")]
    MigrateLegacyDatabase(#[source] std::io::Error),
    #[error("SQLite operation failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Whiteboard scene serialization failed: {0}")]
    WhiteboardScene(#[from] serde_json::Error),
    #[error("the idempotency key was already used with a different document title")]
    IdempotencyMismatch,
    #[error("a newer GUI snapshot superseded this save")]
    SupersededSave,
    #[error("the workspace writer is already in use")]
    WriterBusy,
    #[error("text Block exceeds the read limit")]
    TextBlockTooLarge,
    #[error("could not inspect the Scratchpad database path")]
    InspectDatabase(#[source] std::io::Error),
    #[error("the Scratchpad database needs upgrading")]
    WorkspaceNeedsUpgrade,
    #[error("invalid portable image: {0:#}")]
    InvalidPortableAsset(#[source] anyhow::Error),
}

impl StoreError {
    pub(crate) fn is_writer_busy(&self) -> bool {
        matches!(self, Self::WriterBusy)
            || matches!(self, Self::Sqlite(rusqlite::Error::SqliteFailure(err,_))
                if matches!(err.code,rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked))
    }
}

pub(crate) enum TextBlockError {
    NotFound,
    OpenDocument,
    IdempotencyMismatch,
    Conflict(i64),
}

pub(crate) type TextBlockResult<T> = Result<Result<T, TextBlockError>, StoreError>;

pub(crate) struct TextBlockSnapshot {
    pub body: String,
    pub revision: i64,
    pub manual_syntax: Option<crate::language::SyntaxDefinition>,
}

pub(crate) struct TextBlockUpdate<'a> {
    pub document: i64,
    pub block: i64,
    pub expected_revision: i64,
    pub key: &'a str,
    pub body: &'a str,
}

pub(crate) struct DeletionScope {
    pub revision: i64,
    pub title: String,
    pub blocks: usize,
    pub whiteboards: usize,
}

pub(crate) enum DeletionOutcome {
    Deleted(Option<LiveTabs>),
    Replayed,
    Missing,
    Conflict(i64),
    KeyReused,
}

pub(crate) struct WhiteboardSnapshot {
    pub revision: i64,
    pub scene: Scene,
    pub watch_cursor: String,
}

pub(crate) struct TextBlockCommit {
    pub revision: i64,
    pub changed: Option<(i64, String)>,
}

pub(crate) enum TabTransition {
    Open(i64),
    Close(i64),
}

pub(crate) struct LiveTabs {
    pub documents: Vec<Document>,
    pub open_editor: Option<(i64, Vec<Block>)>,
}

pub(crate) enum DocumentCreation {
    New(Document),
    Replayed { public_id: i64, title: String },
}

pub(crate) enum ClosedBlockInput<'a> {
    Text(&'a str),
    Whiteboard,
}

#[derive(Clone, Debug)]
pub struct Store {
    path: PathBuf,
    whiteboard_elements: Arc<Mutex<WhiteboardElementCache>>,
    save_sequence: Arc<AtomicU64>,
}

#[derive(Debug, Default)]
struct WhiteboardElementCache {
    document_id: Option<i64>,
    blocks: WhiteboardBlockCache,
}

type WhiteboardBlockCache = HashMap<i64, Vec<Arc<Element>>>;
#[derive(Default)]
struct PendingWhiteboards {
    cache: HashMap<i64, Option<Vec<Arc<Element>>>>,
    changed: Vec<JournalChange>,
}

impl PendingWhiteboards {
    fn track(
        &mut self,
        row: i64,
        before: &[Arc<Element>],
        after: Option<Vec<Arc<Element>>>,
    ) -> Result<(), StoreError> {
        if let Some(after) = &after
            && let Some(affected) = Affected::between(before, after)
        {
            self.changed.push(JournalChange {
                row,
                affected,
                recovery: Recovery::encode(before, after, None)?,
            });
        }
        self.cache.insert(row, after);
        Ok(())
    }
}

#[derive(serde::Serialize)]
struct PersistedSceneRef<'a> {
    camera: &'a Camera,
    next_element_id: u64,
    elements: Vec<&'a Element>,
}

impl WhiteboardElementCache {
    fn select_document(&mut self, document_id: i64) {
        if self.document_id != Some(document_id) {
            self.blocks.clear();
            self.document_id = Some(document_id);
        }
    }
}

fn whiteboard_batch_receipt(
    connection: &Connection,
    request: &GuardedApply<'_>,
) -> Result<Option<DocumentResponse>, StoreError> {
    let Some(key) = request.key else {
        return Ok(None);
    };
    let existing = connection.query_row(
        "SELECT document_id = ?2 AND board_id = ?3 AND expected_revision = ?4 AND digest = ?5, response_json
         FROM whiteboard_batch_receipts WHERE request_key = ?1",
        params![key, request.document, request.board, request.revision, &request.digest[..]],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    match existing {
        Some((true, receipt)) => Ok(Some(DocumentResponse::new(
            DocumentResult::AppliedWhiteboard(serde_json::from_str(&receipt)?),
        ))),
        Some((false, _)) => Ok(Some(DocumentResponse::error(
            "idempotency_mismatch",
            "the idempotency key belongs to a different Whiteboard batch",
        ))),
        None => Ok(None),
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct WhiteboardTemplate {
    pub id: i64,
    pub name: String,
    pub elements_json: String,
}

impl Store {
    pub(crate) fn open_workspace(directory: &Path) -> Result<Self, StoreError> {
        let path = migrate_legacy_database_file(directory)?;
        Self::open(path)
    }

    pub(crate) fn open_existing_workspace(directory: &Path) -> Result<Option<Self>, StoreError> {
        let path = directory.join(DATABASE_FILENAME);
        if !path.try_exists().map_err(StoreError::InspectDatabase)? {
            if directory
                .join(LEGACY_DATABASE_FILENAME)
                .try_exists()
                .map_err(StoreError::InspectDatabase)?
            {
                return Err(StoreError::WorkspaceNeedsUpgrade);
            }
            return Ok(None);
        }
        let store = Self::at_path(path);
        let ready: bool = store.connect_read_only()?.query_row(
            "SELECT count(*) = 2 FROM sqlite_schema
             WHERE type = 'table' AND name IN ('document_identities', 'document_content_versions')",
            [],
            |row| row.get(0),
        )?;
        if !ready {
            return Err(StoreError::WorkspaceNeedsUpgrade);
        }
        Ok(Some(store))
    }

    fn at_path(path: PathBuf) -> Self {
        Self {
            path,
            whiteboard_elements: Arc::default(),
            save_sequence: Arc::default(),
        }
    }

    pub fn open(path: impl Into<PathBuf>) -> Result<Self, StoreError> {
        let store = Self::at_path(path.into());
        let connection = store.connect()?;
        migrate_legacy_block_table(&connection)?;
        connection.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS documents (
                id           INTEGER PRIMARY KEY,
                title        TEXT NOT NULL,
                tab_position INTEGER,
                active       INTEGER NOT NULL DEFAULT 0,
                created_at   INTEGER NOT NULL DEFAULT (unixepoch()),
                updated_at   INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS document_identities (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                document_id INTEGER NOT NULL UNIQUE REFERENCES documents(id) ON DELETE CASCADE
            );
            CREATE TRIGGER IF NOT EXISTS assign_document_identity AFTER INSERT ON documents
            BEGIN
                INSERT INTO document_identities (document_id) VALUES (NEW.id);
            END;
            INSERT INTO document_identities (document_id)
                SELECT id FROM documents WHERE id NOT IN (SELECT document_id FROM document_identities)
                ORDER BY id;
            INSERT INTO documents (id, title, tab_position, active)
                SELECT 1, 'Scratchpad', 0, 1
                WHERE NOT EXISTS (SELECT 1 FROM documents);
            CREATE TABLE IF NOT EXISTS document_creation_receipts (
                request_key     TEXT PRIMARY KEY NOT NULL,
                requested_title TEXT,
                public_id       INTEGER NOT NULL,
                created_title   TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS blocks (
                id          INTEGER PRIMARY KEY,
                document_id INTEGER NOT NULL DEFAULT 1,
                position    INTEGER NOT NULL,
                kind        TEXT NOT NULL DEFAULT 'text',
                body        TEXT NOT NULL,
                syntax      TEXT NOT NULL DEFAULT 'text',
                syntax_manually_selected INTEGER NOT NULL DEFAULT 0,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS keybindings (
                action      TEXT PRIMARY KEY,
                keystroke   TEXT NOT NULL,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS preferences (
                key         TEXT PRIMARY KEY,
                value       TEXT NOT NULL,
                updated_at  INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS whiteboard_templates (
                id            INTEGER PRIMARY KEY,
                name          TEXT NOT NULL,
                elements_json TEXT NOT NULL,
                created_at    INTEGER NOT NULL DEFAULT (unixepoch())
            );
            CREATE TABLE IF NOT EXISTS whiteboard_template_identities (
                public_id INTEGER PRIMARY KEY AUTOINCREMENT,
                template_id INTEGER UNIQUE NOT NULL REFERENCES whiteboard_templates(id) ON DELETE CASCADE
            );
            INSERT INTO whiteboard_template_identities(template_id)
                SELECT id FROM whiteboard_templates
                WHERE id NOT IN (SELECT template_id FROM whiteboard_template_identities)
                ORDER BY id;
            CREATE TRIGGER IF NOT EXISTS assign_whiteboard_template_identity
            AFTER INSERT ON whiteboard_templates BEGIN
                INSERT INTO whiteboard_template_identities(template_id) VALUES (NEW.id);
            END;
            CREATE TRIGGER IF NOT EXISTS purge_whiteboard_template_identity
            AFTER DELETE ON whiteboard_templates BEGIN
                DELETE FROM whiteboard_template_identities WHERE template_id = OLD.id;
            END;
            CREATE TABLE IF NOT EXISTS whiteboard_elements (
                block_id     INTEGER NOT NULL,
                element_id   TEXT NOT NULL,
                position     INTEGER NOT NULL,
                element_json TEXT NOT NULL,
                updated_at   INTEGER NOT NULL DEFAULT (unixepoch()),
                PRIMARY KEY (block_id, element_id),
                FOREIGN KEY (block_id) REFERENCES blocks(id) ON DELETE CASCADE
            );
            CREATE INDEX IF NOT EXISTS whiteboard_elements_position
                ON whiteboard_elements(block_id, position);
            ",
        )?;
        migrate_block_language_columns(&connection)?;
        migrate_block_kind_column(&connection)?;
        migrate_block_document_column(&connection)?;
        connection.execute_batch(
            "
            DROP INDEX IF EXISTS blocks_position;
            CREATE UNIQUE INDEX IF NOT EXISTS blocks_document_position
                ON blocks(document_id, position);
            CREATE TABLE IF NOT EXISTS block_identities (
                public_id INTEGER PRIMARY KEY AUTOINCREMENT,
                block_id  INTEGER UNIQUE NOT NULL
            );
            INSERT OR IGNORE INTO block_identities (block_id)
                SELECT id FROM blocks WHERE id NOT IN (SELECT block_id FROM block_identities);
            CREATE TRIGGER IF NOT EXISTS assign_block_identity AFTER INSERT ON blocks
            WHEN NOT EXISTS (SELECT 1 FROM block_identities WHERE block_id = NEW.id)
            BEGIN
                INSERT INTO block_identities (block_id) VALUES (NEW.id);
            END;
            CREATE TABLE IF NOT EXISTS text_block_creation_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                document_id INTEGER NOT NULL,
                public_id INTEGER NOT NULL,
                body_digest BLOB NOT NULL
            );
            CREATE TABLE IF NOT EXISTS document_content_versions (
                document_id INTEGER PRIMARY KEY REFERENCES documents(id) ON DELETE CASCADE,
                revision INTEGER NOT NULL DEFAULT 1
            );
            INSERT OR IGNORE INTO document_content_versions (document_id) SELECT id FROM documents;
            CREATE TRIGGER IF NOT EXISTS start_document_version AFTER INSERT ON documents BEGIN
                INSERT INTO document_content_versions (document_id) VALUES (NEW.id);
            END;
            CREATE TRIGGER IF NOT EXISTS version_block_insert AFTER INSERT ON blocks BEGIN
                UPDATE document_content_versions SET revision = revision + 1 WHERE document_id = NEW.document_id;
            END;
            CREATE TRIGGER IF NOT EXISTS version_block_delete AFTER DELETE ON blocks BEGIN
                UPDATE document_content_versions SET revision = revision + 1 WHERE document_id = OLD.document_id;
            END;
            CREATE TRIGGER IF NOT EXISTS version_legacy_inline_elements AFTER UPDATE OF body ON blocks
            WHEN OLD.kind = 'whiteboard' AND NEW.kind = 'whiteboard'
              AND CASE WHEN json_valid(OLD.body) AND json_valid(NEW.body)
                       THEN COALESCE(json_extract(OLD.body, '$.elements'), '[]')
                         != COALESCE(json_extract(NEW.body, '$.elements'), '[]')
                       ELSE 0 END
            BEGIN
                UPDATE document_content_versions SET revision = revision + 1 WHERE document_id = NEW.document_id;
            END;
            CREATE TRIGGER IF NOT EXISTS version_block_update AFTER UPDATE ON blocks
            WHEN OLD.document_id != NEW.document_id OR OLD.position != NEW.position
              OR OLD.kind != NEW.kind OR OLD.syntax != NEW.syntax
              OR OLD.syntax_manually_selected != NEW.syntax_manually_selected
              OR (NEW.kind = 'text' AND OLD.body != NEW.body)
            BEGIN
                UPDATE document_content_versions SET revision = revision + 1
                  WHERE document_id IN (OLD.document_id, NEW.document_id);
            END;
            CREATE TRIGGER IF NOT EXISTS version_element_insert AFTER INSERT ON whiteboard_elements BEGIN
                UPDATE document_content_versions SET revision = revision + 1
                  WHERE document_id = (SELECT document_id FROM blocks WHERE id = NEW.block_id);
            END;
            CREATE TRIGGER IF NOT EXISTS version_element_delete AFTER DELETE ON whiteboard_elements BEGIN
                UPDATE document_content_versions SET revision = revision + 1
                  WHERE document_id = (SELECT document_id FROM blocks WHERE id = OLD.block_id);
            END;
            CREATE TRIGGER IF NOT EXISTS version_element_update AFTER UPDATE ON whiteboard_elements
            WHEN OLD.position != NEW.position OR OLD.element_json != NEW.element_json
            BEGIN
                UPDATE document_content_versions SET revision = revision + 1
                  WHERE document_id = (SELECT document_id FROM blocks WHERE id = NEW.block_id);
            END;
            CREATE TRIGGER IF NOT EXISTS version_document_title AFTER UPDATE OF title ON documents
            WHEN OLD.title != NEW.title BEGIN
                UPDATE document_content_versions SET revision = revision + 1 WHERE document_id = NEW.id;
            END;
            CREATE TABLE IF NOT EXISTS document_deletion_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                public_id INTEGER NOT NULL,
                expected_revision INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS text_block_update_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                document_id INTEGER NOT NULL,
                block_id INTEGER NOT NULL,
                expected_revision INTEGER NOT NULL,
                body_digest BLOB NOT NULL,
                committed_revision INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS block_structure_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                fingerprint BLOB NOT NULL,
                response_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS whiteboard_batch_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                document_id INTEGER NOT NULL,
                board_id INTEGER NOT NULL,
                expected_revision INTEGER NOT NULL,
                digest BLOB NOT NULL,
                response_json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS portable_import_receipts (
                request_key TEXT PRIMARY KEY NOT NULL,
                digest BLOB NOT NULL,
                public_id INTEGER NOT NULL,
                title TEXT NOT NULL
            );
            ",
        )?;
        connection.execute_batch(whiteboard_watch::SCHEMA)?;
        connection.execute_batch(crate::collaboration::assignments::SCHEMA)?;
        migrate_legacy_keybinding_ids(&connection)?;
        Ok(store)
    }

    pub(crate) fn pending_assignment_notices(
        &self,
        board: i64,
        session: &str,
        after: i64,
        through: i64,
    ) -> Result<Vec<(i64, crate::collaboration::assignments::AssignmentNotice)>, StoreError> {
        crate::collaboration::assignments::pending_notices(
            &self.connect_read_only()?,
            board,
            session,
            after,
            through,
        )
    }

    pub(crate) fn assignment_markers(
        &self,
        board: i64,
    ) -> Result<Vec<gpui_whiteboard::BoardAnnotation>, StoreError> {
        crate::collaboration::assignments::for_board(&self.connect_read_only()?, board)
    }

    pub(crate) fn create_assignment(
        &self,
        board: i64,
        session: String,
        agent: &str,
        anchor: crate::collaboration::assignments::AssignmentAnchor,
        instructions: &str,
    ) -> anyhow::Result<()> {
        crate::collaboration::assignments::create(
            &mut self.connect_with_timeout(Duration::ZERO)?,
            board,
            session,
            agent,
            anchor,
            instructions,
        )
    }

    pub(crate) fn access_assignment(
        &self,
        target: crate::collaboration::assignments::AssignmentTarget<'_>,
        reply: Option<crate::collaboration::assignments::AssignmentReply>,
    ) -> Result<(DocumentResponse, bool), StoreError> {
        let mut connection = if reply.is_some() {
            self.connect_with_timeout(Duration::ZERO)?
        } else {
            self.connect_read_only()?
        };
        crate::collaboration::assignments::access(&mut connection, target, reply)
    }

    pub(crate) fn whiteboard_images_dir(&self) -> Result<PathBuf, StoreError> {
        let path = self.whiteboard_assets_path();
        fs::create_dir_all(&path).map_err(StoreError::CreateWhiteboardImageDirectory)?;
        Ok(path)
    }

    pub(crate) fn whiteboard_assets_path(&self) -> PathBuf {
        self.path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .join("whiteboard-images")
    }

    pub(crate) fn load_whiteboard_templates(&self) -> Result<Vec<WhiteboardTemplate>, StoreError> {
        let connection = self.connect()?;
        let mut statement = connection.prepare(
            "SELECT id, name, elements_json
             FROM whiteboard_templates
             ORDER BY created_at DESC, id DESC",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(WhiteboardTemplate {
                id: row.get(0)?,
                name: row.get(1)?,
                elements_json: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    pub(crate) fn create_whiteboard_template(
        &self,
        name: &str,
        elements_json: &str,
    ) -> Result<i64, StoreError> {
        let connection = self.connect()?;
        connection.execute(
            "INSERT INTO whiteboard_templates (name, elements_json)
             VALUES (?1, ?2)",
            params![name, elements_json],
        )?;
        Ok(connection.last_insert_rowid())
    }

    pub(crate) fn delete_whiteboard_template(&self, id: i64) -> Result<(), StoreError> {
        let connection = self.connect()?;
        connection.execute("DELETE FROM whiteboard_templates WHERE id = ?1", [id])?;
        Ok(())
    }

    #[cfg(test)]
    pub fn load(&self) -> Result<Vec<Block>, StoreError> {
        let document_id = self.active_document_id()?;
        self.load_document(document_id)
    }

    pub(crate) fn transition_live_tab(
        &self,
        change: TabTransition,
    ) -> Result<LiveTabs, StoreError> {
        let mut cache = self
            .whiteboard_elements
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        // Reserve the SQLite writer before loading Blocks. A concurrent closed-tab
        // append must either be in this snapshot or see that the tab is open.
        let next = match change {
            TabTransition::Open(row) => {
                set_active_tab(&transaction, row)?;
                Some(row)
            }
            TabTransition::Close(row) => close_tab(&transaction, row)?,
        };
        let open_editor = next
            .map(|row| Self::read_blocks(&transaction, &mut cache, row).map(|blocks| (row, blocks)))
            .transpose()?;
        let documents = Self::read_documents(&transaction)?;
        transaction.commit()?;
        Ok(LiveTabs {
            documents,
            open_editor,
        })
    }

    pub fn load_document(&self, document_id: i64) -> Result<Vec<Block>, StoreError> {
        let mut whiteboard_elements = self
            .whiteboard_elements
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let connection = self.connect_read_only()?;
        Self::read_blocks(&connection, &mut whiteboard_elements, document_id)
    }

    fn read_blocks(
        connection: &Connection,
        whiteboard_elements: &mut WhiteboardElementCache,
        document_id: i64,
    ) -> Result<Vec<Block>, StoreError> {
        whiteboard_elements.select_document(document_id);
        let mut statement = connection.prepare(
            "SELECT id, kind, body, syntax, syntax_manually_selected
                 FROM blocks
                 WHERE document_id = ?1
                 ORDER BY position ASC",
        )?;
        let rows = statement.query_map([document_id], |row| {
            Ok(Block {
                id: Some(row.get(0)?),
                kind: BlockKind::from_storage_key(&row.get::<_, String>(1)?),
                body: row.get(2)?,
                syntax: row.get(3)?,
                syntax_manually_selected: row.get(4)?,
            })
        })?;
        let mut blocks = rows.collect::<Result<Vec<_>, _>>()?;
        for block in &mut blocks {
            if block.kind == BlockKind::Whiteboard {
                let Some(block_id) = block.id else {
                    continue;
                };
                let (body, elements) = load_whiteboard_scene(
                    connection,
                    block_id,
                    &block.body,
                    whiteboard_elements.blocks.get(&block_id).map(Vec::as_slice),
                )?;
                block.body = body;
                whiteboard_elements.blocks.insert(block_id, elements);
            }
        }

        if blocks.is_empty() {
            Ok(vec![Block {
                id: None,
                kind: BlockKind::Text,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }])
        } else {
            Ok(blocks)
        }
    }

    pub(crate) fn block_catalog(&self, document: i64) -> Result<Option<BlockCatalog>, StoreError> {
        let connection = self.connect_read_only()?;
        let mut query = connection.prepare(
            "SELECT v.revision, bi.public_id, b.kind FROM document_identities di
             JOIN document_content_versions v ON v.document_id = di.document_id
             LEFT JOIN blocks b ON b.document_id = di.document_id
             LEFT JOIN block_identities bi ON bi.block_id = b.id
             WHERE di.id = ?1 ORDER BY b.position",
        )?;
        let mut rows = query.query([document])?;
        let Some(first) = rows.next()? else {
            return Ok(None);
        };
        let mut catalog = BlockCatalog {
            document: format!("doc_{document}"),
            revision: format_revision(document, first.get(0)?),
            blocks: Vec::new(),
        };
        let mut current = Some(first);
        while let Some(row) = current {
            if let Some(id) = row.get::<_, Option<i64>>(1)? {
                catalog.blocks.push(CatalogBlock {
                    id: format!("blk_{id}"),
                    kind: row.get(2)?,
                });
            }
            current = rows.next()?;
        }
        Ok(Some(catalog))
    }

    pub(crate) fn block_deletion_preview(
        &self,
        document: i64,
        block: i64,
    ) -> Result<Option<BlockDeletion>, StoreError> {
        let connection = self.connect_read_only()?;
        Ok(connection
            .query_row(
                "SELECT b.kind, v.revision FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2",
                params![document, block],
                |row| {
                    Ok(BlockDeletion {
                        document: format!("doc_{document}"),
                        block: format!("blk_{block}"),
                        kind: row.get(0)?,
                        revision: format_revision(document, row.get(1)?),
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn block_structure_receipt(
        &self,
        key: &str,
        fingerprint: &[u8; 32],
    ) -> Result<Option<DocumentResponse>, StoreError> {
        lookup_block_structure_receipt(&self.connect_read_only()?, key, fingerprint)
    }

    pub(crate) fn delete_block(
        &self,
        document: i64,
        block: i64,
        expected: i64,
        key: &str,
        fingerprint: &[u8; 32],
    ) -> Result<(DocumentResponse, Option<i64>), StoreError> {
        let mut cache = self
            .whiteboard_elements
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = lookup_block_structure_receipt(&transaction, key, fingerprint)? {
            return Ok((receipt, None));
        }
        let target = transaction
            .query_row(
                "SELECT b.id, di.document_id, v.revision FROM document_identities di
             JOIN document_content_versions v ON v.document_id = di.document_id
             LEFT JOIN blocks b ON b.document_id = di.document_id AND b.id = (
                 SELECT block_id FROM block_identities WHERE public_id = ?2
             )
             WHERE di.id = ?1",
                params![document, block],
                |row| {
                    Ok((
                        row.get::<_, Option<i64>>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((row, document_row, current)) = target else {
            return Ok((missing_block(), None));
        };
        if current != expected {
            return Ok((
                revision_conflict(
                    document,
                    Some(format!("blk_{block}")),
                    current,
                    "preview the deletion again",
                ),
                None,
            ));
        }
        let Some(row) = row else {
            return Ok((missing_block(), None));
        };
        transaction.execute("DELETE FROM block_identities WHERE block_id = ?1", [row])?;
        transaction.execute("DELETE FROM blocks WHERE id = ?1", [row])?;
        transaction.execute(
            "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
            [document_row],
        )?;
        let revision = transaction.query_row(
            "SELECT revision FROM document_content_versions WHERE document_id = ?1",
            [document_row],
            |row| row.get(0),
        )?;
        let response = DocumentResponse::new(DocumentResult::BlockDeleted {
            deleted_block: format!("blk_{block}"),
            revision: format_revision(document, revision),
        });
        transaction.execute(
            "INSERT INTO block_structure_receipts (request_key, fingerprint, response_json) VALUES (?1, ?2, ?3)",
            params![key, &fingerprint[..], serde_json::to_string(&response)?],
        )?;
        transaction.commit()?;
        cache.blocks.remove(&row);
        Ok((response, Some(row)))
    }

    pub(crate) fn rearrange_block(
        &self,
        request: Rearrangement<'_>,
    ) -> Result<(DocumentResponse, Option<PublishedStructure>), StoreError> {
        let fingerprint = request.fingerprint();
        let Rearrangement {
            document,
            block,
            expected,
            key,
            action,
        } = request;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = lookup_block_structure_receipt(&transaction, key, &fingerprint)? {
            return Ok((receipt, None));
        }
        let target = transaction
            .query_row(
                "SELECT di.document_id, v.revision, b.id, b.position
             FROM document_identities di
             JOIN document_content_versions v ON v.document_id = di.document_id
             LEFT JOIN blocks b ON b.document_id = di.document_id AND b.id = (
                SELECT block_id FROM block_identities WHERE public_id = ?2
             ) WHERE di.id = ?1",
                params![document, block],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?
                            .zip(row.get::<_, Option<i64>>(3)?),
                    ))
                },
            )
            .optional()?;
        let Some((document_row, current, target)) = target else {
            return Ok((missing_document(), None));
        };
        if current != expected {
            return Ok((
                revision_conflict(
                    document,
                    Some(format!("blk_{block}")),
                    current,
                    "read the current revision with sp block list",
                ),
                None,
            ));
        }
        let Some((row, position)) = target else {
            return Ok((missing_block(), None));
        };
        let (new_block, change) = match action {
            Arrangement::Split { offset } => {
                let body = transaction.query_row(
                    "SELECT CASE WHEN kind = 'text' THEN body END FROM blocks WHERE id = ?1",
                    [row],
                    |row| row.get::<_, Option<String>>(0),
                )?;
                let Some(body) = body else {
                    return Ok((
                        DocumentResponse::error("invalid_input", "only text Blocks can be split"),
                        None,
                    ));
                };
                let Some((left, right)) = body.split_at_checked(offset) else {
                    return Ok((
                        DocumentResponse::error(
                            "invalid_input",
                            "split offset must be a UTF-8 byte boundary in the current Block",
                        ),
                        None,
                    ));
                };
                transaction.execute(
                    "UPDATE blocks SET position = -position - 1 WHERE document_id = ?1 AND position > ?2",
                    params![document_row, position],
                )?;
                transaction.execute(
                    "UPDATE blocks SET position = -position WHERE document_id = ?1 AND position < 0",
                    [document_row],
                )?;
                let new_row = transaction.query_row(
                    "INSERT INTO blocks (document_id, position, kind, body, syntax, syntax_manually_selected)
                     SELECT document_id, position + 1, kind, ?2, syntax, syntax_manually_selected FROM blocks WHERE id = ?1
                     RETURNING id",
                    params![row,right],
                    |record| record.get::<_,i64>(0),
                )?;
                transaction.execute(
                    "UPDATE blocks SET body = ?2, updated_at = unixepoch() WHERE id = ?1",
                    params![row, left],
                )?;
                let new_public_id = transaction.query_row(
                    "SELECT public_id FROM block_identities WHERE block_id = ?1",
                    [new_row],
                    |record| record.get::<_, i64>(0),
                )?;
                (
                    Some(new_public_id),
                    Some(PublishedStructure::Split {
                        row,
                        new_row,
                        offset,
                    }),
                )
            }
            Arrangement::Before(neighbor) | Arrangement::After(neighbor) => {
                let beside = transaction
                    .query_row(
                        "SELECT b.id, b.position FROM blocks b
                     JOIN block_identities bi ON bi.block_id = b.id
                     WHERE b.document_id = ?1 AND bi.public_id = ?2",
                        params![document_row, neighbor],
                        |record| Ok((record.get::<_, i64>(0)?, record.get::<_, i64>(1)?)),
                    )
                    .optional()?;
                let Some((neighbor_row, beside)) = beside else {
                    return Ok((missing_block(), None));
                };
                let after = matches!(action, Arrangement::After(_));
                let forward = position < beside;
                // Exclude the neighboring row if it stays on the same side
                // of the final position. Positions can have gaps after deletion.
                let (low, high) = if forward {
                    (position, beside - i64::from(!after))
                } else {
                    (beside + i64::from(after), position)
                };
                let mut query = transaction.prepare(
                    "SELECT id, position FROM blocks WHERE document_id = ?1 AND position BETWEEN ?2 AND ?3 ORDER BY position",
                )?;
                let span = query
                    .query_map(params![document_row, low, high], |record| {
                        Ok((record.get::<_, i64>(0)?, record.get::<_, i64>(1)?))
                    })?
                    .collect::<Result<Vec<_>, _>>()?;
                if span.len() == 1 {
                    (None, None)
                } else {
                    transaction.execute(
                        "UPDATE blocks SET position = -position - 1 WHERE document_id = ?1 AND position BETWEEN ?2 AND ?3",
                        params![document_row, low, high],
                    )?;
                    let offset = if forward { 1 } else { span.len() - 1 };
                    let mut assign = transaction
                        .prepare_cached("UPDATE blocks SET position = ?1 WHERE id = ?2")?;
                    for (&(_, position), &(id, _)) in
                        span.iter().zip(span.iter().cycle().skip(offset))
                    {
                        assign.execute(params![position, id])?;
                    }
                    (
                        None,
                        Some(PublishedStructure::Move {
                            row,
                            neighbor_row,
                            after,
                        }),
                    )
                }
            }
        };
        if change.is_some() {
            transaction.execute(
                "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
                [document_row],
            )?;
        }
        let revision = transaction.query_row(
            "SELECT revision FROM document_content_versions WHERE document_id = ?1",
            [document_row],
            |record| record.get(0),
        )?;
        let (block, revision) = (format!("blk_{block}"), format_revision(document, revision));
        let result = match new_block {
            Some(id) => DocumentResult::BlockSplit(BlockSplit {
                block,
                new_block: format!("blk_{id}"),
                revision,
            }),
            None => DocumentResult::BlockUpdated(BlockUpdateReceipt { block, revision }),
        };
        let response = DocumentResponse::new(result);
        transaction.execute(
            "INSERT INTO block_structure_receipts (request_key, fingerprint, response_json) VALUES (?1, ?2, ?3)",
            params![key, &fingerprint[..], serde_json::to_string(&response)?],
        )?;
        transaction.commit()?;
        Ok((response, change))
    }

    pub(crate) fn transfer_block(
        &self,
        request: Transfer<'_>,
        active_row: Option<i64>,
    ) -> Result<(DocumentResponse, Option<PublishedStructure>), StoreError> {
        let fingerprint = request.fingerprint();
        let Transfer {
            source,
            destination,
            block,
            key,
            relative_to,
        } = request;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(receipt) = lookup_block_structure_receipt(&transaction, key, &fingerprint)? {
            return Ok((receipt, None));
        }
        let resolve = |document| {
            transaction
                .query_row(
                    "SELECT di.document_id, v.revision FROM document_identities di
             JOIN document_content_versions v ON v.document_id = di.document_id WHERE di.id = ?1",
                    [document],
                    |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
                )
                .optional()
        };
        let Some((source_row, source_revision)) = resolve(source.document)? else {
            return Ok((
                DocumentResponse::error("not_found", "source document not found; see sp doc list"),
                None,
            ));
        };
        if source_revision != source.expected {
            return Ok((
                revision_conflict(
                    source.document,
                    Some(format!("blk_{block}")),
                    source_revision,
                    "read the current source revision with sp block list",
                ),
                None,
            ));
        }
        let Some((destination_row, destination_revision)) = resolve(destination.document)? else {
            return Ok((
                DocumentResponse::error(
                    "not_found",
                    "destination document not found; see sp doc list",
                ),
                None,
            ));
        };
        if destination_revision != destination.expected {
            return Ok((
                revision_conflict(
                    destination.document,
                    None,
                    destination_revision,
                    "read the current destination revision with sp block list",
                ),
                None,
            ));
        }
        let Some(row) = transaction
            .query_row(
                "SELECT b.id FROM blocks b JOIN block_identities bi ON bi.block_id = b.id
             WHERE b.document_id = ?1 AND bi.public_id = ?2",
                params![source_row, block],
                |record| record.get::<_, i64>(0),
            )
            .optional()?
        else {
            return Ok((missing_block(), None));
        };
        let position = if let Some(relative) = relative_to {
            let Some(neighbor_position) = transaction
                .query_row(
                    "SELECT b.position FROM blocks b JOIN block_identities bi ON bi.block_id = b.id
                 WHERE b.document_id = ?1 AND bi.public_id = ?2",
                    params![destination_row, relative.neighbor],
                    |record| record.get::<_, i64>(0),
                )
                .optional()?
            else {
                return Ok((
                    DocumentResponse::error(
                        "not_found",
                        "neighbor Block not found in the destination; see sp block list",
                    ),
                    None,
                ));
            };
            let position = neighbor_position + i64::from(relative.after);
            transaction.execute(
                "UPDATE blocks SET position = -position - 1 WHERE document_id = ?1 AND position >= ?2",
                params![destination_row,position],
            )?;
            transaction.execute(
                "UPDATE blocks SET position = -position WHERE document_id = ?1 AND position < 0",
                [destination_row],
            )?;
            position
        } else {
            transaction.query_row(
                "SELECT coalesce(max(position) + 1, 0) FROM blocks WHERE document_id = ?1",
                [destination_row],
                |record| record.get(0),
            )?
        };
        // Change the owning document in place. The row, public ID, native
        // elements, allocator, and managed assets remain the same.
        transaction.execute(
            "UPDATE blocks SET document_id = ?1, position = ?2, updated_at = unixepoch() WHERE id = ?3",
            params![destination_row,position,row],
        )?;
        // Match the positions a normal GUI save would produce so a later
        // camera-only save can't invalidate this receipt's source revision.
        transaction.execute(
            "WITH ordered AS MATERIALIZED (
                 SELECT id, position, row_number() OVER (ORDER BY position) - 1 AS compact
                 FROM blocks WHERE document_id = ?1
             )
             UPDATE blocks SET position = -(SELECT compact + 1 FROM ordered WHERE ordered.id = blocks.id)
             WHERE id IN (SELECT id FROM ordered WHERE position != compact)",
            [source_row],
        )?;
        transaction.execute(
            "UPDATE blocks SET position = -position - 1 WHERE document_id = ?1 AND position < 0",
            [source_row],
        )?;
        transaction.execute(
            "UPDATE documents SET updated_at = unixepoch() WHERE id IN (?1,?2)",
            params![source_row, destination_row],
        )?;
        let arrived = if active_row == Some(destination_row) {
            let index = transaction.query_row(
                "SELECT count(*) FROM blocks WHERE document_id = ?1 AND position < ?2",
                params![destination_row, position],
                |record| record.get::<_, usize>(0),
            )?;
            let mut block = transaction.query_row(
                "SELECT kind,body,syntax,syntax_manually_selected FROM blocks WHERE id = ?1",
                [row],
                |record| {
                    let kind: String = record.get(0)?;
                    Ok(Block {
                        id: Some(row),
                        kind: BlockKind::from_storage_key(&kind),
                        body: record.get(1)?,
                        syntax: record.get(2)?,
                        syntax_manually_selected: record.get(3)?,
                    })
                },
            )?;
            if block.kind == BlockKind::Whiteboard {
                block.body = load_whiteboard_scene(&transaction, row, &block.body, None)?.0;
            }
            Some((index, block))
        } else {
            None
        };
        let revision = |row, public| -> Result<String, rusqlite::Error> {
            transaction.query_row(
                "SELECT revision FROM document_content_versions WHERE document_id = ?1",
                [row],
                |record| Ok(format_revision(public, record.get(0)?)),
            )
        };
        let response = DocumentResponse::new(DocumentResult::BlockTransferred(TransferReceipt {
            block: format!("blk_{block}"),
            source: format!("doc_{}", source.document),
            destination: format!("doc_{}", destination.document),
            source_revision: revision(source_row, source.document)?,
            destination_revision: revision(destination_row, destination.document)?,
        }));
        transaction.execute(
            "INSERT INTO block_structure_receipts (request_key, fingerprint, response_json) VALUES (?1, ?2, ?3)",
            params![key, &fingerprint[..],serde_json::to_string(&response)?],
        )?;
        transaction.commit()?;
        Ok((
            response,
            Some(PublishedStructure::Transfer { row, arrived }),
        ))
    }

    pub(crate) fn get_text_block(
        &self,
        document: i64,
        block: i64,
    ) -> Result<Option<TextBlockSnapshot>, StoreError> {
        self.get_text_block_bounded(document, block, None)
    }

    pub(crate) fn get_text_block_bounded(
        &self,
        document: i64,
        block: i64,
        max_bytes: Option<usize>,
    ) -> Result<Option<TextBlockSnapshot>, StoreError> {
        let snapshot = self
            .connect_read_only()?
            .query_row(
                "SELECT CASE WHEN ?3 IS NULL OR length(CAST(b.body AS BLOB)) <= ?3 THEN b.body END,
                        v.revision, b.syntax, b.syntax_manually_selected FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2 AND b.kind = 'text'",
                params![document, block, max_bytes],
                |row| {
                    Ok(Some(TextBlockSnapshot {
                        body: match row.get(0)? {
                            Some(body) => body,
                            None => return Ok(None),
                        },
                        revision: row.get(1)?,
                        manual_syntax: if row.get::<_, bool>(3)? {
                            Some(crate::language::syntax_by_id(&row.get::<_, String>(2)?))
                        } else {
                            None
                        },
                    }))
                },
            )
            .optional()?;
        snapshot
            .map(|body| body.ok_or(StoreError::TextBlockTooLarge))
            .transpose()
    }

    pub(crate) fn block_row(&self, public_id: i64) -> Result<Option<i64>, StoreError> {
        Ok(self
            .connect_read_only()?
            .query_row(
                "SELECT block_id FROM block_identities WHERE public_id = ?1",
                [public_id],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn get_whiteboard_revision(
        &self,
        document: i64,
        board: i64,
    ) -> Result<Option<i64>, StoreError> {
        Ok(self
            .connect_read_only()?
            .query_row(
                "SELECT v.revision FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2 AND b.kind = 'whiteboard'",
                params![document, board],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub(crate) fn get_whiteboard(
        &self,
        document: i64,
        block: i64,
    ) -> Result<Option<WhiteboardSnapshot>, StoreError> {
        let mut connection = self.connect_read_only()?;
        let snapshot = connection.transaction()?;
        let board = snapshot
            .query_row(
                "SELECT b.id, b.body, v.revision FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2 AND b.kind = 'whiteboard'",
                params![document, block],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                    ))
                },
            )
            .optional()?;
        let Some((row, body, revision)) = board else {
            return Ok(None);
        };
        let mut scene: Scene = serde_json::from_str(&body)?;
        let elements = read_scene_elements(&snapshot, row, std::convert::identity)?;
        if !elements.is_empty() {
            scene.elements = elements;
        }
        let watch_cursor =
            whiteboard_watch::cursor(block, whiteboard_watch::latest_sequence(&snapshot)?);
        Ok(Some(WhiteboardSnapshot {
            revision,
            scene,
            watch_cursor,
        }))
    }

    pub(crate) fn portable_document_snapshot(
        &self,
        id: i64,
    ) -> Result<Option<crate::portable::PortableSnapshot>, StoreError> {
        let mut connection = self.connect_read_only()?;
        let snapshot = connection.transaction()?;
        let row = snapshot
            .query_row(
                "SELECT d.id,d.title,v.revision FROM documents d
             JOIN document_identities i ON i.document_id=d.id
             JOIN document_content_versions v ON v.document_id=d.id WHERE i.id=?1",
                [id],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        let Some((owner, title, revision)) = row else {
            return Ok(None);
        };
        let blocks = Self::read_blocks(&snapshot, &mut WhiteboardElementCache::default(), owner)?;
        Ok(Some(crate::portable::PortableSnapshot {
            owner,
            title,
            revision: format_revision(id, revision),
            blocks,
        }))
    }

    pub(crate) fn import_portable_document(
        &self,
        key: &str,
        bundle: crate::portable::Bundle,
    ) -> anyhow::Result<DocumentCreation> {
        let digest = bundle.fingerprint()?;
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let previous = transaction.query_row(
            "SELECT digest=?2,public_id,title FROM portable_import_receipts WHERE request_key=?1",
            params![key,&digest[..]],|row|Ok((row.get::<_,bool>(0)?,row.get(1)?,row.get(2)?)),
        ).optional()?;
        if let Some((same, public_id, title)) = previous {
            if !same {
                return Err(StoreError::IdempotencyMismatch.into());
            }
            return Ok(DocumentCreation::Replayed { public_id, title });
        }
        let assets = bundle
            .validate_assets()
            .map_err(StoreError::InvalidPortableAsset)?;
        let paths = crate::portable::persist_bundle_assets(&self.whiteboard_assets_path(), assets)?;
        let document = insert_document(&transaction, bundle.title.clone(), None, false)?;
        let blocks = bundle.into_blocks(document.id, &paths)?;
        let cache = WhiteboardBlockCache::default();
        let mut pending = PendingWhiteboards::default();
        for (position, block) in blocks.iter().enumerate() {
            insert_block(
                &transaction,
                document.id,
                position,
                block,
                &cache,
                &mut pending,
            )?;
        }
        whiteboard_watch::record_changes(&transaction, &pending.changed, "agent", None)?;
        transaction.execute(
            "INSERT INTO portable_import_receipts(request_key,digest,public_id,title) VALUES (?1,?2,?3,?4)",
            params![key,&digest[..],document.public_id,document.title],
        )?;
        transaction.commit()?;
        Ok(DocumentCreation::New(document))
    }

    pub(crate) fn whiteboard_template_catalog(
        &self,
        before: Option<i64>,
    ) -> Result<DocumentResponse, StoreError> {
        crate::whiteboard_templates::list(&self.connect_read_only()?, before)
    }

    pub(crate) fn whiteboard_apply_receipt(
        &self,
        request: &GuardedApply<'_>,
    ) -> Result<Option<DocumentResponse>, StoreError> {
        whiteboard_batch_receipt(&self.connect_read_only()?, request)
    }

    pub(crate) fn try_whiteboard_apply_receipt(
        &self,
        request: &GuardedApply<'_>,
    ) -> Result<Option<DocumentResponse>, StoreError> {
        let connection = self.connect_read_only()?;
        connection.busy_timeout(Duration::ZERO)?;
        whiteboard_batch_receipt(&connection, request)
    }

    pub(crate) fn apply_whiteboard(
        &self,
        request: GuardedApply<'_>,
    ) -> Result<(DocumentResponse, Option<PublishedBoard>), StoreError> {
        self.apply_whiteboard_transaction(request, true)
    }

    pub(crate) fn try_apply_whiteboard(
        &self,
        request: GuardedApply<'_>,
    ) -> Result<(DocumentResponse, Option<PublishedBoard>), StoreError> {
        self.apply_whiteboard_transaction(request, false)
    }

    fn apply_whiteboard_transaction(
        &self,
        request: GuardedApply<'_>,
        wait: bool,
    ) -> Result<(DocumentResponse, Option<PublishedBoard>), StoreError> {
        let preview = request.key.is_none();
        // Join an already-running GUI save before reading or invalidating its cache.
        let mut cache = if preview {
            None
        } else if wait {
            Some(
                self.whiteboard_elements
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()),
            )
        } else {
            match self.whiteboard_elements.try_lock() {
                Ok(guard) => Some(guard),
                Err(std::sync::TryLockError::WouldBlock) => return Err(StoreError::WriterBusy),
                Err(std::sync::TryLockError::Poisoned(error)) => Some(error.into_inner()),
            }
        };
        let mut connection = if preview {
            self.connect_read_only()?
        } else {
            self.connect_with_timeout(if wait {
                Duration::from_secs(2)
            } else {
                Duration::ZERO
            })?
        };
        let transaction = connection.transaction_with_behavior(if preview {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        })?;
        if let Some(response) = whiteboard_batch_receipt(&transaction, &request)? {
            return Ok((response, None));
        }
        let target = transaction
            .query_row(
                "SELECT b.id, b.document_id, b.body, v.revision FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2 AND b.kind = 'whiteboard'",
                params![request.document, request.board],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((row, document_row, metadata, mut revision)) = target else {
            return Ok((
                DocumentResponse::error("not_found", "Whiteboard not found in this document"),
                None,
            ));
        };
        if revision != request.revision {
            return Ok((
                DocumentResponse::revision_conflict(
                    format!("doc_{}", request.document),
                    format!("blk_{}", request.board),
                    format_revision(request.document, revision),
                    "document changed; read the current Whiteboard with sp whiteboard overview",
                ),
                None,
            ));
        }
        let (mut scene, before) = load_whiteboard_candidate(&transaction, row, &metadata)?;
        if let Some(scope) = &request.scope
            && let crate::whiteboard_apply::BoardPlan::Patch(patch) = request.plan
            && !patch.targets_fit(&scene, scope)
        {
            return Ok((
                DocumentResponse::error(
                    "scope_denied",
                    "a proposal references an element outside the approved region",
                ),
                None,
            ));
        }
        use crate::whiteboard_apply::BoardPlan;
        let (applied, preview_plan) = match request.plan {
            BoardPlan::Patch(patch) => match patch.apply(&mut scene) {
                Ok(applied) => (applied, preview.then(|| patch.clone())),
                Err(message) => {
                    return Ok((DocumentResponse::error("invalid_input", message), None));
                }
            },
            BoardPlan::Template(plan) => match plan.apply(&transaction, &mut scene)? {
                Ok(applied) => (applied, None),
                Err((code, message)) => return Ok((DocumentResponse::error(code, message), None)),
            },
            BoardPlan::Asset(plan) => {
                match plan.apply(&mut scene, &self.whiteboard_assets_path()) {
                    Ok(applied) => (applied, None),
                    Err(error) => {
                        return Ok((
                            DocumentResponse::error("invalid_asset", format!("{error:#}")),
                            None,
                        ));
                    }
                }
            }
        };
        let after = scene
            .elements
            .iter()
            .cloned()
            .map(Arc::new)
            .collect::<Vec<_>>();
        let mut affected = Affected::between(&before, &after);
        if let Some(scope) = &request.scope {
            if !scope.changes_fit(&before, &scene.elements) {
                return Ok((
                    DocumentResponse::error(
                        "scope_denied",
                        "the proposed change would affect content outside the approved region",
                    ),
                    None,
                ));
            }
            if std::time::Instant::now() >= scope.deadline {
                return Ok((
                    DocumentResponse::error(
                        "session_invalid",
                        "the collaboration session expired before the proposal could be processed",
                    ),
                    None,
                ));
            }
        }
        let layout = LayoutDelta::between(&before, &after, request.scope.as_ref());
        let mut change_id = None;
        let mut publish = None;
        if !preview && let Some(delta) = affected.take() {
            let recovery = Recovery::encode(&before, &after, Some(&applied.order_subjects))?;
            if recovery.is_none() && request.scope.as_ref().is_some_and(|scope| scope.text_only) {
                return Ok((
                    DocumentResponse::error(
                        "not_revertible",
                        "this edit cannot be retained for reversal; review it as a suggestion instead",
                    ),
                    None,
                ));
            }
            let change = JournalChange {
                row,
                affected: delta,
                recovery,
            };
            (revision, change_id) = persist_whiteboard_change(
                &transaction,
                document_row,
                &mut scene,
                &change,
                request
                    .scope
                    .as_ref()
                    .and_then(|scope| scope.attribution.as_ref()),
            )?;
            let body = serde_json::to_string(&scene)?;
            publish = Some(PublishedBoard {
                row,
                scene,
                body,
                order: PublishedOrder::Relative(applied.placements),
            });
            affected = Some(change.affected);
        }
        if let Some(scope) = &request.scope
            && let Some(affected) = &mut affected
        {
            affected.restrict_receipt_to(scope.region);
        }
        let report = ApplyReply {
            apply: ApplyReport {
                document: format!("doc_{}", request.document),
                board: format!("blk_{}", request.board),
                revision: format_revision(request.document, revision),
                dry_run: preview,
                change_id,
                references: applied.references,
                affected: affected.unwrap_or_default().into(),
                layout: Some(layout),
                plan: preview_plan,
            },
        };
        if let Some(key) = request.key {
            transaction.execute(
                "INSERT INTO whiteboard_batch_receipts (request_key, document_id, board_id, expected_revision, digest, response_json)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![key, request.document, request.board, request.revision, &request.digest[..], serde_json::to_string(&report)?],
            )?;
        }
        if request
            .scope
            .as_ref()
            .is_some_and(|scope| std::time::Instant::now() >= scope.deadline)
        {
            return Ok((
                DocumentResponse::error(
                    "session_invalid",
                    "the collaboration session expired before the proposal could commit",
                ),
                None,
            ));
        }
        transaction.commit()?;
        if publish.is_some()
            && let Some(cache) = cache.as_mut()
        {
            cache.blocks.remove(&row);
        }
        Ok((
            DocumentResponse::new(DocumentResult::AppliedWhiteboard(report)),
            publish,
        ))
    }

    pub(crate) fn whiteboard_revert_target(
        &self,
        change: i64,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        Ok(self
            .connect_read_only()?
            .query_row(
                "SELECT b.id, di.id FROM whiteboard_change_log entry
             JOIN block_identities bi ON bi.public_id = entry.board
             JOIN blocks b ON b.id = bi.block_id
             JOIN document_identities di ON di.document_id = b.document_id
             WHERE entry.sequence = ?1",
                [change],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn whiteboard_revert_receipt(
        &self,
        request: &RevertRequest<'_>,
    ) -> Result<Option<DocumentResponse>, StoreError> {
        if request.key.is_none() {
            return Ok(None);
        }
        lookup_revert_receipt(&self.connect_read_only()?, request)
    }

    pub(crate) fn revert_whiteboard(
        &self,
        request: RevertRequest<'_>,
        live_preview: Option<(i64, &Scene)>,
    ) -> Result<(DocumentResponse, Option<PublishedBoard>), StoreError> {
        let preview = request.key.is_none();
        let mut cache = (!preview).then(|| {
            self.whiteboard_elements
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
        });
        let mut connection = if preview {
            self.connect_read_only()?
        } else {
            self.connect()?
        };
        let transaction = connection.transaction_with_behavior(if preview {
            TransactionBehavior::Deferred
        } else {
            TransactionBehavior::Immediate
        })?;
        if let Some(receipt) = lookup_revert_receipt(&transaction, &request)? {
            return Ok((receipt, None));
        }
        if !table_exists(&transaction, "whiteboard_change_inverse")? {
            return Ok((
                DocumentResponse::error(
                    "not_revertible",
                    "this workspace has not recorded Whiteboard inverse data",
                ),
                None,
            ));
        }
        let target = transaction.query_row(
            "SELECT b.id, b.document_id, di.id, entry.board, b.body, v.revision, history.recovery_json
             FROM whiteboard_change_log entry
             JOIN block_identities bi ON bi.public_id = entry.board
             JOIN blocks b ON b.id = bi.block_id AND b.kind = 'whiteboard'
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             LEFT JOIN whiteboard_change_inverse history ON history.sequence = entry.sequence
             WHERE entry.sequence = ?1",
            [request.change],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, i64>(2)?, row.get::<_, i64>(3)?,
                row.get::<_, String>(4)?, row.get::<_, i64>(5)?, row.get::<_, Option<String>>(6)?)),
        ).optional()?;
        let Some((row, document_row, document, board, metadata, mut revision, recovery)) = target
        else {
            return Ok((
                DocumentResponse::error(
                    "not_found",
                    "change is missing, expired, or its Whiteboard was deleted",
                ),
                None,
            ));
        };
        let Some(recovery) = recovery else {
            return Ok((
                DocumentResponse::error(
                    "not_revertible",
                    "this change predates inverse recording or exceeded the recovery size limit",
                ),
                None,
            ));
        };
        let (mut scene, before) = if let Some((live_row, live_scene)) = live_preview
            && preview
            && live_row == row
        {
            (
                live_scene.clone(),
                live_scene.elements.iter().cloned().map(Arc::new).collect(),
            )
        } else {
            load_whiteboard_candidate(&transaction, row, &metadata)?
        };
        let inverse: Recovery = serde_json::from_str(&recovery)?;
        let order = match inverse.reverse(&mut scene) {
            Ok(order) => order,
            Err(message) => {
                return Ok((
                    revision_conflict(document, Some(format!("blk_{board}")), revision, &message),
                    None,
                ));
            }
        };
        let after = scene
            .elements
            .iter()
            .cloned()
            .map(Arc::new)
            .collect::<Vec<_>>();
        let Some(delta) = Affected::between(&before, &after) else {
            return Ok((
                DocumentResponse::error(
                    "conflict",
                    "the current Whiteboard already has this change reversed",
                ),
                None,
            ));
        };
        let layout = LayoutDelta::between(&before, &after, None);
        let mut change_id = None;
        let mut publish = None;
        let affected = if preview {
            delta
        } else {
            let recovery = Recovery::encode(&before, &after, Some(&order.subjects()))?;
            let change = JournalChange {
                row,
                affected: delta,
                recovery,
            };
            (revision, change_id) =
                persist_whiteboard_change(&transaction, document_row, &mut scene, &change, None)?;
            publish = Some(PublishedBoard {
                row,
                body: serde_json::to_string(&scene)?,
                scene,
                order: PublishedOrder::Restored(order),
            });
            change.affected
        };
        let response = RevertReport {
            reverted_change: whiteboard_watch::change_id(request.change),
            document: format!("doc_{document}"),
            board: format!("blk_{board}"),
            revision: format_revision(document, revision),
            change_id,
            dry_run: preview,
            affected: affected.into(),
            layout: Some(layout),
        };
        if let Some(key) = request.key {
            transaction.execute(
                "INSERT INTO whiteboard_revert_receipts (request_key, original_change, response_json) VALUES (?1, ?2, ?3)",
                params![key, request.change, serde_json::to_string(&response)?],
            )?;
        }
        transaction.commit()?;
        if let Some(cache) = &mut cache {
            cache.blocks.remove(&row);
        }
        Ok((
            DocumentResponse::new(DocumentResult::RevertedWhiteboard(RevertReply {
                revert: response,
            })),
            publish,
        ))
    }

    pub(crate) fn create_closed_block(
        &self,
        document: i64,
        key: &str,
        input: ClosedBlockInput<'_>,
    ) -> TextBlockResult<i64> {
        let payload = match input {
            ClosedBlockInput::Text(text) => text.as_bytes(),
            // Existing receipts hash text verbatim; a non-UTF-8 prefix gives
            // Whiteboards a distinct payload without invalidating those receipts.
            ClosedBlockInput::Whiteboard => b"\xffwhiteboard",
        };
        let digest: [u8; 32] = Sha256::digest(payload).into();
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let receipt = transaction
            .query_row(
                "SELECT public_id, document_id = ?2 AND body_digest = ?3
             FROM text_block_creation_receipts WHERE request_key = ?1",
                params![key, document, &digest[..]],
                |row| Ok((row.get(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?;
        if let Some((id, matches)) = receipt {
            return Ok(if matches {
                Ok(id)
            } else {
                Err(TextBlockError::IdempotencyMismatch)
            });
        }
        let target = transaction
            .query_row(
                "SELECT d.id, d.tab_position IS NOT NULL FROM documents d
             JOIN document_identities di ON di.document_id = d.id WHERE di.id = ?1",
                [document],
                |row| Ok((row.get::<_, i64>(0)?, row.get::<_, bool>(1)?)),
            )
            .optional()?;
        let Some((document_id, open)) = target else {
            return Ok(Err(TextBlockError::NotFound));
        };
        if open {
            return Ok(Err(TextBlockError::OpenDocument));
        }
        let (kind, body, syntax) = match input {
            ClosedBlockInput::Text(text) => (
                BlockKind::Text,
                Cow::Borrowed(text),
                crate::language::detect_syntax(text).id,
            ),
            ClosedBlockInput::Whiteboard => (
                BlockKind::Whiteboard,
                Cow::Owned(serde_json::to_string(&Scene::default())?),
                crate::language::PLAIN_TEXT_ID,
            ),
        };
        transaction.execute(
            "INSERT INTO blocks (document_id, position, kind, body, syntax)
             SELECT ?1, COALESCE(MAX(position) + 1, 0), ?2, ?3, ?4 FROM blocks WHERE document_id = ?1",
            params![document_id, kind.storage_key(), body.as_ref(), syntax],
        )?;
        let public_id: i64 = transaction.query_row(
            "SELECT public_id FROM block_identities WHERE block_id = last_insert_rowid()",
            [],
            |row| row.get(0),
        )?;
        transaction.execute(
            "INSERT INTO text_block_creation_receipts (request_key, document_id, public_id, body_digest)
             VALUES (?1, ?2, ?3, ?4)",
            params![key, document, public_id, &digest[..]],
        )?;
        transaction.execute(
            "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
            [document_id],
        )?;
        transaction.commit()?;
        Ok(Ok(public_id))
    }

    pub(crate) fn text_block_update_receipt(
        &self,
        request: &TextBlockUpdate<'_>,
    ) -> TextBlockResult<Option<i64>> {
        lookup_text_update_receipt(&self.connect_read_only()?, request)
    }

    pub(crate) fn update_text_block(
        &self,
        request: TextBlockUpdate<'_>,
    ) -> TextBlockResult<TextBlockCommit> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        match lookup_text_update_receipt(&transaction, &request)? {
            Ok(Some(revision)) => {
                return Ok(Ok(TextBlockCommit {
                    revision,
                    changed: None,
                }));
            }
            Err(error) => return Ok(Err(error)),
            Ok(None) => {}
        }
        let TextBlockUpdate {
            document,
            block,
            expected_revision,
            key,
            body,
        } = request;
        let digest: [u8; 32] = Sha256::digest(body.as_bytes()).into();
        let target = transaction.query_row(
            "SELECT b.id, b.document_id, b.body = ?3, b.syntax, b.syntax_manually_selected, v.revision
             FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             JOIN document_content_versions v ON v.document_id = b.document_id
             WHERE di.id = ?1 AND bi.public_id = ?2 AND b.kind = 'text'",
            params![document, block, body],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?, row.get::<_, bool>(2)?,
                row.get::<_, String>(3)?, row.get::<_, bool>(4)?, row.get::<_, i64>(5)?)),
        ).optional()?;
        let Some((row, document_row, unchanged, mut syntax, manual_syntax, revision)) = target
        else {
            return Ok(Err(TextBlockError::NotFound));
        };
        if revision != expected_revision {
            return Ok(Err(TextBlockError::Conflict(revision)));
        }
        let (revision, changed) = if unchanged {
            (revision, None)
        } else {
            if !manual_syntax {
                syntax = crate::language::detect_syntax(body).id.to_owned();
            }
            transaction.execute(
                "UPDATE blocks SET body = ?2, syntax = ?3, updated_at = unixepoch() WHERE id = ?1",
                params![row, body, syntax],
            )?;
            let revision = transaction.query_row(
                "SELECT revision FROM document_content_versions WHERE document_id = ?1",
                [document_row],
                |row| row.get(0),
            )?;
            transaction.execute(
                "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
                [document_row],
            )?;
            (revision, Some((row, syntax)))
        };
        transaction.execute(
            "INSERT INTO text_block_update_receipts
                 (request_key, document_id, block_id, expected_revision, body_digest, committed_revision)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![key, document, block, expected_revision, &digest[..], revision],
        )?;
        transaction.commit()?;
        Ok(Ok(TextBlockCommit { revision, changed }))
    }

    #[cfg(test)]
    pub fn save(&self, blocks: Vec<Block>) -> Result<Vec<Block>, StoreError> {
        let document_id = self.active_document_id()?;
        let changed_block_count = blocks.len();
        self.save_document(document_id, blocks, changed_block_count, &[])
    }

    pub fn save_document(
        &self,
        document_id: i64,
        blocks: Vec<Block>,
        changed_block_count: usize,
        assignment_bounds: &[crate::collaboration::assignments::Fallback],
    ) -> Result<Vec<Block>, StoreError> {
        let sequence = self.reserve_save();
        self.save_snapshot(
            document_id,
            blocks,
            changed_block_count,
            sequence,
            assignment_bounds,
        )?
        .ok_or(StoreError::SupersededSave)
    }

    // Reserve on the UI thread, before handing the snapshot to a worker.
    pub(crate) fn reserve_save(&self) -> u64 {
        self.save_sequence.fetch_add(1, Ordering::SeqCst) + 1
    }

    pub(crate) fn save_snapshot(
        &self,
        document_id: i64,
        mut blocks: Vec<Block>,
        changed_block_count: usize,
        sequence: u64,
        assignment_bounds: &[crate::collaboration::assignments::Fallback],
    ) -> Result<Option<Vec<Block>>, StoreError> {
        // SQLite serializes writers already. Keeping this cache guard for the
        // transaction makes cloned Store handles observe the same exact scene
        // snapshot and avoids both SQLITE_BUSY races and stale cache commits.
        let mut whiteboard_elements = self
            .whiteboard_elements
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.save_sequence.load(Ordering::SeqCst) != sequence {
            return Ok(None);
        }
        // The sole blank editor affordance has no identity until the user
        // gives it content, explicitly selects a syntax, or adds another Block.
        let placeholder = if matches!(blocks.as_slice(), [block]
            if block.id.is_none() && block.kind == BlockKind::Text && block.body.is_empty()
                && !block.syntax_manually_selected)
        {
            blocks.pop()
        } else {
            None
        };
        whiteboard_elements.select_document(document_id);
        let mut pending_whiteboard_elements = PendingWhiteboards::default();
        let mut connection = self.connect()?;
        // Reserve the SQLite writer before reading positions; a concurrent CLI
        // create must not invalidate an autosave's read snapshot.
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut existing_positions = {
            let mut statement = transaction.prepare(
                "SELECT id, position FROM blocks WHERE document_id = ?1 ORDER BY position",
            )?;
            statement
                .query_map([document_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<BTreeMap<i64, i64>, _>>()?
        };
        let positions_changed = blocks.iter().enumerate().any(|(position, block)| {
            block.id.is_some_and(|id| {
                existing_positions
                    .get(&id)
                    .is_some_and(|saved_position| *saved_position != position as i64)
            })
        });
        let has_unpersisted_blocks = blocks.iter().any(|block| block.id.is_none());

        if should_bulk_save(&blocks, changed_block_count, positions_changed) {
            replace_blocks(
                &transaction,
                document_id,
                &mut blocks,
                &existing_positions,
                &whiteboard_elements.blocks,
                &mut pending_whiteboard_elements,
            )?;
        } else {
            // A canceled autosave can commit its transaction without returning the
            // assigned row ids to the UI. Stage existing positions whenever an
            // unpersisted block is present so the next save can safely replace
            // those orphaned rows instead of violating (document_id, position).
            if positions_changed || has_unpersisted_blocks {
                transaction.execute(
                    "UPDATE blocks SET position = -position - 1 WHERE document_id = ?1",
                    [document_id],
                )?;
            }

            for (position, block) in blocks.iter_mut().enumerate() {
                if block
                    .id
                    .is_some_and(|id| existing_positions.remove(&id).is_some())
                {
                    update_block(
                        &transaction,
                        document_id,
                        position,
                        block,
                        &whiteboard_elements.blocks,
                        &mut pending_whiteboard_elements,
                    )?;
                } else {
                    block.id = None;
                    block.id = Some(insert_block(
                        &transaction,
                        document_id,
                        position,
                        block,
                        &whiteboard_elements.blocks,
                        &mut pending_whiteboard_elements,
                    )?);
                }
            }

            for block_id in existing_positions.keys() {
                transaction.execute(
                    "DELETE FROM block_identities WHERE block_id = ?1",
                    [block_id],
                )?;
                transaction.execute(
                    "DELETE FROM blocks WHERE id = ?1 AND document_id = ?2",
                    params![block_id, document_id],
                )?;
                pending_whiteboard_elements.cache.insert(*block_id, None);
            }
        }
        crate::collaboration::assignments::persist_fallbacks(
            &transaction,
            document_id,
            assignment_bounds,
        )?;
        transaction.execute(
            "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
            [document_id],
        )?;
        whiteboard_watch::record_changes(
            &transaction,
            &pending_whiteboard_elements.changed,
            "human",
            None,
        )?;

        transaction.commit()?;
        for (block_id, elements) in pending_whiteboard_elements.cache {
            if let Some(elements) = elements {
                whiteboard_elements.blocks.insert(block_id, elements);
            } else {
                whiteboard_elements.blocks.remove(&block_id);
            }
        }
        blocks.extend(placeholder);
        Ok(Some(blocks))
    }

    pub fn load_documents(&self) -> Result<Vec<Document>, StoreError> {
        Self::read_documents(&self.connect_read_only()?)
    }

    fn read_documents(connection: &Connection) -> Result<Vec<Document>, StoreError> {
        let mut statement = connection.prepare(
            "SELECT documents.id, title, tab_position, active, document_identities.id
             FROM documents JOIN document_identities ON document_identities.document_id = documents.id
             ORDER BY
                CASE WHEN tab_position IS NULL THEN 1 ELSE 0 END,
                tab_position,
                updated_at DESC,
                documents.id",
        )?;
        let rows = statement.query_map([], |row| {
            Ok(Document {
                id: row.get(0)?,
                title: row.get(1)?,
                tab_position: row.get(2)?,
                active: row.get(3)?,
                public_id: row.get(4)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn create_document(&self) -> Result<Document, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let title = next_untitled_title(&transaction)?;
        let tab_position = next_tab_position(&transaction)?;
        transaction.execute("UPDATE documents SET active = 0", [])?;
        let document = insert_document(&transaction, title, Some(tab_position), true)?;
        transaction.commit()?;
        Ok(document)
    }

    pub(crate) fn create_document_for_cli(
        &self,
        request_key: &str,
        title: Option<&str>,
    ) -> Result<DocumentCreation, StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = transaction
            .query_row(
                "SELECT requested_title, public_id, created_title
                 FROM document_creation_receipts WHERE request_key = ?1",
                [request_key],
                |row| Ok((row.get::<_, Option<String>>(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()?;
        if let Some((original_title, public_id, created_title)) = existing {
            if original_title.as_deref() != title {
                return Err(StoreError::IdempotencyMismatch);
            }
            return Ok(DocumentCreation::Replayed {
                public_id,
                title: created_title,
            });
        }
        let created_title = match title {
            Some(title) => title.to_owned(),
            None => next_untitled_title(&transaction)?,
        };
        let document = insert_document(&transaction, created_title, None, false)?;
        transaction.execute(
            "INSERT INTO document_creation_receipts
             (request_key, requested_title, public_id, created_title)
             VALUES (?1, ?2, ?3, ?4)",
            params![request_key, title, document.public_id, document.title],
        )?;
        transaction.commit()?;
        Ok(DocumentCreation::New(document))
    }

    pub fn activate_document(&self, document_id: i64) -> Result<(), StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        set_active_tab(&transaction, document_id)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn close_document(&self, document_id: i64) -> Result<(), StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        close_tab(&transaction, document_id)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn rename_document(&self, document_id: i64, title: &str) -> Result<(), StoreError> {
        let connection = self.connect()?;
        connection.execute(
            "UPDATE documents SET title = ?2, updated_at = unixepoch() WHERE id = ?1 AND title != ?2",
            params![document_id, title],
        )?;
        Ok(())
    }

    pub(crate) fn preview_document_deletion(
        &self,
        id: i64,
    ) -> Result<Option<DeletionScope>, StoreError> {
        Ok(self
            .connect_read_only()?
            .query_row(
                "SELECT v.revision, d.title,
                    (SELECT count(*) FROM blocks WHERE document_id = d.id),
                    (SELECT count(*) FROM blocks WHERE document_id = d.id AND kind = 'whiteboard')
             FROM document_identities i
             JOIN documents d ON d.id = i.document_id
             JOIN document_content_versions v ON v.document_id = d.id
             WHERE i.id = ?1",
                [id],
                |row| {
                    Ok(DeletionScope {
                        revision: row.get(0)?,
                        title: row.get(1)?,
                        blocks: row.get(2)?,
                        whiteboards: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub(crate) fn confirm_document_deletion(
        &self,
        id: i64,
        expected: i64,
        key: &str,
        live: bool,
    ) -> Result<DeletionOutcome, StoreError> {
        // Keep the same lock order as save_snapshot and transition_live_tab.
        let mut cache = self
            .whiteboard_elements
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let known = transaction.query_row(
            "SELECT public_id = ?2 AND expected_revision = ?3 FROM document_deletion_receipts WHERE request_key = ?1",
            params![key, id, expected], |row| row.get::<_, bool>(0),
        ).optional()?;
        if let Some(matches) = known {
            return Ok(if matches {
                DeletionOutcome::Replayed
            } else {
                DeletionOutcome::KeyReused
            });
        }
        let Some((row, revision)) = transaction.query_row(
            "SELECT i.document_id, v.revision
             FROM document_identities i JOIN document_content_versions v ON v.document_id = i.document_id
             WHERE i.id = ?1",
            [id], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        ).optional()? else {
            return Ok(DeletionOutcome::Missing);
        };
        if revision != expected {
            return Ok(DeletionOutcome::Conflict(revision));
        }
        let retired = {
            let mut statement = transaction
                .prepare("SELECT id FROM blocks WHERE document_id = ?1 AND kind = 'whiteboard'")?;
            statement
                .query_map([row], |row| row.get::<_, i64>(0))?
                .collect::<Result<Vec<_>, _>>()?
        };
        let next = close_tab(&transaction, row)?;
        remove_document(&transaction, row)?;
        transaction.execute(
            "INSERT INTO document_deletion_receipts (request_key, public_id, expected_revision) VALUES (?1, ?2, ?3)",
            params![key, id, expected],
        )?;
        let tabs = if live {
            let open_editor = next
                .map(|row| {
                    Self::read_blocks(&transaction, &mut cache, row).map(|blocks| (row, blocks))
                })
                .transpose()?;
            Some(LiveTabs {
                documents: Self::read_documents(&transaction)?,
                open_editor,
            })
        } else {
            None
        };
        transaction.commit()?;
        for row in retired {
            cache.blocks.remove(&row);
        }
        Ok(DeletionOutcome::Deleted(tabs))
    }

    pub fn delete_document(&self, document_id: i64) -> Result<(), StoreError> {
        let mut connection = self.connect()?;
        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        remove_document(&transaction, document_id)?;
        transaction.commit()?;
        Ok(())
    }

    pub fn load_keybindings(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let connection = self.connect()?;
        let mut statement =
            connection.prepare("SELECT action, keystroke FROM keybindings ORDER BY action")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_keybinding(&self, action: &str, keystroke: Option<&str>) -> Result<(), StoreError> {
        let connection = self.connect()?;
        if let Some(keystroke) = keystroke {
            connection.execute(
                "INSERT INTO keybindings (action, keystroke, updated_at)
                 VALUES (?1, ?2, unixepoch())
                 ON CONFLICT(action) DO UPDATE SET
                    keystroke = excluded.keystroke,
                    updated_at = unixepoch()",
                params![action, keystroke],
            )?;
        } else {
            connection.execute("DELETE FROM keybindings WHERE action = ?1", [action])?;
        }
        Ok(())
    }

    pub fn load_preferences(&self) -> Result<BTreeMap<String, String>, StoreError> {
        let connection = self.connect_read_only()?;
        let mut statement =
            connection.prepare("SELECT key, value FROM preferences ORDER BY key")?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn set_preference(&self, key: &str, value: Option<&str>) -> Result<(), StoreError> {
        let connection = self.connect()?;
        if let Some(value) = value {
            connection.execute(
                "INSERT INTO preferences (key, value, updated_at)
                 VALUES (?1, ?2, unixepoch())
                 ON CONFLICT(key) DO UPDATE SET
                    value = excluded.value,
                    updated_at = unixepoch()",
                params![key, value],
            )?;
        } else {
            connection.execute("DELETE FROM preferences WHERE key = ?1", [key])?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn active_document_id(&self) -> Result<i64, StoreError> {
        let connection = self.connect()?;
        Ok(connection.query_row(
            "SELECT id FROM documents ORDER BY active DESC, id LIMIT 1",
            [],
            |row| row.get(0),
        )?)
    }

    fn connect(&self) -> Result<Connection, StoreError> {
        self.connect_with_timeout(Duration::from_secs(2))
    }

    fn connect_with_timeout(&self, timeout: Duration) -> Result<Connection, StoreError> {
        let connection = Connection::open(&self.path)?;
        connection.busy_timeout(timeout)?;
        connection.pragma_update(None, "foreign_keys", true)?;
        connection.pragma_update(None, "journal_mode", "WAL")?;
        connection.pragma_update(None, "synchronous", "FULL")?;
        connection.pragma_update(None, "wal_autocheckpoint", 100)?;
        Ok(connection)
    }

    pub(crate) fn search_live_text(
        &self,
        query: &str,
        document: &Document,
        blocks: &[Block],
        limit: usize,
    ) -> Result<SearchOverlay, StoreError> {
        let mut overlay = SearchOverlay {
            document: document.public_id,
            hits: Vec::new(),
            truncated: false,
        };
        let mut matches = blocks.iter().filter_map(|block| {
            if block.kind != BlockKind::Text {
                return None;
            }
            Some((block.id?, block.body.as_str(), block.body.find(query)?))
        });
        let Some(first) = matches.next() else {
            return Ok(overlay);
        };
        let connection = self.connect_read_only()?;
        let mut statement = connection.prepare(
            "SELECT bi.public_id FROM block_identities bi JOIN blocks b ON b.id = bi.block_id
             WHERE bi.block_id = ?1 AND b.document_id = ?2",
        )?;
        for (row, body, found) in std::iter::once(first).chain(matches) {
            let block: Option<i64> = statement
                .query_row(params![row, document.id], |row| row.get(0))
                .optional()?;
            let Some(block) = block else {
                continue;
            };
            if overlay.hits.len() == limit {
                overlay.truncated = true;
                break;
            }
            overlay.hits.push(SearchHit::at(
                document.public_id,
                block,
                body,
                found,
                query.len(),
            ));
        }
        Ok(overlay)
    }

    pub(crate) fn search_text(
        &self,
        query: &str,
        document: Option<i64>,
        limit: usize,
        live: Option<SearchOverlay>,
    ) -> Result<Option<(Vec<SearchHit>, bool)>, StoreError> {
        let mut connection = self.connect_read_only()?;
        let snapshot = connection.transaction()?;
        if let Some(document) = document {
            let exists: bool = snapshot.query_row(
                "SELECT EXISTS (SELECT 1 FROM document_identities WHERE id = ?1)",
                [document],
                |row| row.get(0),
            )?;
            if !exists {
                return Ok(None);
            }
        }
        let mut statement = snapshot.prepare(
            "SELECT di.id, bi.public_id, b.body, instr(CAST(b.body AS BLOB), CAST(?1 AS BLOB)) AS match_at
             FROM blocks b
             JOIN block_identities bi ON bi.block_id = b.id
             JOIN document_identities di ON di.document_id = b.document_id
             WHERE b.kind = 'text' AND (?2 IS NULL OR di.id = ?2)
               AND (?4 IS NULL OR di.id != ?4) AND match_at > 0
             ORDER BY di.id, b.position LIMIT ?3",
        )?;
        let live_document = live.as_ref().map(|live| live.document);
        let mut rows = statement.query(params![query, document, limit + 1, live_document])?;
        let mut hits = Vec::new();
        let mut insertion = None;
        let mut truncated = false;
        while let Some(row) = rows.next()? {
            if hits.len() == limit {
                truncated = true;
                break;
            }
            let document: i64 = row.get(0)?;
            if live_document.is_some_and(|active| document > active) {
                insertion.get_or_insert(hits.len());
            }
            let block: i64 = row.get(1)?;
            let body = row.get_ref(2)?.as_str().map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    2,
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            let found = row.get::<_, usize>(3)? - 1;
            hits.push(SearchHit::at(document, block, body, found, query.len()));
        }
        if let Some(live) = live {
            truncated |= live.truncated || hits.len() + live.hits.len() > limit;
            let insertion = insertion.unwrap_or(hits.len());
            let added = live.hits.len().min(limit - insertion);
            hits.truncate(limit - added);
            hits.splice(insertion..insertion, live.hits.into_iter().take(added));
        }
        Ok(Some((hits, truncated)))
    }

    pub(crate) fn read_whiteboard_changes(
        &self,
        document: i64,
        board: i64,
        cursor: Option<i64>,
    ) -> Result<Result<WatchBatch, WatchError>, StoreError> {
        whiteboard_watch::read(&mut self.connect_read_only()?, document, board, cursor)
    }

    pub(crate) fn read_workspace_journal(
        &self,
        request: whiteboard_watch::journal::JournalRequest,
    ) -> Result<DocumentResponse, StoreError> {
        request.read(&mut self.connect_read_only()?)
    }

    fn connect_read_only(&self) -> Result<Connection, StoreError> {
        Ok(Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )?)
    }

    #[cfg(test)]
    fn path(&self) -> &std::path::Path {
        &self.path
    }
}

fn migrate_legacy_database_file(data_dir: &Path) -> Result<PathBuf, StoreError> {
    let path = data_dir.join(DATABASE_FILENAME);
    let legacy_path = data_dir.join(LEGACY_DATABASE_FILENAME);

    if !path.exists() && legacy_path.exists() {
        let connection = Connection::open(&legacy_path)?;
        connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
        drop(connection);
        fs::rename(legacy_path, &path).map_err(StoreError::MigrateLegacyDatabase)?;
    }

    Ok(path)
}

fn migrate_legacy_block_table(connection: &Connection) -> Result<(), rusqlite::Error> {
    if !table_exists(connection, "blocks")? && table_exists(connection, "notes")? {
        connection.execute_batch(
            "
            ALTER TABLE notes RENAME TO blocks;
            DROP INDEX IF EXISTS notes_position;
            ",
        )?;
    }
    Ok(())
}

fn table_exists(connection: &Connection, table: &str) -> Result<bool, rusqlite::Error> {
    connection
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1",
            [table],
            |_| Ok(true),
        )
        .optional()
        .map(|exists| exists.unwrap_or(false))
}

fn migrate_block_language_columns(connection: &Connection) -> Result<(), rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(blocks)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;

    if !columns.iter().any(|column| column == "syntax") {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN syntax TEXT NOT NULL DEFAULT 'text'",
            [],
        )?;
    }
    if !columns
        .iter()
        .any(|column| column == "syntax_manually_selected")
    {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN syntax_manually_selected INTEGER NOT NULL DEFAULT 0",
            [],
        )?;
    }
    Ok(())
}

fn migrate_block_document_column(connection: &Connection) -> Result<(), rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(blocks)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !columns.iter().any(|column| column == "document_id") {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN document_id INTEGER NOT NULL DEFAULT 1",
            [],
        )?;
    }
    Ok(())
}

fn migrate_block_kind_column(connection: &Connection) -> Result<(), rusqlite::Error> {
    let mut statement = connection.prepare("PRAGMA table_info(blocks)")?;
    let columns = statement
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?;
    if !columns.iter().any(|column| column == "kind") {
        connection.execute(
            "ALTER TABLE blocks ADD COLUMN kind TEXT NOT NULL DEFAULT 'text'",
            [],
        )?;
    }
    Ok(())
}

fn migrate_legacy_keybinding_ids(connection: &Connection) -> Result<(), rusqlite::Error> {
    for (legacy_id, block_id) in [
        ("create_block", "create_block_after"),
        ("create_note", "create_block_after"),
        ("move_to_note_start", "move_to_block_start"),
        ("move_to_note_end", "move_to_block_end"),
    ] {
        connection.execute(
            "INSERT OR IGNORE INTO keybindings (action, keystroke, updated_at)
             SELECT ?2, keystroke, updated_at FROM keybindings WHERE action = ?1",
            params![legacy_id, block_id],
        )?;
        connection.execute("DELETE FROM keybindings WHERE action = ?1", [legacy_id])?;
    }
    Ok(())
}

fn persisted_block_body(block: &Block) -> Result<(Cow<'_, str>, Option<Scene>), StoreError> {
    if block.kind != BlockKind::Whiteboard {
        return Ok((Cow::Borrowed(&block.body), None));
    }

    let mut scene: Scene = serde_json::from_str(&block.body)?;
    let elements = std::mem::take(&mut scene.elements);
    let metadata = serde_json::to_string(&scene)?;
    scene.elements = elements;
    Ok((Cow::Owned(metadata), Some(scene)))
}

fn lookup_revert_receipt(
    connection: &Connection,
    request: &RevertRequest<'_>,
) -> Result<Option<DocumentResponse>, StoreError> {
    let Some(key) = request.key else {
        return Ok(None);
    };
    let stored = connection.query_row(
        "SELECT original_change, response_json FROM whiteboard_revert_receipts WHERE request_key = ?1",
        [key],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    Ok(match stored {
        Some((change, json)) if change == request.change => Some(DocumentResponse::new(
            DocumentResult::RevertedWhiteboard(RevertReply {
                revert: serde_json::from_str(&json)?,
            }),
        )),
        Some(_) => Some(DocumentResponse::error(
            "idempotency_mismatch",
            "the key belongs to a different change",
        )),
        None => None,
    })
}

fn load_whiteboard_candidate(
    connection: &Connection,
    row: i64,
    metadata: &str,
) -> Result<(Scene, Vec<Arc<Element>>), StoreError> {
    let mut scene: Scene = serde_json::from_str(metadata)?;
    let stored = read_scene_elements(connection, row, Arc::new)?;
    let before = if stored.is_empty() {
        std::mem::take(&mut scene.elements)
            .into_iter()
            .map(Arc::new)
            .collect()
    } else {
        stored
    };
    scene.elements = before
        .iter()
        .map(|element| element.as_ref().clone())
        .collect();
    Ok((scene, before))
}

fn persist_whiteboard_change(
    transaction: &Transaction<'_>,
    document_row: i64,
    scene: &mut Scene,
    change: &JournalChange,
    session: Option<&whiteboard_watch::JournalSession>,
) -> Result<(i64, Option<String>), StoreError> {
    let elements = std::mem::take(&mut scene.elements);
    let metadata = serde_json::to_string(&scene)?;
    scene.elements = elements;
    transaction.execute(
        "UPDATE blocks SET body = ?2, updated_at = unixepoch() WHERE id = ?1",
        params![change.row, metadata],
    )?;
    sync_whiteboard_elements(transaction, change.row, Some(scene), None)?;
    transaction.execute(
        "UPDATE documents SET updated_at = unixepoch() WHERE id = ?1",
        [document_row],
    )?;
    let revision = transaction.query_row(
        "SELECT revision FROM document_content_versions WHERE document_id = ?1",
        [document_row],
        |row| row.get(0),
    )?;
    let change = whiteboard_watch::record_changes(
        transaction,
        std::slice::from_ref(change),
        "agent",
        session,
    )?
    .map(whiteboard_watch::change_id);
    Ok((revision, change))
}

fn sync_whiteboard_elements(
    transaction: &Transaction<'_>,
    block_id: i64,
    scene: Option<&Scene>,
    cached_elements: Option<&[Arc<Element>]>,
) -> Result<Option<Vec<Arc<Element>>>, StoreError> {
    let Some(scene) = scene else {
        transaction.execute(
            "DELETE FROM whiteboard_elements WHERE block_id = ?1",
            [block_id],
        )?;
        return Ok(None);
    };
    crate::collaboration::assignments::refresh_anchors(transaction, block_id, scene)?;

    let mut existing_elements = if let Some(cached_elements) = cached_elements {
        cached_elements
            .iter()
            .enumerate()
            .map(|(position, element)| {
                (
                    element.id.to_string(),
                    (position as i64, None, Some(element.clone())),
                )
            })
            .collect::<HashMap<_, _>>()
    } else {
        let mut statement = transaction.prepare(
            "SELECT element_id, position, element_json
                 FROM whiteboard_elements
                 WHERE block_id = ?1",
        )?;
        statement
            .query_map([block_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    (row.get::<_, i64>(1)?, Some(row.get::<_, String>(2)?), None),
                ))
            })?
            .collect::<Result<HashMap<_, _>, _>>()?
    };
    let mut next_elements = Vec::with_capacity(scene.elements.len());
    for (position, element) in scene.elements.iter().enumerate() {
        let element_id = element.id.to_string();
        let position = position as i64;
        let existing = existing_elements.remove(&element_id);
        if let Some((existing_position, _, Some(existing_element))) = existing.as_ref()
            && *existing_position == position
            && existing_element.as_ref() == element
        {
            next_elements.push(existing_element.clone());
            continue;
        }
        let element_json = serde_json::to_string(element)?;
        if let Some((existing_position, Some(existing_json), _)) = existing.as_ref()
            && *existing_position == position
            && existing_json == &element_json
        {
            next_elements.push(Arc::new(element.clone()));
            continue;
        }
        transaction.execute(
            "INSERT INTO whiteboard_elements
                (block_id, element_id, position, element_json, updated_at)
             VALUES (?1, ?2, ?3, ?4, unixepoch())
             ON CONFLICT(block_id, element_id) DO UPDATE SET
                position = excluded.position,
                element_json = excluded.element_json,
                updated_at = unixepoch()
             WHERE whiteboard_elements.position != excluded.position
                OR whiteboard_elements.element_json != excluded.element_json",
            params![block_id, element_id, position, element_json],
        )?;
        next_elements.push(Arc::new(element.clone()));
    }
    for element_id in existing_elements.into_keys() {
        transaction.execute(
            "DELETE FROM whiteboard_elements
             WHERE block_id = ?1 AND element_id = ?2",
            params![block_id, element_id],
        )?;
    }
    Ok(Some(next_elements))
}

fn load_whiteboard_scene(
    connection: &Connection,
    block_id: i64,
    metadata: &str,
    cached_elements: Option<&[Arc<Element>]>,
) -> Result<(String, Vec<Arc<Element>>), StoreError> {
    let scene: Scene = serde_json::from_str(metadata)?;
    if let Some(cached_elements) = cached_elements {
        return Ok((
            serialize_scene_with_elements(&scene, cached_elements)?,
            cached_elements.to_vec(),
        ));
    }

    let elements = read_scene_elements(connection, block_id, Arc::new)?;
    if elements.is_empty() {
        return Ok((metadata.to_owned(), elements));
    }

    Ok((serialize_scene_with_elements(&scene, &elements)?, elements))
}

fn serialize_scene_with_elements(
    scene: &Scene,
    elements: &[Arc<Element>],
) -> Result<String, serde_json::Error> {
    serde_json::to_string(&PersistedSceneRef {
        camera: &scene.camera,
        next_element_id: scene.next_element_id,
        elements: elements.iter().map(Arc::as_ref).collect(),
    })
}

fn read_scene_elements<T>(
    connection: &Connection,
    block_id: i64,
    map: impl Fn(Element) -> T,
) -> Result<Vec<T>, StoreError> {
    let mut statement = connection.prepare(
        "SELECT element_json FROM whiteboard_elements WHERE block_id = ?1 ORDER BY position",
    )?;
    statement
        .query_map([block_id], |row| row.get::<_, String>(0))?
        .map(|element_json| Ok(map(serde_json::from_str(&element_json?)?)))
        .collect()
}

fn insert_block(
    transaction: &Transaction<'_>,
    document_id: i64,
    position: usize,
    block: &Block,
    whiteboard_elements: &WhiteboardBlockCache,
    pending_whiteboard_elements: &mut PendingWhiteboards,
) -> Result<i64, StoreError> {
    let (body, whiteboard_scene) = persisted_block_body(block)?;
    transaction.execute(
        "INSERT INTO blocks
            (id, document_id, position, kind, body, syntax, syntax_manually_selected, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, unixepoch())",
        params![
            block.id,
            document_id,
            position as i64,
            block.kind.storage_key(),
            body.as_ref(),
            block.syntax,
            block.syntax_manually_selected
        ],
    )?;

    let block_id = block.id.unwrap_or_else(|| transaction.last_insert_rowid());
    let elements = sync_whiteboard_elements(
        transaction,
        block_id,
        whiteboard_scene.as_ref(),
        whiteboard_elements.get(&block_id).map(Vec::as_slice),
    )?;
    pending_whiteboard_elements.track(block_id, &[], elements)?;
    Ok(block_id)
}

fn replace_blocks(
    transaction: &Transaction<'_>,
    document_id: i64,
    blocks: &mut [Block],
    existing_positions: &BTreeMap<i64, i64>,
    whiteboard_elements: &WhiteboardBlockCache,
    pending_whiteboard_elements: &mut PendingWhiteboards,
) -> Result<(), StoreError> {
    let mut retained_ids = BTreeSet::new();
    for block in blocks.iter_mut() {
        if !block
            .id
            .is_some_and(|id| existing_positions.contains_key(&id) && retained_ids.insert(id))
        {
            block.id = None;
        }
    }

    transaction.execute("DELETE FROM blocks WHERE document_id = ?1", [document_id])?;
    for block_id in existing_positions.keys() {
        if !retained_ids.contains(block_id) {
            transaction.execute(
                "DELETE FROM block_identities WHERE block_id = ?1",
                [block_id],
            )?;
        }
        pending_whiteboard_elements.cache.insert(*block_id, None);
    }
    // Reinsert retained rows before generating new row IDs, so SQLite cannot
    // assign an ID that belongs to a retained Block later in the snapshot.
    for (position, block) in blocks
        .iter_mut()
        .enumerate()
        .filter(|(_, block)| block.id.is_some())
    {
        block.id = Some(insert_block(
            transaction,
            document_id,
            position,
            block,
            whiteboard_elements,
            pending_whiteboard_elements,
        )?);
    }
    for (position, block) in blocks
        .iter_mut()
        .enumerate()
        .filter(|(_, block)| block.id.is_none())
    {
        block.id = Some(insert_block(
            transaction,
            document_id,
            position,
            block,
            whiteboard_elements,
            pending_whiteboard_elements,
        )?);
    }
    Ok(())
}

fn should_bulk_save(blocks: &[Block], changed_block_count: usize, positions_changed: bool) -> bool {
    if blocks
        .iter()
        .any(|block| block.kind == BlockKind::Whiteboard)
    {
        return false;
    }
    let effective_changes = if positions_changed {
        blocks.len()
    } else {
        changed_block_count.min(blocks.len())
    };
    if effective_changes.saturating_mul(2) <= blocks.len() {
        return false;
    }

    let mut document_bytes = 0_usize;
    for block in blocks {
        document_bytes = document_bytes.saturating_add(block.body.len());
        if document_bytes > BULK_SAVE_MAX_BYTES {
            return false;
        }
    }
    true
}

fn update_block(
    transaction: &Transaction<'_>,
    document_id: i64,
    position: usize,
    block: &Block,
    whiteboard_elements: &WhiteboardBlockCache,
    pending_whiteboard_elements: &mut PendingWhiteboards,
) -> Result<(), StoreError> {
    let (body, whiteboard_scene) = persisted_block_body(block)?;
    let previous = match (block.id, &whiteboard_scene) {
        (Some(row), Some(_)) => prior_whiteboard_elements(
            transaction,
            row,
            whiteboard_elements.get(&row).map(Vec::as_slice),
        )?,
        _ => Cow::Borrowed(&[][..]),
    };
    transaction.execute(
        "UPDATE blocks
         SET position = ?3,
             kind = ?4,
             body = ?5,
             syntax = ?6,
             syntax_manually_selected = ?7,
             updated_at = unixepoch()
         WHERE id = ?1
           AND document_id = ?2
           AND (
               position != ?3
               OR kind != ?4
               OR body != ?5
               OR syntax != ?6
               OR syntax_manually_selected != ?7
           )",
        params![
            block.id,
            document_id,
            position as i64,
            block.kind.storage_key(),
            body.as_ref(),
            block.syntax,
            block.syntax_manually_selected
        ],
    )?;
    let Some(block_id) = block.id else {
        return Ok(());
    };
    let elements = sync_whiteboard_elements(
        transaction,
        block_id,
        whiteboard_scene.as_ref(),
        whiteboard_elements.get(&block_id).map(Vec::as_slice),
    )?;
    pending_whiteboard_elements.track(block_id, &previous, elements)?;
    Ok(())
}

fn prior_whiteboard_elements<'a>(
    transaction: &Transaction<'_>,
    row: i64,
    cached: Option<&'a [Arc<Element>]>,
) -> Result<Cow<'a, [Arc<Element>]>, StoreError> {
    let split = match cached {
        Some(elements) => Cow::Borrowed(elements),
        None => Cow::Owned(read_scene_elements(transaction, row, Arc::new)?),
    };
    if !split.is_empty() {
        return Ok(split);
    }
    // A legacy board still has inline elements. Moving them to the split
    // storage table must not look like a GUI edit.
    let legacy: Option<String> = transaction
        .query_row(
            "SELECT CASE WHEN json_valid(body) THEN
            CASE WHEN json_array_length(body, '$.elements') > 0 THEN body END
         END FROM blocks WHERE id = ?1 AND kind = 'whiteboard'",
            [row],
            |entry| entry.get(0),
        )
        .optional()?
        .flatten();
    match legacy {
        Some(body) => Ok(Cow::Owned(
            serde_json::from_str::<Scene>(&body)?
                .elements
                .into_iter()
                .map(Arc::new)
                .collect(),
        )),
        None => Ok(split),
    }
}

fn set_active_tab(transaction: &Transaction<'_>, document_id: i64) -> Result<(), StoreError> {
    let (position, active) = transaction.query_row(
        "SELECT tab_position, active FROM documents WHERE id = ?1",
        [document_id],
        |row| Ok((row.get::<_, Option<i64>>(0)?, row.get::<_, bool>(1)?)),
    )?;
    if position.is_some() && active {
        return Ok(());
    }
    let tab_position = match position {
        Some(position) => position,
        None => next_tab_position(transaction)?,
    };
    transaction.execute("UPDATE documents SET active = 0 WHERE active = 1", [])?;
    transaction.execute(
        "UPDATE documents SET active = 1, tab_position = ?2, updated_at = unixepoch() WHERE id = ?1",
        params![document_id, tab_position],
    )?;
    Ok(())
}

fn remove_document(transaction: &Transaction<'_>, document_id: i64) -> Result<(), StoreError> {
    transaction.execute(
        "DELETE FROM block_identities WHERE block_id IN (SELECT id FROM blocks WHERE document_id = ?1)",
        [document_id],
    )?;
    transaction.execute("DELETE FROM blocks WHERE document_id = ?1", [document_id])?;
    transaction.execute("DELETE FROM documents WHERE id = ?1", [document_id])?;
    Ok(())
}

fn close_tab(transaction: &Transaction<'_>, document_id: i64) -> Result<Option<i64>, StoreError> {
    let active: bool = transaction.query_row(
        "SELECT active FROM documents WHERE id = ?1",
        [document_id],
        |row| row.get(0),
    )?;
    transaction.execute(
        "UPDATE documents SET active = 0, tab_position = NULL, updated_at = unixepoch()
         WHERE id = ?1 AND (tab_position IS NOT NULL OR active = 1)",
        [document_id],
    )?;
    if !active {
        return Ok(None);
    }
    let next = transaction.query_row(
        "SELECT id FROM documents WHERE tab_position IS NOT NULL ORDER BY tab_position, id LIMIT 1",
        [],
        |row| row.get::<_, i64>(0),
    ).optional()?;
    let next = if let Some(next) = next {
        transaction.execute("UPDATE documents SET active = 1 WHERE id = ?1", [next])?;
        next
    } else {
        let title = next_untitled_title(transaction)?;
        insert_document(transaction, title, Some(0), true)?.id
    };
    Ok(Some(next))
}

fn lookup_block_structure_receipt(
    connection: &Connection,
    key: &str,
    fingerprint: &[u8; 32],
) -> Result<Option<DocumentResponse>, StoreError> {
    let found = connection.query_row(
        "SELECT fingerprint = ?2, response_json FROM block_structure_receipts WHERE request_key = ?1",
        params![key, &fingerprint[..]],
        |row| Ok((row.get::<_, bool>(0)?, row.get::<_, String>(1)?)),
    ).optional()?;
    Ok(match found {
        Some((true, response)) => Some(serde_json::from_str(&response)?),
        Some((false, _)) => Some(DocumentResponse::error(
            "idempotency_mismatch",
            "the key belongs to a different Block structure mutation",
        )),
        None => None,
    })
}

fn lookup_text_update_receipt(
    connection: &Connection,
    request: &TextBlockUpdate<'_>,
) -> TextBlockResult<Option<i64>> {
    let receipt = connection.query_row(
        "SELECT committed_revision, document_id = ?2 AND block_id = ?3 AND expected_revision = ?4, body_digest
         FROM text_block_update_receipts WHERE request_key = ?1",
        params![request.key, request.document, request.block, request.expected_revision],
        |row| Ok((row.get(0)?, row.get::<_, bool>(1)?, row.get::<_, Vec<u8>>(2)?)),
    ).optional()?;
    Ok(match receipt {
        None => Ok(None),
        Some((revision, true, digest))
            if digest == Sha256::digest(request.body.as_bytes()).as_slice() =>
        {
            Ok(Some(revision))
        }
        Some(_) => Err(TextBlockError::IdempotencyMismatch),
    })
}

fn insert_document(
    transaction: &Transaction<'_>,
    title: String,
    tab_position: Option<i64>,
    active: bool,
) -> Result<Document, rusqlite::Error> {
    transaction.execute(
        "INSERT INTO documents (title, tab_position, active, updated_at)
         VALUES (?1, ?2, ?3, unixepoch())",
        params![title, tab_position, active],
    )?;
    let id = transaction.last_insert_rowid();
    let public_id = transaction.query_row(
        "SELECT id FROM document_identities WHERE document_id = ?1",
        [id],
        |row| row.get(0),
    )?;
    Ok(Document {
        id,
        public_id,
        title,
        tab_position,
        active,
    })
}

fn next_tab_position(transaction: &Transaction<'_>) -> Result<i64, rusqlite::Error> {
    transaction.query_row(
        "SELECT COALESCE(MAX(tab_position), -1) + 1 FROM documents",
        [],
        |row| row.get(0),
    )
}

fn next_untitled_title(transaction: &Transaction<'_>) -> Result<String, rusqlite::Error> {
    let mut candidate = "Untitled".to_owned();
    let mut suffix = 2;
    loop {
        let exists = transaction
            .query_row(
                "SELECT 1 FROM documents WHERE title = ?1 LIMIT 1",
                [&candidate],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if !exists {
            return Ok(candidate);
        }
        candidate = format!("Untitled {suffix}");
        suffix += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_store() -> Store {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-store-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        Store::open(path).unwrap_or_else(|error| panic!("temporary store should open: {error}"))
    }

    #[test]
    fn upgrading_block_deletion_receipts_preserves_content_preferences_and_empty_editor_saves()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("blocks.sqlite3");
        let store = Store::open(&path)?;
        store.set_preference("spellcheck", Some("false"))?;
        store.save(vec![Block {
            body: "persisted τ".to_owned(),
            ..Block::empty_text()
        }])?;
        let document = store.load_documents()?[0].public_id;
        let catalog = store
            .block_catalog(document)?
            .ok_or_else(|| anyhow::anyhow!("fixture catalog"))?;
        let block = crate::workspace::parse_id(&catalog.blocks[0].id, "blk_")
            .ok_or_else(|| anyhow::anyhow!("fixture Block ID"))?;
        let revision = crate::workspace::parse_revision(&catalog.revision, document)
            .ok_or_else(|| anyhow::anyhow!("fixture revision"))?;
        store
            .connect()?
            .execute_batch("DROP TABLE block_structure_receipts")?;
        drop(store);
        let store = Store::open(&path)?;
        assert_eq!(
            store
                .get_text_block(document, block)?
                .map(|snapshot| snapshot.body)
                .as_deref(),
            Some("persisted τ")
        );
        assert_eq!(
            store
                .load_preferences()?
                .get("spellcheck")
                .map(String::as_str),
            Some("false")
        );
        let (receipt, row) =
            store.delete_block(document, block, revision, "delete-after-upgrade", &[2; 32])?;
        assert!(row.is_some());
        let saved = store.save(vec![Block::empty_text()])?;
        assert_eq!(saved, vec![Block::empty_text()]);
        drop(store);
        let reopened = Store::open(&path)?;
        let catalog = reopened
            .block_catalog(document)?
            .ok_or_else(|| anyhow::anyhow!("reopened catalog"))?;
        assert!(catalog.blocks.is_empty());
        let replay = reopened
            .block_structure_receipt("delete-after-upgrade", &[2; 32])?
            .ok_or_else(|| anyhow::anyhow!("receipt missing after migration"))?;
        assert_eq!(
            serde_json::to_value(replay)?,
            serde_json::to_value(receipt)?
        );
        Ok(())
    }

    #[test]
    fn retained_block_references_survive_bulk_saves_without_recycling_deleted_references()
    -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        let first = Block {
            body: "one".to_owned(),
            ..Block::empty_text()
        };
        let last = Block {
            body: "two".to_owned(),
            ..Block::empty_text()
        };
        let mut saved = store.save(vec![first, last])?;
        let public_id = |block: &Block| -> Result<i64, StoreError> {
            Ok(store.connect()?.query_row(
                "SELECT public_id FROM block_identities WHERE block_id = ?1",
                [block.id],
                |row| row.get(0),
            )?)
        };
        let retained = public_id(&saved[0])?;
        let removed = public_id(&saved[1])?;
        saved.pop();
        saved[0].body = "edited".to_owned();
        let saved = store.save(saved)?;
        let mut next = vec![Block {
            body: "new".to_owned(),
            ..Block::empty_text()
        }];
        next.extend(saved);
        let next = store.save(next)?;
        assert_eq!(
            store
                .get_text_block(1, retained)?
                .map(|snapshot| snapshot.body)
                .as_deref(),
            Some("edited")
        );
        assert!(store.get_text_block(1, removed)?.is_none());
        assert_ne!(public_id(&next[0])?, removed);
        Ok(())
    }

    #[test]
    fn queued_save_cannot_overwrite_a_cli_block_in_a_recently_closed_document() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        let queued = store.reserve_save();
        store.save(vec![Block {
            body: "final GUI text".to_owned(),
            ..Block::empty_text()
        }])?;
        store.close_document(1)?;
        let created = store
            .create_closed_block(1, "insert", ClosedBlockInput::Text("from CLI"))?
            .map_err(|_| anyhow::anyhow!("closed document rejected the Block"))?;
        store.save_snapshot(1, vec![Block::empty_text()], 1, queued, &[])?;
        assert_eq!(
            store
                .get_text_block(1, created)?
                .map(|snapshot| snapshot.body)
                .as_deref(),
            Some("from CLI")
        );
        assert_eq!(store.load_document(1)?[0].body, "final GUI text");
        Ok(())
    }

    #[test]
    fn retry_after_document_deletion_does_not_keep_a_copy_of_its_text() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        let DocumentCreation::New(document) = store.create_document_for_cli("doc-fixture", None)?
        else {
            anyhow::bail!("new key should create a closed document");
        };
        let body = "private content";
        let created = store
            .create_closed_block(
                document.public_id,
                "text-fixture",
                ClosedBlockInput::Text(body),
            )?
            .map_err(|_| anyhow::anyhow!("text creation failed"))?;
        store.delete_document(document.id)?;
        assert!(store.get_text_block(document.public_id, created)?.is_none());
        let replay = store
            .create_closed_block(
                document.public_id,
                "text-fixture",
                ClosedBlockInput::Text(body),
            )?
            .map_err(|_| anyhow::anyhow!("creation receipt was lost on delete"))?;
        assert_eq!(replay, created);
        let digest: Vec<u8> = store.connect()?.query_row(
            "SELECT body_digest FROM text_block_creation_receipts WHERE request_key = 'text-fixture'",
            [], |row| row.get(0),
        )?;
        assert_eq!(digest.len(), 32);
        Ok(())
    }

    #[test]
    fn search_merges_current_text_without_returning_a_superseded_disk_match() -> anyhow::Result<()>
    {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        store.save(vec![Block {
            body: "needle in earlier tab".to_owned(),
            ..Block::empty_text()
        }])?;
        let active = store.create_document()?;
        let mut live_blocks = store.save(vec![Block {
            body: "needle in obsolete text".to_owned(),
            ..Block::empty_text()
        }])?;
        live_blocks[0].body = "needle in unsaved text".to_owned();
        let DocumentCreation::New(last) = store.create_document_for_cli("later", None)? else {
            anyhow::bail!("expected a new closed document");
        };
        anyhow::ensure!(
            store
                .create_closed_block(
                    last.public_id,
                    "later-body",
                    ClosedBlockInput::Text("needle in later tab")
                )?
                .is_ok()
        );

        let live = store.search_live_text("needle", &active, &live_blocks, 2)?;
        let (matches, truncated) = store
            .search_text("needle", None, 2, Some(live))?
            .ok_or_else(|| {
                anyhow::anyhow!("unscoped search should never have an unknown document")
            })?;
        assert_eq!(
            matches
                .iter()
                .map(|hit| hit.snippet.as_str())
                .collect::<Vec<_>>(),
            ["needle in earlier tab", "needle in unsaved text"]
        );
        assert!(truncated);

        let live = store.search_live_text("obsolete", &active, &live_blocks, 2)?;
        let (matches, _) = store
            .search_text("obsolete", None, 2, Some(live))?
            .ok_or_else(|| {
                anyhow::anyhow!("unscoped search should never have an unknown document")
            })?;
        assert!(matches.is_empty());
        Ok(())
    }

    #[test]
    fn load_should_return_one_empty_block_for_new_database() {
        let store = temporary_store();

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            vec![Block {
                id: None,
                kind: BlockKind::Text,
                body: String::new(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn new_database_should_create_one_open_active_document() {
        let store = temporary_store();
        let documents = store
            .load_documents()
            .unwrap_or_else(|error| panic!("documents should load: {error}"));

        assert_eq!(
            documents,
            vec![Document {
                id: 1,
                public_id: 1,
                title: "Scratchpad".to_owned(),
                tab_position: Some(0),
                active: true,
            }]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn blocks_should_be_isolated_between_documents() {
        let store = temporary_store();
        let first = store
            .load_documents()
            .unwrap_or_else(|error| panic!("documents should load: {error}"))[0]
            .id;
        let second = store
            .create_document()
            .unwrap_or_else(|error| panic!("document should be created: {error}"));
        let first_blocks = vec![Block {
            id: None,
            kind: BlockKind::Text,
            body: "first document".to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }];
        let second_blocks = vec![Block {
            id: None,
            kind: BlockKind::Text,
            body: "second document".to_owned(),
            syntax: "markdown".to_owned(),
            syntax_manually_selected: true,
        }];

        let first_changed_block_count = first_blocks.len();
        store
            .save_document(first, first_blocks, first_changed_block_count, &[])
            .unwrap_or_else(|error| panic!("first document should save: {error}"));
        let second_changed_block_count = second_blocks.len();
        store
            .save_document(second.id, second_blocks, second_changed_block_count, &[])
            .unwrap_or_else(|error| panic!("second document should save: {error}"));

        assert_eq!(
            store
                .load_document(first)
                .unwrap_or_else(|error| panic!("first document should load: {error}"))[0]
                .body,
            "first document"
        );
        assert_eq!(
            store
                .load_document(second.id)
                .unwrap_or_else(|error| panic!("second document should load: {error}"))[0]
                .body,
            "second document"
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn unreadable_whiteboard_rolls_back_live_tab_changes() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let store = Store::open(directory.path().join("blocks.sqlite3"))?;
        let DocumentCreation::New(corrupt) =
            store.create_document_for_cli("corrupt-fixture", None)?
        else {
            anyhow::bail!("new key should create a closed document");
        };
        store.connect()?.execute(
            "INSERT INTO blocks (document_id, position, kind, body) VALUES (?1, 0, 'whiteboard', 'invalid_json')",
            [corrupt.id],
        )?;
        let closed = store.load_documents()?;
        assert!(matches!(
            store.transition_live_tab(TabTransition::Open(corrupt.id)),
            Err(StoreError::WhiteboardScene(_))
        ));
        assert_eq!(store.load_documents()?, closed);

        store.activate_document(corrupt.id)?;
        store.activate_document(1)?;
        let open = store.load_documents()?;
        assert!(matches!(
            store.transition_live_tab(TabTransition::Close(1)),
            Err(StoreError::WhiteboardScene(_))
        ));
        assert_eq!(store.load_documents()?, open);
        Ok(())
    }

    #[test]
    fn document_lifecycle_should_persist_open_title_and_delete_state() {
        let store = temporary_store();
        let document = store
            .create_document()
            .unwrap_or_else(|error| panic!("document should be created: {error}"));
        store
            .rename_document(document.id, "Ideas")
            .unwrap_or_else(|error| panic!("document should rename: {error}"));
        store
            .close_document(document.id)
            .unwrap_or_else(|error| panic!("document should close: {error}"));
        let closed = store
            .load_documents()
            .unwrap_or_else(|error| panic!("documents should load: {error}"))
            .into_iter()
            .find(|candidate| candidate.id == document.id)
            .unwrap_or_else(|| panic!("closed document should remain stored"));
        assert_eq!(closed.title, "Ideas");
        assert!(!closed.is_open());

        store
            .activate_document(document.id)
            .unwrap_or_else(|error| panic!("document should reopen: {error}"));
        let reopened = store
            .load_documents()
            .unwrap_or_else(|error| panic!("documents should load: {error}"))
            .into_iter()
            .find(|candidate| candidate.id == document.id)
            .unwrap_or_else(|| panic!("reopened document should remain stored"));
        assert!(reopened.is_open());
        assert!(reopened.active);

        store
            .delete_document(document.id)
            .unwrap_or_else(|error| panic!("document should delete: {error}"));
        assert!(
            store
                .load_documents()
                .unwrap_or_else(|error| panic!("documents should load: {error}"))
                .into_iter()
                .all(|candidate| candidate.id != document.id)
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_replace_blocks_in_display_order() {
        let store = temporary_store();
        let blocks = vec![
            Block {
                id: None,
                kind: BlockKind::Text,
                body: "second".to_owned(),
                syntax: "rust".to_owned(),
                syntax_manually_selected: true,
            },
            Block {
                id: None,
                kind: BlockKind::Text,
                body: "first".to_owned(),
                syntax: "markdown".to_owned(),
                syntax_manually_selected: false,
            },
        ];
        store
            .save(blocks)
            .unwrap_or_else(|error| panic!("save failed: {error}"));

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}"))
                .into_iter()
                .map(|block| (block.body, block.syntax, block.syntax_manually_selected))
                .collect::<Vec<_>>(),
            vec![
                ("second".to_owned(), "rust".to_owned(), true),
                ("first".to_owned(), "markdown".to_owned(), false),
            ]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_preserve_ids_when_updating_existing_blocks() {
        let store = temporary_store();
        let document_id = store
            .active_document_id()
            .unwrap_or_else(|error| panic!("active Document should load: {error}"));
        let blocks = vec![
            Block {
                id: None,
                kind: BlockKind::Text,
                body: "alpha".to_owned(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            },
            Block {
                id: None,
                kind: BlockKind::Text,
                body: "beta".to_owned(),
                syntax: "rust".to_owned(),
                syntax_manually_selected: true,
            },
        ];
        let mut saved = store
            .save(blocks)
            .unwrap_or_else(|error| panic!("initial save failed: {error}"));
        let original_ids = saved.iter().map(|block| block.id).collect::<Vec<_>>();
        saved[0].body = "updated alpha".to_owned();

        let updated = store
            .save_document(document_id, saved, 1, &[])
            .unwrap_or_else(|error| panic!("update failed: {error}"));

        assert_eq!(
            updated.iter().map(|block| block.id).collect::<Vec<_>>(),
            original_ids
        );
        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            updated
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_recover_when_committed_ids_were_not_applied() {
        let store = temporary_store();
        let blocks = vec![Block {
            id: None,
            kind: BlockKind::Text,
            body: "edited while saving".to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }];
        let _discarded = store
            .save(blocks.clone())
            .unwrap_or_else(|error| panic!("interrupted save setup failed: {error}"));

        let recovered = store
            .save(blocks)
            .unwrap_or_else(|error| panic!("recovery save failed: {error}"));

        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            recovered
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_round_trip_whiteboard_blocks() -> anyhow::Result<()> {
        let store = temporary_store();
        let blocks = vec![Block {
            id: None,
            kind: BlockKind::Whiteboard,
            body: r#"{"camera":{"x":4.0,"y":8.0,"zoom":1.5},"elements":[],"next_element_id":18}"#
                .to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }];

        let saved = store.save(blocks)?;
        let loaded = store.load()?;
        let scene: Scene = serde_json::from_str(&loaded[0].body)?;
        assert_eq!(loaded[0].id, saved[0].id);
        assert_eq!(loaded[0].kind, BlockKind::Whiteboard);
        assert_eq!(scene.camera.x, 4.0);
        assert_eq!(scene.camera.y, 8.0);
        assert_eq!(scene.camera.zoom, 1.5);
        assert!(scene.elements.is_empty());
        assert_eq!(scene.next_element_id, 18);
        let _ = fs::remove_file(store.path());
        Ok(())
    }

    fn whiteboard_with_two_elements(first_x: f32) -> String {
        format!(
            r#"{{"elements":[
                {{"id":1,"kind":{{"rect":{{"x":{first_x},"y":0.0,"w":10.0,"h":10.0,"width":1.0}}}}}},
                {{"id":2,"kind":{{"rect":{{"x":20.0,"y":0.0,"w":10.0,"h":10.0,"width":1.0}}}}}}
            ]}}"#
        )
    }

    #[test]
    fn automatic_text_replacement_rejects_an_unrecordable_inverse() -> anyhow::Result<()> {
        use crate::collaboration::Region;
        use crate::whiteboard_apply::{ApplyRequest, ScopeFence};
        let home = tempfile::tempdir()?;
        let store = Store::open(home.path().join("inverse-cap.sqlite3"))?;
        let body = serde_json::to_string(&serde_json::json!({
            "elements":[{"id":0,"kind":{"text":{"x":10.,"y":10.,"size":1.,"content":"\"".repeat(550_000)}}}]
        }))?;
        store.save(vec![Block {
            kind: BlockKind::Whiteboard,
            body,
            ..Block::empty_text()
        }])?;
        let snapshot = store
            .get_whiteboard(1, 1)?
            .ok_or_else(|| anyhow::anyhow!("missing board"))?;
        let request: ApplyRequest = serde_json::from_value(serde_json::json!({
            "document":"doc_1","board":"blk_1","revision":format_revision(1,snapshot.revision),
            "key":"must-remain-reversible","patch":{"version":1,"ops":[{"op":"update","id":"el_0","changes":{"text":"Replacement"}}]}
        }))?;
        let mut guarded = request.prepare().map_err(anyhow::Error::msg)?;
        guarded.scope = Some(ScopeFence {
            region: Region([0., 0., 1_000_000., 100.]),
            deadline: std::time::Instant::now() + Duration::from_secs(10),
            font: gpui_whiteboard::Font::default(),
            attribution: None,
            text_only: true,
        });
        let (response, _) = store.try_apply_whiteboard(guarded)?;
        let DocumentResult::Error(failure) = response.result else {
            anyhow::bail!("text edit unexpectedly committed");
        };
        assert_eq!(failure.error.code, "not_revertible");
        let after = store
            .get_whiteboard(1, 1)?
            .ok_or_else(|| anyhow::anyhow!("missing board"))?;
        assert_eq!(after.revision, snapshot.revision);
        assert_eq!(after.scene.elements, snapshot.scene.elements);
        Ok(())
    }

    #[test]
    fn watch_replays_only_committed_element_changes_for_one_board() -> anyhow::Result<()> {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("watch.sqlite3"))?;
        let board = |first_x| Block {
            id: None,
            kind: BlockKind::Whiteboard,
            body: whiteboard_with_two_elements(first_x),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        };
        let mut blocks = store.save(vec![board(0.), board(60.)])?;
        let read = |board, cursor| {
            store
                .read_whiteboard_changes(1, board, cursor)?
                .map_err(|_| anyhow::anyhow!("expected a valid scoped cursor"))
        };
        let sequence = |cursor: &str| -> anyhow::Result<i64> {
            Ok(cursor
                .rsplit('_')
                .next()
                .ok_or_else(|| anyhow::anyhow!("missing cursor sequence"))?
                .parse()?)
        };
        let baseline = read(1, None)?;
        assert!(baseline.changes.is_empty());
        let snapshot = store
            .get_whiteboard(1, 1)?
            .ok_or_else(|| anyhow::anyhow!("expected saved Whiteboard"))?;
        assert_eq!(snapshot.watch_cursor, baseline.cursor);
        let saved_sequence = sequence(&snapshot.watch_cursor)?;

        let mut first: Scene = serde_json::from_str(&blocks[0].body)?;
        first.camera.x += 70.;
        blocks[0].body = first.to_json();
        blocks[1].body = whiteboard_with_two_elements(62.);
        let mut blocks = store.save(blocks)?;
        assert!(read(1, Some(saved_sequence))?.changes.is_empty());

        blocks[0].body = whiteboard_with_two_elements(12.);
        let mut blocks = store.save(blocks)?;
        let resumed = read(1, Some(saved_sequence))?;
        let changes = serde_json::to_value(&resumed.changes)?;
        assert_eq!(changes.as_array().map(Vec::len), Some(1));
        assert_eq!(changes[0]["origin"], "human");
        assert_eq!(changes[0]["board"], "blk_1");
        assert_eq!(changes[0]["revision"], resumed.revision);
        let delta = &changes[0]["affected"]["elements"];
        assert_eq!(delta.as_array().map(Vec::len), Some(1));
        assert_eq!(delta[0]["element"], "el_1");
        assert_eq!(delta[0]["before"][0], 0.0);
        assert_eq!(delta[0]["after"][0], 12.0);
        assert!(
            read(1, Some(sequence(&resumed.cursor)?))?
                .changes
                .is_empty()
        );
        blocks.remove(0);
        store.save(blocks)?;
        let connection = store.connect_read_only()?;
        let old_records: i64 = connection.query_row(
            "SELECT count(*) FROM whiteboard_change_log WHERE board = 1",
            [],
            |row| row.get(0),
        )?;
        assert_eq!(old_records, 0);
        assert_eq!(
            sequence(&read(2, None)?.cursor)?,
            sequence(&resumed.cursor)?
        );
        Ok(())
    }

    #[test]
    fn camera_save_after_outbound_transfer_keeps_the_committed_revision() -> anyhow::Result<()> {
        use crate::{
            block_structure::DocumentGuard,
            workspace::{parse_id, parse_revision},
        };
        let path = tempfile::tempdir()?;
        let store = Store::open(path.path().join("camera.sqlite3"))?;
        let source = store.load_documents()?.remove(0);
        let destination = store.create_document()?;
        let board = Block {
            kind: BlockKind::Whiteboard,
            body: whiteboard_with_two_elements(40.),
            ..Block::empty_text()
        };
        store.save_document(
            source.id,
            vec![
                Block {
                    body: "Move me".into(),
                    ..Block::empty_text()
                },
                board,
            ],
            2,
            &[],
        )?;
        let catalog = |document| -> anyhow::Result<BlockCatalog> {
            store
                .block_catalog(document)?
                .ok_or_else(|| anyhow::anyhow!("missing document"))
        };
        let guard = |document| -> anyhow::Result<DocumentGuard> {
            let expected = parse_revision(&catalog(document)?.revision, document)
                .ok_or_else(|| anyhow::anyhow!("missing document revision"))?;
            Ok(DocumentGuard { document, expected })
        };
        let block = parse_id(&catalog(source.public_id)?.blocks[0].id, "blk_")
            .ok_or_else(|| anyhow::anyhow!("missing Block ID"))?;
        let (result, _) = store.transfer_block(
            Transfer {
                source: guard(source.public_id)?,
                destination: guard(destination.public_id)?,
                block,
                key: "move-text",
                relative_to: None,
            },
            None,
        )?;
        let DocumentResult::BlockTransferred(receipt) = result.result else {
            anyhow::bail!("transfer failed");
        };
        let mut blocks = store.load_document(source.id)?;
        let mut scene: Scene = serde_json::from_str(&blocks[0].body)?;
        scene.camera.x += 70.;
        blocks[0].body = scene.to_json();
        store.save_document(source.id, blocks, 1, &[])?;
        assert_eq!(catalog(source.public_id)?.revision, receipt.source_revision);
        Ok(())
    }

    #[test]
    fn headless_watch_needs_an_explicit_upgrade_for_a_pre_journal_workspace() -> anyhow::Result<()>
    {
        let dir = tempfile::tempdir()?;
        let store = Store::open(dir.path().join("watch.sqlite3"))?;
        store.connect()?.execute_batch(
            "DROP TRIGGER purge_whiteboard_change_log;
             DROP TABLE whiteboard_change_log;
             DROP TABLE whiteboard_change_floor;",
        )?;
        assert!(matches!(
            store.read_whiteboard_changes(1, 1, Some(0))?,
            Err(WatchError::NeedsUpgrade)
        ));
        Ok(())
    }

    #[test]
    fn whiteboard_save_should_update_only_changed_elements() {
        let store = temporary_store();
        let document_id = store
            .active_document_id()
            .unwrap_or_else(|error| panic!("active Document should load: {error}"));
        let saved = store
            .save(vec![Block {
                id: None,
                kind: BlockKind::Whiteboard,
                body: whiteboard_with_two_elements(0.0),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }])
            .unwrap_or_else(|error| panic!("initial Whiteboard should save: {error}"));
        let connection = store
            .connect()
            .unwrap_or_else(|error| panic!("audit connection should open: {error}"));
        connection
            .execute_batch(
                "
                CREATE TABLE whiteboard_update_audit (count INTEGER NOT NULL);
                INSERT INTO whiteboard_update_audit VALUES (0);
                CREATE TRIGGER whiteboard_element_updated
                AFTER UPDATE ON whiteboard_elements
                BEGIN
                    UPDATE whiteboard_update_audit SET count = count + 1;
                END;
                ",
            )
            .unwrap_or_else(|error| panic!("audit trigger should install: {error}"));
        drop(connection);

        let mut updated = saved;
        updated[0].body = whiteboard_with_two_elements(1.0);
        store
            .save_document(document_id, updated, 1, &[])
            .unwrap_or_else(|error| panic!("updated Whiteboard should save: {error}"));

        let connection = store
            .connect()
            .unwrap_or_else(|error| panic!("verification connection should open: {error}"));
        let first_x = connection
            .query_row(
                "SELECT json_extract(element_json, '$.kind.rect.x')
                 FROM whiteboard_elements
                 WHERE element_id = '1'",
                [],
                |row| row.get::<_, f32>(0),
            )
            .unwrap_or_else(|error| panic!("updated element should load: {error}"));
        let update_count = connection
            .query_row("SELECT count FROM whiteboard_update_audit", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap_or_else(|error| panic!("element update count should load: {error}"));
        assert_eq!((first_x, update_count), (1.0, 1));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn legacy_whiteboard_json_should_migrate_without_losing_elements() {
        let store = temporary_store();
        let body = whiteboard_with_two_elements(0.0);
        let connection = store
            .connect()
            .unwrap_or_else(|error| panic!("legacy connection should open: {error}"));
        connection
            .execute(
                "INSERT INTO blocks
                    (document_id, position, kind, body, syntax, syntax_manually_selected)
                 VALUES (1, 0, 'whiteboard', ?1, 'text', 0)",
                [&body],
            )
            .unwrap_or_else(|error| panic!("legacy Whiteboard should insert: {error}"));
        drop(connection);

        let loaded = store
            .load()
            .unwrap_or_else(|error| panic!("legacy Whiteboard should load: {error}"));
        let migrated = store
            .save(loaded)
            .unwrap_or_else(|error| panic!("legacy Whiteboard should migrate: {error}"));
        let reloaded = store
            .load()
            .unwrap_or_else(|error| panic!("migrated Whiteboard should load: {error}"));

        let migrated_scene: Scene = serde_json::from_str(&migrated[0].body)
            .unwrap_or_else(|error| panic!("migrated scene should parse: {error}"));
        let reloaded_scene: Scene = serde_json::from_str(&reloaded[0].body)
            .unwrap_or_else(|error| panic!("reloaded scene should parse: {error}"));
        let migrated_json = serde_json::to_value(migrated_scene)
            .unwrap_or_else(|error| panic!("migrated scene should normalize: {error}"));
        let reloaded_json = serde_json::to_value(reloaded_scene)
            .unwrap_or_else(|error| panic!("reloaded scene should normalize: {error}"));
        assert_eq!(reloaded_json, migrated_json);
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn whiteboard_templates_should_persist_and_delete() {
        let store = temporary_store();
        let first_id = store
            .create_whiteboard_template("First", r#"[{"id":1}]"#)
            .unwrap_or_else(|error| panic!("first template should save: {error}"));
        let second_id = store
            .create_whiteboard_template("Second", r#"[{"id":2}]"#)
            .unwrap_or_else(|error| panic!("second template should save: {error}"));

        assert_eq!(
            store
                .load_whiteboard_templates()
                .unwrap_or_else(|error| panic!("templates should load: {error}")),
            vec![
                WhiteboardTemplate {
                    id: second_id,
                    name: "Second".to_owned(),
                    elements_json: r#"[{"id":2}]"#.to_owned(),
                },
                WhiteboardTemplate {
                    id: first_id,
                    name: "First".to_owned(),
                    elements_json: r#"[{"id":1}]"#.to_owned(),
                },
            ]
        );

        store
            .delete_whiteboard_template(second_id)
            .unwrap_or_else(|error| panic!("template should delete: {error}"));
        assert_eq!(
            store
                .load_whiteboard_templates()
                .unwrap_or_else(|error| panic!("templates should reload: {error}")),
            vec![WhiteboardTemplate {
                id: first_id,
                name: "First".to_owned(),
                elements_json: r#"[{"id":1}]"#.to_owned(),
            }]
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn save_should_apply_insertions_deletions_and_reordering() {
        let store = temporary_store();
        let blocks = ["alpha", "beta", "gamma"]
            .into_iter()
            .map(|body| Block {
                id: None,
                kind: BlockKind::Text,
                body: body.to_owned(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            })
            .collect::<Vec<_>>();
        let saved = store
            .save(blocks)
            .unwrap_or_else(|error| panic!("initial save failed: {error}"));
        let removed_id = saved[1].id;
        let reordered = vec![
            saved[2].clone(),
            Block {
                id: None,
                kind: BlockKind::Text,
                body: "new".to_owned(),
                syntax: "markdown".to_owned(),
                syntax_manually_selected: true,
            },
            saved[0].clone(),
        ];

        let updated = store
            .save(reordered)
            .unwrap_or_else(|error| panic!("structural update failed: {error}"));

        assert_eq!(updated[0].id, saved[2].id);
        assert!(updated[1].id.is_some());
        assert_eq!(updated[2].id, saved[0].id);
        assert!(updated.iter().all(|block| block.id != removed_id));
        assert_eq!(
            store
                .load()
                .unwrap_or_else(|error| panic!("load failed: {error}")),
            updated
        );
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn bulk_save_should_require_a_majority_of_blocks_to_change() {
        let blocks = vec![
            Block {
                id: Some(1),
                kind: BlockKind::Text,
                body: "small".to_owned(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            };
            4
        ];

        assert!(!should_bulk_save(&blocks, 2, false));
        assert!(should_bulk_save(&blocks, 3, false));
    }

    #[test]
    fn bulk_save_should_keep_large_documents_incremental() {
        let blocks = vec![Block {
            id: Some(1),
            kind: BlockKind::Text,
            body: "x".repeat(BULK_SAVE_MAX_BYTES + 1),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }];

        assert!(!should_bulk_save(&blocks, 1, false));
    }

    #[test]
    fn open_should_migrate_existing_blocks_without_losing_content() {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-migration-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        let connection = Connection::open(&path)
            .unwrap_or_else(|error| panic!("legacy database should open: {error}"));
        connection
            .execute_batch(
                "
                CREATE TABLE blocks (
                    id INTEGER PRIMARY KEY,
                    position INTEGER NOT NULL,
                    body TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO blocks (position, body) VALUES (0, '# Existing block');
                ",
            )
            .unwrap_or_else(|error| panic!("legacy database setup failed: {error}"));
        drop(connection);

        let store =
            Store::open(&path).unwrap_or_else(|error| panic!("migration should succeed: {error}"));
        let blocks = store
            .load()
            .unwrap_or_else(|error| panic!("migrated blocks should load: {error}"));

        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0].kind, BlockKind::Text);
        assert_eq!(blocks[0].body, "# Existing block");
        assert_eq!(blocks[0].syntax, "text");
        assert!(!blocks[0].syntax_manually_selected);
        assert_eq!(
            store
                .load_documents()
                .unwrap_or_else(|error| panic!("migrated document should load: {error}"))[0]
                .title,
            "Scratchpad"
        );
        let _ = fs::remove_file(path);
    }

    #[test]
    fn open_should_migrate_legacy_block_table_and_keybinding_ids() {
        let path = std::env::temp_dir().join(format!(
            "scratchpad-legacy-migration-{}-{}.sqlite3",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_file(&path);
        let connection = Connection::open(&path)
            .unwrap_or_else(|error| panic!("legacy database should open: {error}"));
        connection
            .execute_batch(
                "
                CREATE TABLE notes (
                    id INTEGER PRIMARY KEY,
                    position INTEGER NOT NULL,
                    body TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO notes (position, body) VALUES (0, '# Existing block');
                CREATE TABLE keybindings (
                    action TEXT PRIMARY KEY,
                    keystroke TEXT NOT NULL,
                    updated_at INTEGER NOT NULL DEFAULT (unixepoch())
                );
                INSERT INTO keybindings (action, keystroke)
                    VALUES
                        ('create_note', 'secondary-shift-enter'),
                        ('create_block', 'secondary-alt-n');
                ",
            )
            .unwrap_or_else(|error| panic!("legacy database setup failed: {error}"));
        drop(connection);

        let store =
            Store::open(&path).unwrap_or_else(|error| panic!("migration should succeed: {error}"));
        let blocks = store
            .load()
            .unwrap_or_else(|error| panic!("migrated blocks should load: {error}"));
        let keybindings = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("migrated keybindings should load: {error}"));

        assert_eq!(blocks[0].body, "# Existing block");
        assert_eq!(
            keybindings.get("create_block_after"),
            Some(&"secondary-alt-n".to_owned())
        );
        assert!(!keybindings.contains_key("create_block"));
        assert!(!keybindings.contains_key("create_note"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn legacy_database_file_should_be_renamed() {
        let data_dir = std::env::temp_dir().join(format!(
            "scratchpad-file-migration-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let _ = fs::remove_dir_all(&data_dir);
        fs::create_dir_all(&data_dir)
            .unwrap_or_else(|error| panic!("temporary directory should be created: {error}"));
        let legacy_path = data_dir.join(LEGACY_DATABASE_FILENAME);
        let connection = Connection::open(&legacy_path)
            .unwrap_or_else(|error| panic!("legacy database should be created: {error}"));
        connection
            .execute_batch("CREATE TABLE legacy (value TEXT)")
            .unwrap_or_else(|error| panic!("legacy database should be initialized: {error}"));
        drop(connection);

        let migrated_path = migrate_legacy_database_file(&data_dir)
            .unwrap_or_else(|error| panic!("file migration should succeed: {error}"));

        assert_eq!(migrated_path, data_dir.join(DATABASE_FILENAME));
        assert!(migrated_path.exists());
        assert!(!legacy_path.exists());
        let _ = fs::remove_dir_all(data_dir);
    }

    #[test]
    fn keybinding_should_persist() {
        let store = temporary_store();
        store
            .set_keybinding("open_settings", Some("cmd-alt-,"))
            .unwrap_or_else(|error| panic!("keybinding should save: {error}"));

        let saved = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("keybindings should load: {error}"));
        assert_eq!(saved.get("open_settings"), Some(&"cmd-alt-,".to_owned()));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn keybinding_reset_should_remove_override() {
        let store = temporary_store();
        store
            .set_keybinding("open_settings", Some("cmd-alt-,"))
            .unwrap_or_else(|error| panic!("keybinding should save: {error}"));

        store
            .set_keybinding("open_settings", None)
            .unwrap_or_else(|error| panic!("keybinding should reset: {error}"));
        let reset = store
            .load_keybindings()
            .unwrap_or_else(|error| panic!("reset keybindings should load: {error}"));
        assert!(!reset.contains_key("open_settings"));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn preference_should_persist() {
        let store = temporary_store();
        store
            .set_preference("editor.tab_width", Some("8"))
            .unwrap_or_else(|error| panic!("preference should save: {error}"));

        let preferences = store
            .load_preferences()
            .unwrap_or_else(|error| panic!("preferences should load: {error}"));
        assert_eq!(preferences.get("editor.tab_width"), Some(&"8".to_owned()));
        let _ = fs::remove_file(store.path());
    }

    #[test]
    fn preference_reset_should_remove_override() {
        let store = temporary_store();
        store
            .set_preference("editor.tab_width", Some("8"))
            .unwrap_or_else(|error| panic!("preference should save: {error}"));

        store
            .set_preference("editor.tab_width", None)
            .unwrap_or_else(|error| panic!("preference should reset: {error}"));
        let preferences = store
            .load_preferences()
            .unwrap_or_else(|error| panic!("preferences should load: {error}"));
        assert!(!preferences.contains_key("editor.tab_width"));
        let _ = fs::remove_file(store.path());
    }
}
