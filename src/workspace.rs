use std::{
    fs::{self, File, OpenOptions, TryLockError},
    io::{self, BufRead as _, BufReader, Read, Seek as _, Write as _},
    os::unix::{
        fs::OpenOptionsExt as _,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow};
use directories::ProjectDirs;
use nix::unistd::{geteuid, getpeereid};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{
    block_structure::{BlockCatalog, BlockDeletion, BlockStructureCommand},
    collaboration::{
        SessionReport, SessionRequest, SuggestionReceipt, assignments::AssignmentReport,
    },
    diagnostics_cli::{DiagnosticsReport, DiagnosticsRequest, SpellingInput},
    documents::Document,
    keybind_cli::{self, KeybindingReport, KeybindingRequest},
    portable::{Bundle, ExportCommand, ExportReceipt},
    preferences_cli::{PreferenceReport, PreferenceRequest},
    search_cli::{SearchHit, SearchRequest},
    store::{
        ClosedBlockInput, DeletionOutcome, DocumentCreation, LiveTabs, Store, StoreError,
        TextBlockError, TextBlockUpdate,
    },
    theme_preferences::{ThemeReport, ThemeRequest},
    whiteboard_apply::{ApplyCommand, ApplyReply},
    whiteboard_cli::{WhiteboardReport, WhiteboardRequest},
    whiteboard_render::{WhiteboardRenderReady, WhiteboardRenderReport},
    whiteboard_revert::{HistoryRequest, RevertReply},
    whiteboard_templates::TemplateCatalog,
    whiteboard_watch::{
        WatchBatch, WatchRequest,
        journal::{HistoryDetail, HistoryList, JournalRequest, WorkspaceWatchPage},
    },
};

const TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_LIMIT: u64 = 8 * 1024 * 1024;
pub(crate) const TEXT_LIMIT: usize = 1024 * 1024;
const RESPONSE_LIMIT: u64 = 16 * 1024 * 1024;
pub(crate) const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum DocumentQuery {
    List,
    Get { id: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum DocumentWrite {
    Create { key: String, title: Option<String> },
    ImportPortableDocument { key: String, bundle: Bundle },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum TextBlockCommand {
    #[serde(rename = "get_text_block")]
    Get {
        document: String,
        block: String,
        #[serde(default)]
        with_revision: bool,
    },
    #[serde(rename = "create_text_block")]
    Create {
        document: String,
        key: String,
        body: String,
    },
    #[serde(rename = "update_text_block")]
    Update {
        document: String,
        block: String,
        revision: String,
        key: String,
        body: String,
    },
}

pub(crate) struct TextBlockChange {
    pub row: i64,
    pub syntax: String,
    pub body: String,
}

impl TextBlockCommand {
    pub(crate) fn is_update(&self) -> bool {
        matches!(self, Self::Update { .. })
    }
    pub(crate) fn settles_active_document(&self, active: i64) -> bool {
        match self {
            Self::Get {
                document,
                with_revision: true,
                ..
            }
            | Self::Update { document, .. } => parse_id(document, "doc_") == Some(active),
            _ => false,
        }
    }

    pub(crate) fn prior_update(&self, store: &Store) -> Option<DocumentResponse> {
        let Self::Update {
            document,
            block,
            revision,
            key,
            body,
        } = self
        else {
            return None;
        };
        let request = match parse_text_update(document, block, revision, key, body) {
            Ok(request) => request,
            Err(message) => return Some(DocumentResponse::error("invalid_input", message)),
        };
        match store.text_block_update_receipt(&request) {
            Ok(Ok(None)) => None,
            Ok(Ok(Some(revision))) => {
                Some(update_receipt(block.clone(), request.document, revision))
            }
            Ok(Err(error)) => Some(text_error(error, request.document, Some(block.clone()))),
            Err(error) => Some(DocumentResponse::error(
                "workspace_error",
                error.to_string(),
            )),
        }
    }

    pub(crate) fn resolve_live(
        &self,
        store: &Store,
        active_document: i64,
        blocks: &[crate::model::Block],
    ) -> Option<DocumentResponse> {
        let Self::Get {
            document,
            block,
            with_revision: false,
        } = self
        else {
            return None;
        };
        if parse_id(document, "doc_") != Some(active_document) {
            return None;
        }
        let id = parse_id(block, "blk_")?;
        Some(match store.block_row(id) {
            Ok(row) => {
                let body = row
                    .and_then(|row| {
                        blocks.iter().find(|block| {
                            block.id == Some(row) && block.kind == crate::model::BlockKind::Text
                        })
                    })
                    .map(|block| block.body.clone());
                text_block_response(block.clone(), body, None)
            }
            Err(error) => DocumentResponse::error("workspace_error", error.to_string()),
        })
    }

    pub(crate) fn execute_stored(self, store: &Store) -> Result<DocumentResponse> {
        self.execute(store).map(|(response, _)| response)
    }

    pub(crate) fn execute(
        self,
        store: &Store,
    ) -> Result<(DocumentResponse, Option<TextBlockChange>)> {
        let response = |response| Ok((response, None));
        let invalid = |message| response(DocumentResponse::error("invalid_input", message));
        match self {
            Self::Get {
                document,
                block,
                with_revision,
            } => {
                let (Some(document), Some(id)) =
                    (parse_id(&document, "doc_"), parse_id(&block, "blk_"))
                else {
                    return invalid("provide a document ID and Block ID");
                };
                let (body, revision) =
                    store
                        .get_text_block(document, id)?
                        .map_or((None, None), |snapshot| {
                            (
                                Some(snapshot.body),
                                with_revision.then(|| format_revision(document, snapshot.revision)),
                            )
                        });
                response(text_block_response(block, body, revision))
            }
            Self::Create {
                document,
                key,
                body,
            } => create_closed_block(store, &document, &key, ClosedBlockInput::Text(&body))
                .map(|response| (response, None)),
            Self::Update {
                document,
                block,
                revision,
                key,
                body,
            } => {
                let request = match parse_text_update(&document, &block, &revision, &key, &body) {
                    Ok(request) => request,
                    Err(message) => return invalid(message),
                };
                let document = request.document;
                match store.update_text_block(request)? {
                    Ok(commit) => Ok((
                        update_receipt(block, document, commit.revision),
                        commit
                            .changed
                            .map(|(row, syntax)| TextBlockChange { row, syntax, body }),
                    )),
                    Err(error) => response(text_error(error, document, Some(block))),
                }
            }
        }
    }
}

pub(crate) fn create_closed_block(
    store: &Store,
    document: &str,
    key: &str,
    input: ClosedBlockInput<'_>,
) -> Result<DocumentResponse> {
    let Some(document) = parse_id(document, "doc_") else {
        return Ok(DocumentResponse::error(
            "invalid_input",
            "provide a document ID",
        ));
    };
    let body = match input {
        ClosedBlockInput::Text(body) => body,
        ClosedBlockInput::Whiteboard => "",
    };
    if let Some(message) = validate_text_mutation(key, body) {
        return Ok(DocumentResponse::error("invalid_input", message));
    }
    Ok(match store.create_closed_block(document, key, input)? {
        Ok(id) => DocumentResponse::new(DocumentResult::BlockCreated {
            block: format!("blk_{id}"),
        }),
        Err(error) => text_error(error, document, None),
    })
}

fn text_block_response(
    block: String,
    body: Option<String>,
    revision: Option<String>,
) -> DocumentResponse {
    match body {
        Some(body) => DocumentResponse::new(DocumentResult::Text(TextBlockRead {
            block,
            body,
            revision,
        })),
        None => {
            DocumentResponse::error("not_found", "text Block not found in the selected document")
        }
    }
}

fn validate_text_mutation(key: &str, body: &str) -> Option<&'static str> {
    if key.trim().is_empty() || key.len() > 128 {
        Some("provide a nonempty idempotency key of at most 128 bytes")
    } else if body.len() > TEXT_LIMIT || crate::model::contains_block_marker(body) {
        Some("text must fit in 1 MiB and must not contain the reserved U+2063 Block separator")
    } else {
        None
    }
}

fn parse_text_update<'a>(
    document: &str,
    block: &str,
    revision: &str,
    key: &'a str,
    body: &'a str,
) -> std::result::Result<TextBlockUpdate<'a>, &'static str> {
    let (Some(document), Some(block)) = (parse_id(document, "doc_"), parse_id(block, "blk_"))
    else {
        return Err("provide a document ID and Block ID");
    };
    let expected_revision = parse_revision(revision, document)
        .ok_or("use a revision from sp block get --json for this document")?;
    if let Some(message) = validate_text_mutation(key, body) {
        return Err(message);
    }
    Ok(TextBlockUpdate {
        document,
        block,
        expected_revision,
        key,
        body,
    })
}

fn update_receipt(block: String, document: i64, revision: i64) -> DocumentResponse {
    DocumentResponse::new(DocumentResult::BlockUpdated(BlockUpdateReceipt {
        block,
        revision: format_revision(document, revision),
    }))
}

fn text_error(error: TextBlockError, document: i64, block: Option<String>) -> DocumentResponse {
    match error {
        TextBlockError::NotFound => {
            DocumentResponse::error("not_found", "document or text Block not found")
        }
        TextBlockError::OpenDocument => DocumentResponse::error(
            "busy",
            "close the target document tab before creating a Block",
        ),
        TextBlockError::IdempotencyMismatch => DocumentResponse::error(
            "idempotency_mismatch",
            "the key was already used with a different request",
        ),
        TextBlockError::Conflict(revision) => revision_conflict(
            document,
            block,
            revision,
            "re-read it with sp block get --json",
        ),
    }
}

pub(crate) fn revision_conflict(
    document: i64,
    block: Option<String>,
    revision: i64,
    recovery: &str,
) -> DocumentResponse {
    let revision = format_revision(document, revision);
    DocumentResponse::new(DocumentResult::Error(QueryFailure {
        error: QueryError {
            code: "conflict".to_owned(),
            message: format!("document changed; {recovery} (current revision {revision})"),
            current_revision: Some(revision),
            document: Some(format!("doc_{document}")),
            block,
        },
    }))
}

pub(crate) fn format_revision(document: i64, revision: i64) -> String {
    format!("rev_{document}_{revision}")
}

pub(crate) fn parse_revision(value: &str, document: i64) -> Option<i64> {
    let (id, revision) = value.strip_prefix("rev_")?.split_once('_')?;
    (id.parse::<i64>().ok()? == document).then_some(())?;
    parse_id(revision, "")
}

pub(crate) fn parse_id(value: &str, prefix: &str) -> Option<i64> {
    let id: i64 = value.strip_prefix(prefix)?.parse().ok()?;
    (id > 0).then_some(id)
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum DocumentCommand {
    Read(DocumentQuery),
    Write(DocumentWrite),
    Export(ExportCommand),
    TextBlock(TextBlockCommand),
    BlockStructure(BlockStructureCommand),
    Tab(DocumentTab),
    Whiteboard(WhiteboardRequest),
    Apply(ApplyCommand),
    History(HistoryRequest),
    Search(SearchRequest),
    Diagnostics(DiagnosticsRequest),
    Deletion(DocumentDeletion),
    Theme(ThemeRequest),
    Preferences(PreferenceRequest),
    Keybindings(KeybindingRequest),
    Watch(WatchRequest),
    Journal(JournalRequest),
    Session(SessionRequest),
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum DocumentDeletion {
    PreviewDocumentDeletion {
        document: String,
        revision: Option<String>,
    },
    ConfirmDocumentDeletion {
        document: String,
        revision: String,
        key: String,
    },
}

pub(crate) enum DeletionMode<'a> {
    Preview { expected: Option<i64> },
    Confirm { expected: i64, key: &'a str },
}

impl DocumentDeletion {
    pub(crate) fn prepare(&self) -> Result<(i64, DeletionMode<'_>), &'static str> {
        let document = match self {
            Self::PreviewDocumentDeletion { document, .. }
            | Self::ConfirmDocumentDeletion { document, .. } => document,
        };
        let id = parse_id(document, "doc_").ok_or("provide a document ID from sp doc list")?;
        let revision = |value: &str| {
            parse_revision(value, id)
                .ok_or("use a revision from sp doc delete --dry-run for this document")
        };
        let mode = match self {
            Self::PreviewDocumentDeletion {
                revision: expected, ..
            } => DeletionMode::Preview {
                expected: expected.as_deref().map(revision).transpose()?,
            },
            Self::ConfirmDocumentDeletion {
                revision: expected,
                key,
                ..
            } => {
                if key.trim().is_empty() || key.len() > 128 {
                    return Err("provide a nonempty idempotency key of at most 128 bytes");
                }
                DeletionMode::Confirm {
                    expected: revision(expected)?,
                    key,
                }
            }
        };
        Ok((id, mode))
    }
}

impl DeletionMode<'_> {
    pub(crate) fn execute(
        self,
        store: &Store,
        id: i64,
        live: bool,
    ) -> Result<(DocumentResponse, Option<LiveTabs>)> {
        let document = format!("doc_{id}");
        let missing =
            || DocumentResponse::error("not_found", "document not found; see sp doc list");
        let conflict = |revision: i64| {
            DocumentResponse::new(DocumentResult::Error(QueryFailure {
                error: QueryError {
                    code: "conflict".to_owned(),
                    message: "document changed; preview removal again with sp doc delete --dry-run"
                        .to_owned(),
                    current_revision: Some(format_revision(id, revision)),
                    document: Some(format!("doc_{id}")),
                    block: None,
                },
            }))
        };
        let preview = match self {
            Self::Preview { expected } => match store.preview_document_deletion(id)? {
                Some(scope) if expected.is_none_or(|expected| scope.revision == expected) => {
                    DocumentResponse::new(DocumentResult::DeletionPreview {
                        deletion_preview: DocumentDeletionPreview {
                            document,
                            revision: format_revision(id, scope.revision),
                            title: scope.title,
                            blocks: scope.blocks,
                            whiteboards: scope.whiteboards,
                        },
                    })
                }
                Some(scope) => conflict(scope.revision),
                None => missing(),
            },
            Self::Confirm { expected, key } => {
                let tabs = match store.confirm_document_deletion(id, expected, key, live)? {
                    DeletionOutcome::Deleted(tabs) => tabs,
                    DeletionOutcome::Replayed => None,
                    DeletionOutcome::Missing => return Ok((missing(), None)),
                    DeletionOutcome::Conflict(revision) => return Ok((conflict(revision), None)),
                    DeletionOutcome::KeyReused => {
                        return Ok((
                            DocumentResponse::error(
                                "idempotency_mismatch",
                                "the key was already used with a different deletion request",
                            ),
                            None,
                        ));
                    }
                };
                return Ok((
                    DocumentResponse::new(DocumentResult::DocumentDeleted {
                        deleted_document: document,
                        revision: format_revision(id, expected),
                    }),
                    tabs,
                ));
            }
        };
        Ok((preview, None))
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DocumentDeletionPreview {
    pub document: String,
    pub revision: String,
    pub title: String,
    pub blocks: usize,
    pub whiteboards: usize,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DocumentTab {
    pub id: String,
    #[serde(flatten)]
    pub action: TabAction,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", content = "title", rename_all = "snake_case")]
pub(crate) enum TabAction {
    Open,
    Close,
    Rename(String),
}

impl DocumentTab {
    pub(crate) fn prepare(
        mut self,
        documents: &[Document],
    ) -> std::result::Result<(i64, TabAction), (&'static str, &'static str)> {
        let id = parse_id(&self.id, "doc_")
            .ok_or(("invalid_input", "provide a document ID from sp doc list"))?;
        if let TabAction::Rename(title) = &mut self.action {
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.len() > 512 {
                return Err((
                    "invalid_input",
                    "provide a nonempty title of at most 512 bytes",
                ));
            }
            if title.len() != trimmed.len() {
                *title = trimmed.to_owned();
            }
        }
        let target = documents
            .iter()
            .find(|document| document.public_id == id)
            .ok_or(("not_found", "document not found; see sp doc list"))?;
        Ok((target.id, self.action))
    }

    pub(crate) fn response(
        documents: &[Document],
        row: i64,
        active: Option<i64>,
    ) -> DocumentResponse {
        match documents.iter().find(|document| document.id == row) {
            Some(document) => DocumentResponse::new(DocumentResult::One {
                document: DocumentSummary::new(document, active),
            }),
            None => DocumentResponse::error("not_found", "document not found; see sp doc list"),
        }
    }

    fn execute_stored(self, store: &Store) -> Result<DocumentResponse> {
        let documents = store.load_documents()?;
        let (row, action) = match self.prepare(&documents) {
            Ok(prepared) => prepared,
            Err((code, message)) => return Ok(DocumentResponse::error(code, message)),
        };
        match action {
            TabAction::Rename(title) => store.rename_document(row, &title)?,
            TabAction::Open => store.activate_document(row)?,
            TabAction::Close => store.close_document(row)?,
        }
        let documents = store.load_documents()?;
        let active = documents
            .iter()
            .find(|document| document.active)
            .map(|document| document.id);
        Ok(Self::response(&documents, row, active))
    }
}

#[derive(Serialize, Deserialize)]
struct DocumentRequest {
    version: u32,
    query: DocumentCommand,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DocumentSummary {
    pub id: String,
    pub title: String,
    pub open: bool,
    pub active: bool,
}

impl DocumentSummary {
    fn new(document: &Document, active: Option<i64>) -> Self {
        Self {
            id: format!("doc_{}", document.public_id),
            title: document.title.clone(),
            open: document.is_open(),
            active: Some(document.id) == active,
        }
    }
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum DocumentResult {
    List {
        documents: Vec<DocumentSummary>,
    },
    One {
        document: DocumentSummary,
    },
    Text(TextBlockRead),
    BlockTransferred(crate::block_structure::TransferReceipt),
    BlockSplit(crate::block_structure::BlockSplit),
    BlockUpdated(BlockUpdateReceipt),
    BlockCreated {
        block: String,
    },
    BlockCatalog(BlockCatalog),
    BlockDeletionPreview {
        deletion: BlockDeletion,
    },
    BlockDeleted {
        deleted_block: String,
        revision: String,
    },
    Whiteboard {
        whiteboard: WhiteboardReport,
    },
    WhiteboardTemplates(TemplateCatalog),
    PortableBundle {
        document: String,
        revision: String,
        bundle: Bundle,
    },
    PortableExported(ExportReceipt),
    WhiteboardRenderReady {
        render_ready: WhiteboardRenderReady,
    },
    WhiteboardRender {
        render: WhiteboardRenderReport,
    },
    Search {
        matches: Vec<SearchHit>,
        truncated: bool,
    },
    AppliedWhiteboard(ApplyReply),
    RevertedWhiteboard(RevertReply),
    HistoryList(HistoryList),
    HistoryDetail(HistoryDetail),
    WorkspaceWatch {
        workspace_watch: WorkspaceWatchPage,
    },
    Diagnostics {
        diagnostics: DiagnosticsReport,
    },
    SpellingInput {
        spelling_input: SpellingInput,
    },
    DeletionPreview {
        deletion_preview: DocumentDeletionPreview,
    },
    DocumentDeleted {
        deleted_document: String,
        revision: String,
    },
    Theme {
        theme: ThemeReport,
    },
    Preference {
        preference: PreferenceReport,
    },
    Preferences {
        preferences: Vec<PreferenceReport>,
    },
    Keybinding {
        keybinding: KeybindingReport,
    },
    Keybindings {
        keybindings: Vec<KeybindingReport>,
    },
    Watch {
        watch: WatchBatch,
    },
    Suggestion(SuggestionReceipt),
    Assignment(AssignmentReport),
    Session {
        session: SessionReport,
    },
    Error(QueryFailure),
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct TextBlockRead {
    pub block: String,
    pub body: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct BlockUpdateReceipt {
    pub block: String,
    pub revision: String,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct QueryFailure {
    pub error: QueryError,
}

#[derive(Serialize, Deserialize, schemars::JsonSchema)]
pub(crate) struct WireResponse<T> {
    version: u32,
    #[serde(flatten)]
    pub result: T,
}

pub(crate) type DocumentResponse = WireResponse<DocumentResult>;

#[derive(Debug, Serialize, Deserialize, schemars::JsonSchema, thiserror::Error)]
#[error("{message}")]
pub(crate) struct QueryError {
    pub(crate) code: String,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    current_revision: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    document: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    block: Option<String>,
}

impl DocumentResponse {
    pub(crate) fn new(result: DocumentResult) -> Self {
        Self {
            version: VERSION,
            result,
        }
    }

    pub fn error(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(DocumentResult::Error(QueryFailure {
            error: QueryError {
                code: code.to_owned(),
                message: message.into(),
                current_revision: None,
                document: None,
                block: None,
            },
        }))
    }

    pub(crate) fn revision_conflict(
        document: String,
        block: String,
        revision: String,
        message: &'static str,
    ) -> Self {
        Self::new(DocumentResult::Error(QueryFailure {
            error: QueryError {
                code: "conflict".to_owned(),
                message: message.to_owned(),
                current_revision: Some(revision),
                document: Some(document),
                block: Some(block),
            },
        }))
    }
}

impl DocumentQuery {
    pub fn resolve(&self, documents: &[Document], active: Option<i64>) -> DocumentResponse {
        match self {
            Self::List => {
                let mut documents: Vec<_> = documents.iter().collect();
                documents.sort_unstable_by_key(|document| document.public_id);
                DocumentResponse::new(DocumentResult::List {
                    documents: documents
                        .into_iter()
                        .map(|document| DocumentSummary::new(document, active))
                        .collect(),
                })
            }
            Self::Get { id } => {
                let Some(public_id) = id
                    .strip_prefix("doc_")
                    .and_then(|number| number.parse::<i64>().ok())
                else {
                    return DocumentResponse::error(
                        "invalid_input",
                        "use a document ID from sp doc list",
                    );
                };
                documents
                    .iter()
                    .find(|document| document.public_id == public_id)
                    .map_or_else(
                        || {
                            DocumentResponse::error(
                                "not_found",
                                format!("document {id} was not found"),
                            )
                        },
                        |document| {
                            DocumentResponse::new(DocumentResult::One {
                                document: DocumentSummary::new(document, active),
                            })
                        },
                    )
            }
        }
    }

    pub fn resolve_stored(&self, store: &Store) -> Result<DocumentResponse> {
        let documents = store.load_documents()?;
        let active = documents
            .iter()
            .find(|document| document.active)
            .map(|document| document.id);
        Ok(self.resolve(&documents, active))
    }
}

impl DocumentWrite {
    fn normalize(self) -> std::result::Result<Self, &'static str> {
        let mut write = self;
        let (key, title) = match &mut write {
            Self::Create { key, title } => (key, title.as_mut()),
            Self::ImportPortableDocument { key, .. } => (key, None),
        };
        if key.trim().is_empty() || key.len() > 128 {
            return Err("provide a nonempty idempotency key of at most 128 bytes");
        }
        if let Some(title) = title {
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.len() > 512 {
                return Err("provide a nonempty title of at most 512 bytes");
            }
            if trimmed.len() != title.len() {
                *title = trimmed.to_owned();
            }
        }
        Ok(write)
    }

    pub fn execute(self, store: &Store) -> Result<(DocumentResponse, Option<Document>)> {
        let write = match self.normalize() {
            Ok(write) => write,
            Err(message) => return Ok((DocumentResponse::error("invalid_input", message), None)),
        };
        let creation = match write {
            Self::Create { key, title } => store
                .create_document_for_cli(&key, title.as_deref())
                .map_err(Into::into),
            Self::ImportPortableDocument { key, bundle } => {
                if let Err(error) = bundle.validate() {
                    return Ok((
                        DocumentResponse::error("invalid_input", format!("{error:#}")),
                        None,
                    ));
                }
                store.import_portable_document(&key, bundle)
            }
        };
        let (summary, new_document) = match creation {
            Ok(DocumentCreation::New(document)) => {
                (DocumentSummary::new(&document, None), Some(document))
            }
            Ok(DocumentCreation::Replayed { public_id, title }) => (
                DocumentSummary {
                    id: format!("doc_{public_id}"),
                    title,
                    open: false,
                    active: false,
                },
                None,
            ),
            Err(error)
                if matches!(
                    error.downcast_ref::<StoreError>(),
                    Some(StoreError::IdempotencyMismatch)
                ) =>
            {
                return Ok((
                    DocumentResponse::error(
                        "idempotency_mismatch",
                        StoreError::IdempotencyMismatch.to_string(),
                    ),
                    None,
                ));
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<StoreError>(),
                    Some(StoreError::InvalidPortableAsset(_))
                ) =>
            {
                return Ok((
                    DocumentResponse::error("invalid_input", format!("{error:#}")),
                    None,
                ));
            }
            Err(error) => return Err(error),
        };
        Ok((
            DocumentResponse::new(DocumentResult::One { document: summary }),
            new_document,
        ))
    }
}

pub(crate) struct Workspace {
    directory: PathBuf,
}

impl Workspace {
    pub fn discover() -> Result<Self> {
        let directories = ProjectDirs::from("dev", "Scratchpad", "Scratchpad")
            .context("could not locate the Scratchpad workspace")?;
        let directory = directories.data_dir().to_owned();
        fs::create_dir_all(&directory).context("could not create the Scratchpad workspace")?;
        Ok(Self { directory })
    }

    pub(crate) fn open_read_only_store(&self) -> Result<Option<Store>, StoreError> {
        Store::open_existing_workspace(&self.directory)
    }

    fn lock(&self) -> Result<WorkspaceAccess> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.directory.join("owner.lock"))
            .context("could not open the workspace owner lock")?;
        match file.try_lock() {
            Ok(()) => {
                file.set_len(0)?;
                Ok(WorkspaceAccess::Owned(WorkspaceOwner {
                    directory: self.directory.clone(),
                    file,
                }))
            }
            Err(TryLockError::WouldBlock) => Ok(WorkspaceAccess::Occupied(file)),
            Err(TryLockError::Error(error)) => Err(error).context("could not lock the workspace"),
        }
    }

    pub fn acquire(&self) -> Result<WorkspaceOwner> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            match self.lock()? {
                WorkspaceAccess::Owned(owner) => return Ok(owner),
                WorkspaceAccess::Occupied(_) if Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(25));
                }
                WorkspaceAccess::Occupied(_) => {
                    return Err(anyhow!(
                        "the Scratchpad workspace already has an owner; try again"
                    ));
                }
            }
        }
    }

    pub fn execute(&self, command: DocumentCommand) -> Result<DocumentResponse> {
        let command = match command {
            DocumentCommand::Write(write) => match write.normalize() {
                Ok(write) => DocumentCommand::Write(write),
                Err(message) => return Ok(DocumentResponse::error("invalid_input", message)),
            },
            read => read,
        };
        if let DocumentCommand::Preferences(command) = &command
            && let Err(message) = command.validate()
        {
            return Ok(DocumentResponse::error("invalid_input", message));
        }
        if let DocumentCommand::Keybindings(command) = &command
            && let Err(error) = command.validate()
        {
            return Ok(keybind_cli::binding_error(error));
        }
        if let DocumentCommand::BlockStructure(command) = &command
            && let Err(message) = command.prepare()
        {
            return Ok(DocumentResponse::error("invalid_input", message));
        }
        if let DocumentCommand::History(command) = &command
            && let Err(message) = command.prepare()
        {
            return Ok(DocumentResponse::error("invalid_input", message));
        }
        match self.lock()? {
            WorkspaceAccess::Owned(owner) => {
                if matches!(command, DocumentCommand::Session(_)) {
                    return Ok(DocumentResponse::error(
                        "session_unavailable",
                        "collaboration requires a running Scratchpad window",
                    ));
                }
                let store = if matches!(
                    &command,
                    DocumentCommand::Deletion(DocumentDeletion::PreviewDocumentDeletion { .. })
                        | DocumentCommand::Watch(_)
                        | DocumentCommand::Journal(_)
                        | DocumentCommand::Export(_)
                        | DocumentCommand::Diagnostics(DiagnosticsRequest::SpellcheckBlock { .. })
                        | DocumentCommand::Whiteboard(
                            WhiteboardRequest::WhiteboardRender { .. }
                                | WhiteboardRequest::WhiteboardTemplateList { .. }
                        )
                ) || matches!(&command, DocumentCommand::Apply(command) if !command.is_write())
                    || matches!(&command, DocumentCommand::BlockStructure(command) if !command.is_write())
                    || matches!(&command, DocumentCommand::History(command) if !command.is_write())
                {
                    match Store::open_existing_workspace(&owner.directory) {
                        Ok(Some(store)) => store,
                        Ok(None) => {
                            return Ok(DocumentResponse::error(
                                "not_found",
                                "no Scratchpad workspace exists",
                            ));
                        }
                        Err(StoreError::WorkspaceNeedsUpgrade) => {
                            return Ok(DocumentResponse::error(
                                "workspace_upgrade_required",
                                "open Scratchpad to upgrade the workspace before reading it",
                            ));
                        }
                        Err(error) => return Err(error.into()),
                    }
                } else {
                    owner.open_store()?
                };
                match command {
                    DocumentCommand::Read(query) => query.resolve_stored(&store),
                    DocumentCommand::Export(command) => command.execute(&store),
                    DocumentCommand::Write(write) => {
                        write.execute(&store).map(|(response, _)| response)
                    }
                    DocumentCommand::TextBlock(command) => command.execute_stored(&store),
                    DocumentCommand::BlockStructure(command) => match command.prepare() {
                        Ok(request) => request.execute(&store, None).map(|(response, _)| response),
                        Err(message) => Ok(DocumentResponse::error("invalid_input", message)),
                    },
                    DocumentCommand::Tab(command) => command.execute_stored(&store),
                    DocumentCommand::Whiteboard(command) => command.execute(&store),
                    DocumentCommand::Apply(command) => match command.prepare() {
                        Ok(request) => store
                            .apply_whiteboard(request)
                            .map(|(response, _)| response)
                            .map_err(Into::into),
                        Err(message) => Ok(DocumentResponse::error("invalid_input", message)),
                    },
                    DocumentCommand::History(command) => match command.prepare() {
                        Ok(request) => store
                            .revert_whiteboard(request, None)
                            .map(|(response, _)| response)
                            .map_err(Into::into),
                        Err(message) => Ok(DocumentResponse::error("invalid_input", message)),
                    },
                    DocumentCommand::Search(command) => command.execute(&store, None),
                    DocumentCommand::Diagnostics(command) => {
                        command.execute(&store, Arc::default())
                    }
                    DocumentCommand::Deletion(command) => match command.prepare() {
                        Ok((id, mode)) => mode
                            .execute(&store, id, false)
                            .map(|(response, _)| response),
                        Err(message) => Ok(DocumentResponse::error("invalid_input", message)),
                    },
                    DocumentCommand::Theme(command) => command.execute(&store),
                    DocumentCommand::Preferences(command) => {
                        command.execute_stored(&store).map_err(Into::into)
                    }
                    DocumentCommand::Keybindings(command) => Ok(command.execute_stored(&store)),
                    DocumentCommand::Watch(command) => command.execute(&store).map_err(Into::into),
                    DocumentCommand::Journal(command) => {
                        command.execute(&store).map_err(Into::into)
                    }
                    DocumentCommand::Session(_) => unreachable!("sessions require the live owner"),
                }
            }
            WorkspaceAccess::Occupied(file) => {
                Ok(query_live(file, command).unwrap_or_else(|error| {
                    DocumentResponse::error(
                        "busy",
                        format!("workspace owner is not ready; try again ({error:#})"),
                    )
                }))
            }
        }
    }
}

enum WorkspaceAccess {
    Owned(WorkspaceOwner),
    Occupied(File),
}

pub(crate) struct WorkspaceOwner {
    directory: PathBuf,
    file: File,
}

impl WorkspaceOwner {
    pub fn open_store(&self) -> Result<Store> {
        Store::open_workspace(&self.directory).context("could not open the Scratchpad database")
    }

    pub fn listen(&mut self) -> Result<(DocumentServer, async_channel::Receiver<LiveQuery>)> {
        // Darwin's socket paths are short; advertise a private, short-lived
        // socket instead of deriving its address from the workspace path.
        let directory = tempfile::tempdir_in("/tmp")?;
        let path = directory.path().join("sp");
        let listener = UnixListener::bind(&path)?;
        let (send, receive) = async_channel::bounded(8);
        let stopped = Arc::new(AtomicBool::new(false));
        self.file.rewind()?;
        self.file.write_all(path.as_os_str().as_encoded_bytes())?;
        let stop = stopped.clone();
        let worker = thread::Builder::new()
            .name("scratchpad-documents".into())
            .spawn(move || {
                while let Ok((stream, _)) = listener.accept() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    if let Err(error) = serve(stream, &send) {
                        eprintln!("Scratchpad CLI request failed: {error:#}");
                    }
                }
            })?;
        Ok((
            DocumentServer {
                _directory: directory,
                path,
                stopped,
                worker: Some(worker),
            },
            receive,
        ))
    }
}

pub(crate) struct DocumentServer {
    _directory: tempfile::TempDir,
    path: PathBuf,
    stopped: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Drop for DocumentServer {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        let _ = UnixStream::connect(&self.path);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) struct LiveQuery {
    pub query: DocumentCommand,
    pub reply: mpsc::SyncSender<DocumentResponse>,
}

fn query_live(file: File, query: DocumentCommand) -> Result<DocumentResponse> {
    let mut path = String::new();
    file.take(REQUEST_LIMIT).read_to_string(&mut path)?;
    let mut stream = UnixStream::connect(Path::new(&path))?;
    verify_peer(&stream)?;
    let recovery = match &query {
        DocumentCommand::Session(SessionRequest::RequestWhiteboardSession { .. }) => {
            Some("check the pending requests in Scratchpad before retrying")
        }
        DocumentCommand::Session(SessionRequest::SubmitWhiteboardSuggestion { .. }) => Some(
            "retry the suggestion with the original idempotency key while the session is active",
        ),
        DocumentCommand::Session(SessionRequest::ApplyWhiteboardEdit { .. }) => Some(
            "retry the edit with the original patch, revision, and idempotency key while the session is active",
        ),
        DocumentCommand::Session(SessionRequest::WhiteboardAssignment {
            reply: Some(_), ..
        }) => Some(
            "retry the same assignment reply with its original idempotency key while the session is active",
        ),
        DocumentCommand::Write(_)
        | DocumentCommand::TextBlock(
            TextBlockCommand::Create { .. } | TextBlockCommand::Update { .. },
        ) => Some("retry with the original idempotency key"),
        DocumentCommand::BlockStructure(command) if command.is_write() => {
            Some("retry with the original idempotency key")
        }
        DocumentCommand::Apply(command) if command.is_write() => {
            Some("retry with the original idempotency key")
        }
        DocumentCommand::History(command) if command.is_write() => {
            Some("retry with the original idempotency key")
        }
        DocumentCommand::Whiteboard(command) if command.is_write() => {
            Some("retry with the original idempotency key")
        }
        DocumentCommand::Deletion(DocumentDeletion::ConfirmDocumentDeletion { .. }) => {
            Some("retry with the original idempotency key")
        }
        DocumentCommand::Tab(_) => {
            Some("inspect the current state with sp doc get before retrying")
        }
        DocumentCommand::Theme(ThemeRequest::SetTheme { .. }) => {
            Some("inspect the saved selection with sp theme get before retrying")
        }
        DocumentCommand::Preferences(
            PreferenceRequest::SetPreference { .. } | PreferenceRequest::ResetPreference { .. },
        ) => Some("inspect the saved value with sp prefs get <name> before retrying"),
        DocumentCommand::Keybindings(
            KeybindingRequest::SetKeybinding { .. } | KeybindingRequest::ResetKeybinding { .. },
        ) => Some("inspect the saved shortcut with sp keybind get <action> before retrying"),
        _ => None,
    };
    let response: Result<DocumentResponse> = write_frame(
        &mut stream,
        &DocumentRequest {
            version: VERSION,
            query,
        },
    )
    .and_then(|()| read_frame(stream, RESPONSE_LIMIT));
    let response = match response {
        Ok(response) => response,
        Err(error) => {
            return match recovery {
                Some(recovery) => Ok(DocumentResponse::error(
                    "unknown_outcome",
                    format!("the write may have committed; {recovery} ({error:#})"),
                )),
                None => Err(error),
            };
        }
    };
    if response.version != VERSION {
        return Ok(DocumentResponse::error(
            "unsupported_version",
            "Scratchpad CLI and workspace owner use different protocol versions",
        ));
    }
    Ok(response)
}

fn serve(mut stream: UnixStream, send: &async_channel::Sender<LiveQuery>) -> Result<()> {
    verify_peer(&stream)?;
    let request: DocumentRequest = read_frame(&stream, REQUEST_LIMIT)?;
    if request.version != VERSION {
        return write_frame(
            &mut stream,
            &DocumentResponse::error(
                "unsupported_version",
                "Scratchpad CLI and workspace owner use different protocol versions",
            ),
        );
    }
    let DocumentRequest { query, .. } = request;
    let (reply, receive) = mpsc::sync_channel(1);
    send.try_send(LiveQuery { query, reply })
        .map_err(|_| anyhow!("workspace query queue is unavailable"))?;
    let response = receive.recv_timeout(TIMEOUT)?;
    let mut buffer = serde_json::to_vec(&response)?;
    if buffer.len() as u64 >= RESPONSE_LIMIT {
        return write_frame(
            &mut stream,
            &DocumentResponse::error(
                "response_too_large",
                "the result exceeds the live response limit; narrow the request and retry",
            ),
        );
    }
    buffer.push(b'\n');
    stream.write_all(&buffer)?;
    Ok(())
}

fn verify_peer(stream: &UnixStream) -> Result<()> {
    anyhow::ensure!(
        getpeereid(stream)?.0 == geteuid(),
        "workspace socket peer is not the current user"
    );
    stream.set_read_timeout(Some(TIMEOUT))?;
    stream.set_write_timeout(Some(TIMEOUT))?;
    Ok(())
}

fn write_frame<T: Serialize>(stream: &mut UnixStream, value: &T) -> Result<()> {
    let mut buffer = serde_json::to_vec(value)?;
    buffer.push(b'\n');
    stream.write_all(&buffer)?;
    Ok(())
}

fn read_frame<T: DeserializeOwned>(stream: impl Read, limit: u64) -> Result<T> {
    let mut buffer = Vec::new();
    BufReader::new(stream.take(limit)).read_until(b'\n', &mut buffer)?;
    if buffer.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "incomplete or oversized workspace message",
        )
        .into());
    }
    serde_json::from_slice(&buffer).context("invalid workspace message")
}
