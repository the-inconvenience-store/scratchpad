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
    RearrangeBlock {
        document: String,
        block: String,
        revision: String,
        key: String,
        action: Arrangement<String>,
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

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct BlockSplit {
    pub block: String,
    pub new_block: String,
    pub revision: String,
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Arrangement<T> {
    Split { offset: usize },
    Before(T),
    After(T),
}

pub(crate) struct Rearrangement<'a> {
    pub document: i64,
    pub block: i64,
    pub expected: i64,
    pub key: &'a str,
    pub action: Arrangement<i64>,
}

impl Rearrangement<'_> {
    pub(crate) fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        let (operation, parameter) = match self.action {
            Arrangement::Split { offset } => ("split_block", offset as u64),
            Arrangement::Before(other) => ("move_block_before", other as u64),
            Arrangement::After(other) => ("move_block_after", other as u64),
        };
        hash.update(operation);
        for value in [self.document, self.block, self.expected] {
            hash.update(value.to_be_bytes());
        }
        hash.update(parameter.to_be_bytes());
        hash.finalize().into()
    }
}

pub(crate) enum PublishedStructure {
    Delete {
        row: i64,
    },
    Split {
        row: i64,
        new_row: i64,
        offset: usize,
    },
    Move {
        row: i64,
        neighbor_row: i64,
        after: bool,
    },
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
    Arrange(Rearrangement<'a>),
}

impl BlockStructureCommand {
    pub(crate) fn is_write(&self) -> bool {
        matches!(
            self,
            Self::ConfirmBlockDeletion { .. } | Self::RearrangeBlock { .. }
        )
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
            Self::RearrangeBlock {
                document,
                block,
                revision,
                key,
                action,
            } => {
                let (document, block) = (document_id(document)?, block_id(block)?);
                if key.trim().is_empty() || key.len() > 128 {
                    return Err("provide a nonempty idempotency key of at most 128 bytes");
                }
                let expected = parse_revision(revision, document)
                    .ok_or("provide the document revision from sp block list")?;
                let action = match action {
                    Arrangement::Split { offset } => Arrangement::Split { offset: *offset },
                    Arrangement::Before(other) => Arrangement::Before(block_id(other)?),
                    Arrangement::After(other) => Arrangement::After(block_id(other)?),
                };
                if matches!(action, Arrangement::Before(other) | Arrangement::After(other) if other == block)
                {
                    return Err("position a Block relative to a different Block");
                }
                BlockStructureRequest::Arrange(Rearrangement {
                    document,
                    block,
                    expected,
                    key,
                    action,
                })
            }
        })
    }
}

impl BlockStructureRequest<'_> {
    pub(crate) fn document_to_settle(&self) -> Option<i64> {
        match self {
            Self::List { document } | Self::Delete { document, .. } => Some(*document),
            Self::Arrange(request) => Some(request.document),
            Self::Preview { .. } => None,
        }
    }

    pub(crate) fn prior(&self, store: &Store) -> Result<Option<DocumentResponse>> {
        if let Self::Arrange(request) = self {
            return Ok(store.block_structure_receipt(request.key, &request.fingerprint())?);
        }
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

    pub(crate) fn execute(
        self,
        store: &Store,
    ) -> Result<(DocumentResponse, Option<PublishedStructure>)> {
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
                let (response, row) = store.delete_block(
                    document,
                    block,
                    expected,
                    key,
                    &delete_fingerprint(document, block, expected),
                )?;
                return Ok((response, row.map(|row| PublishedStructure::Delete { row })));
            }
            Self::Arrange(request) => return Ok(store.rearrange_block(request)?),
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
        (command @ ("split" | "move"), [block, options @ ..]) => {
            let mut revision = None;
            let mut key = None;
            let mut action = None;
            let mut options = options.iter();
            while let Some(flag) = options.next() {
                match (command, flag.to_str()?) {
                    (_, "--if-revision") if revision.is_none() => {
                        revision = Some(options.next()?.to_str()?.to_owned())
                    }
                    (_, "--idempotency-key") if key.is_none() => {
                        key = Some(options.next()?.to_str()?.to_owned())
                    }
                    ("split", "--at-byte") if action.is_none() => {
                        action = Some(Arrangement::Split {
                            offset: options.next()?.to_str()?.parse().ok()?,
                        })
                    }
                    ("move", "--before") if action.is_none() => {
                        action = Some(Arrangement::Before(options.next()?.to_str()?.to_owned()))
                    }
                    ("move", "--after") if action.is_none() => {
                        action = Some(Arrangement::After(options.next()?.to_str()?.to_owned()))
                    }
                    _ => return None,
                }
            }
            BlockStructureCommand::RearrangeBlock {
                document,
                block: block.to_str()?.to_owned(),
                revision: revision?,
                key: key?,
                action: action?,
            }
        }
        _ => return None,
    };
    Some(DocumentCommand::BlockStructure(request))
}
