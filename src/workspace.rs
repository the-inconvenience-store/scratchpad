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
    documents::Document,
    store::{DocumentCreation, Store, StoreError, TextBlockError},
};

const TIMEOUT: Duration = Duration::from_secs(3);
const REQUEST_LIMIT: u64 = 8 * 1024 * 1024;
pub(crate) const TEXT_LIMIT: usize = 1024 * 1024;
const RESPONSE_LIMIT: u64 = 16 * 1024 * 1024;
const VERSION: u32 = 1;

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
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum TextBlockCommand {
    GetTextBlock {
        document: String,
        block: String,
    },
    CreateTextBlock {
        document: String,
        key: String,
        body: String,
    },
}

impl TextBlockCommand {
    pub(crate) fn resolve_live(
        &self,
        store: &Store,
        active_document: i64,
        blocks: &[crate::model::Block],
    ) -> Option<DocumentResponse> {
        let Self::GetTextBlock { document, block } = self else {
            return None;
        };
        if parse_id(document, "doc_") != Some(active_document) {
            return None;
        }
        let id = parse_id(block, "blk_")?;
        Some(match store.live_text_block_row(id) {
            Ok(row) => {
                let body = row
                    .and_then(|row| {
                        blocks.iter().find(|block| {
                            block.id == Some(row) && block.kind == crate::model::BlockKind::Text
                        })
                    })
                    .map(|block| block.body.clone());
                text_block_response(block.clone(), body)
            }
            Err(error) => DocumentResponse::error("workspace_error", error.to_string()),
        })
    }

    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
        let result = match self {
            Self::GetTextBlock { document, block } => {
                let (Some(document), Some(id)) =
                    (parse_id(&document, "doc_"), parse_id(&block, "blk_"))
                else {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "provide a document ID and Block ID",
                    ));
                };
                return Ok(text_block_response(
                    block,
                    store.get_text_block(document, id)?,
                ));
            }
            Self::CreateTextBlock {
                document,
                key,
                body,
            } => {
                let Some(document) = parse_id(&document, "doc_") else {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "provide a document ID",
                    ));
                };
                if key.trim().is_empty() || key.len() > 128 {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "provide a nonempty idempotency key of at most 128 bytes",
                    ));
                }
                if body.len() > TEXT_LIMIT || crate::model::contains_block_marker(&body) {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "text must fit in 1 MiB and must not contain the reserved U+2063 Block separator",
                    ));
                }
                match store.create_text_block(document, &key, &body)? {
                    Ok(id) => DocumentResult::BlockCreated {
                        block: format!("blk_{id}"),
                    },
                    Err(TextBlockError::NotFound) => {
                        return Ok(DocumentResponse::error(
                            "not_found",
                            "target document not found",
                        ));
                    }
                    Err(TextBlockError::OpenDocument) => {
                        return Ok(DocumentResponse::error(
                            "busy",
                            "close the target document tab before creating a Block",
                        ));
                    }
                    Err(TextBlockError::IdempotencyMismatch) => {
                        return Ok(DocumentResponse::error(
                            "idempotency_mismatch",
                            "the key was used to create a Block with different text or in a different document",
                        ));
                    }
                }
            }
        };
        Ok(DocumentResponse::new(result))
    }
}

fn text_block_response(block: String, body: Option<String>) -> DocumentResponse {
    match body {
        Some(body) => DocumentResponse::new(DocumentResult::Text { block, body }),
        None => {
            DocumentResponse::error("not_found", "text Block not found in the selected document")
        }
    }
}

fn parse_id(value: &str, prefix: &str) -> Option<i64> {
    let id: i64 = value.strip_prefix(prefix)?.parse().ok()?;
    (id > 0).then_some(id)
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum DocumentCommand {
    Read(DocumentQuery),
    Write(DocumentWrite),
    TextBlock(TextBlockCommand),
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
    List { documents: Vec<DocumentSummary> },
    One { document: DocumentSummary },
    Text { block: String, body: String },
    BlockCreated { block: String },
    Error { error: QueryError },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct DocumentResponse {
    version: u32,
    #[serde(flatten)]
    pub result: DocumentResult,
}

#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub(crate) struct QueryError {
    code: String,
    pub message: String,
}

impl DocumentResponse {
    fn new(result: DocumentResult) -> Self {
        Self {
            version: VERSION,
            result,
        }
    }

    pub fn error(code: &'static str, message: impl Into<String>) -> Self {
        Self::new(DocumentResult::Error {
            error: QueryError {
                code: code.to_owned(),
                message: message.into(),
            },
        })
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
        let Self::Create { key, mut title } = self;
        if key.trim().is_empty() || key.len() > 128 {
            return Err("provide a nonempty idempotency key of at most 128 bytes");
        }
        if let Some(title) = &mut title {
            let trimmed = title.trim();
            if trimmed.is_empty() || trimmed.len() > 512 {
                return Err("provide a nonempty title of at most 512 bytes");
            }
            if trimmed.len() != title.len() {
                *title = trimmed.to_owned();
            }
        }
        Ok(Self::Create { key, title })
    }

    pub fn execute(self, store: &Store) -> Result<(DocumentResponse, Option<Document>)> {
        let Self::Create { key, title } = match self.normalize() {
            Ok(write) => write,
            Err(message) => return Ok((DocumentResponse::error("invalid_input", message), None)),
        };
        let (summary, new_document) = match store.create_document_for_cli(&key, title.as_deref()) {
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
            Err(StoreError::IdempotencyMismatch) => {
                return Ok((
                    DocumentResponse::error(
                        "idempotency_mismatch",
                        StoreError::IdempotencyMismatch.to_string(),
                    ),
                    None,
                ));
            }
            Err(error) => return Err(error.into()),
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
        match self.lock()? {
            WorkspaceAccess::Owned(owner) => {
                let store = owner.open_store()?;
                match command {
                    DocumentCommand::Read(query) => query.resolve_stored(&store),
                    DocumentCommand::Write(write) => {
                        write.execute(&store).map(|(response, _)| response)
                    }
                    DocumentCommand::TextBlock(command) => command.execute(&store),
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
    let is_write = matches!(
        &query,
        DocumentCommand::Write(_)
            | DocumentCommand::TextBlock(TextBlockCommand::CreateTextBlock { .. })
    );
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
        Err(error) if is_write => {
            return Ok(DocumentResponse::error(
                "unknown_outcome",
                format!(
                    "the write may have committed; retry with the original idempotency key ({error:#})"
                ),
            ));
        }
        Err(error) => return Err(error),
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
