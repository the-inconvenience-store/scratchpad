use std::ffi::OsString;

use anyhow::Result;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    store::Store,
    workspace::{DocumentCommand, DocumentResponse, DocumentResult, parse_id, parse_revision},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum BlockStructureCommand {
    ListBlocks {
        document: String,
    },
    PreviewBlockDeletion {
        document: String,
        block: String,
    },
    ConfirmBlockDeletion {
        document: String,
        block: String,
        revision: String,
        key: String,
    },
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct BlockCatalog {
    pub document: String,
    pub revision: String,
    pub blocks: Vec<CatalogBlock>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct CatalogBlock {
    pub id: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct BlockDeletion {
    pub document: String,
    pub block: String,
    pub kind: String,
    pub revision: String,
}

pub(crate) enum BlockStructureRequest<'a> {
    List {
        document: i64,
    },
    Preview {
        document: i64,
        block: i64,
    },
    Delete {
        document: i64,
        block: i64,
        expected: i64,
        key: &'a str,
    },
}

impl BlockStructureCommand {
    pub(crate) fn is_write(&self) -> bool {
        matches!(self, Self::ConfirmBlockDeletion { .. })
    }

    pub(crate) fn prepare(&self) -> Result<BlockStructureRequest<'_>, &'static str> {
        let document_id =
            |value: &str| parse_id(value, "doc_").ok_or("provide a document ID from sp doc list");
        let block_id =
            |value: &str| parse_id(value, "blk_").ok_or("provide a Block ID from sp block list");
        Ok(match self {
            Self::ListBlocks { document } => BlockStructureRequest::List {
                document: document_id(document)?,
            },
            Self::PreviewBlockDeletion { document, block } => BlockStructureRequest::Preview {
                document: document_id(document)?,
                block: block_id(block)?,
            },
            Self::ConfirmBlockDeletion {
                document,
                block,
                revision,
                key,
            } => {
                let document = document_id(document)?;
                if key.trim().is_empty() || key.len() > 128 {
                    return Err("provide a nonempty idempotency key of at most 128 bytes");
                }
                let expected = parse_revision(revision, document)
                    .ok_or("provide the revision from the deletion preview")?;
                BlockStructureRequest::Delete {
                    document,
                    block: block_id(block)?,
                    expected,
                    key,
                }
            }
        })
    }
}

impl BlockStructureRequest<'_> {
    pub(crate) fn document_to_settle(&self) -> Option<i64> {
        match self {
            Self::List { document } | Self::Delete { document, .. } => Some(*document),
            Self::Preview { .. } => None,
        }
    }

    pub(crate) fn prior(&self, store: &Store) -> Result<Option<DocumentResponse>> {
        let Self::Delete {
            document,
            block,
            expected,
            key,
        } = self
        else {
            return Ok(None);
        };
        Ok(
            store
                .block_structure_receipt(key, &delete_fingerprint(*document, *block, *expected))?,
        )
    }

    pub(crate) fn execute(self, store: &Store) -> Result<(DocumentResponse, Option<i64>)> {
        let response = match self {
            Self::List { document } => store
                .block_catalog(document)?
                .map_or_else(missing_document, |catalog| {
                    DocumentResponse::new(DocumentResult::BlockCatalog(catalog))
                }),
            Self::Preview { document, block } => store
                .block_deletion_preview(document, block)?
                .map_or_else(missing_block, |deletion| {
                    DocumentResponse::new(DocumentResult::BlockDeletionPreview { deletion })
                }),
            Self::Delete {
                document,
                block,
                expected,
                key,
            } => {
                return Ok(store.delete_block(
                    document,
                    block,
                    expected,
                    key,
                    &delete_fingerprint(document, block, expected),
                )?);
            }
        };
        Ok((response, None))
    }
}

fn delete_fingerprint(document: i64, block: i64, expected: i64) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(b"delete_block");
    for value in [document, block, expected] {
        hash.update(value.to_be_bytes());
    }
    hash.finalize().into()
}

pub(crate) fn missing_document() -> DocumentResponse {
    DocumentResponse::error("not_found", "document not found; see sp doc list")
}

pub(crate) fn missing_block() -> DocumentResponse {
    DocumentResponse::error(
        "not_found",
        "Block not found in this document; see sp block list",
    )
}

pub(crate) fn parse_cli(args: &[OsString]) -> Option<DocumentCommand> {
    let [command, flag, document, rest @ ..] = args else {
        return None;
    };
    if flag != "--doc" {
        return None;
    }
    let document = document.to_str()?.to_owned();
    let rest = if rest.last().is_some_and(|arg| arg == "--json") {
        &rest[..rest.len() - 1]
    } else {
        rest
    };
    let request = match (command.to_str()?, rest) {
        ("list", []) => BlockStructureCommand::ListBlocks { document },
        ("delete", [block, options @ ..]) => {
            let block = block.to_str()?.to_owned();
            if matches!(options, [flag] if flag == "--dry-run") {
                BlockStructureCommand::PreviewBlockDeletion { document, block }
            } else {
                let mut confirm = false;
                let mut revision = None;
                let mut key = None;
                let mut options = options.iter();
                while let Some(flag) = options.next() {
                    match flag.to_str()? {
                        "--confirm" if !confirm => confirm = true,
                        "--if-revision" if revision.is_none() => {
                            revision = Some(options.next()?.to_str()?.to_owned())
                        }
                        "--idempotency-key" if key.is_none() => {
                            key = Some(options.next()?.to_str()?.to_owned())
                        }
                        _ => return None,
                    }
                }
                if !confirm {
                    return None;
                }
                BlockStructureCommand::ConfirmBlockDeletion {
                    document,
                    block,
                    revision: revision?,
                    key: key?,
                }
            }
        }
        _ => return None,
    };
    Some(DocumentCommand::BlockStructure(request))
}
