use std::ffi::OsString;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    documents::Document,
    model::Block,
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult, parse_id},
};

const DEFAULT_LIMIT: usize = 25;
const MAX_LIMIT: usize = 100;
const MAX_QUERY_BYTES: usize = 256;

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum SearchRequest {
    SearchText {
        query: String,
        document: Option<String>,
        limit: usize,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SearchHit {
    pub document: String,
    pub block: String,
    pub snippet: String,
    pub match_bytes: [usize; 2],
    pub leading_truncated: bool,
    pub trailing_truncated: bool,
}

impl SearchHit {
    pub(crate) fn at(
        document: i64,
        block: i64,
        body: &str,
        found: usize,
        query_len: usize,
    ) -> Self {
        let start = body.ceil_char_boundary(found.saturating_sub(96));
        let end = body.floor_char_boundary((found + query_len + 96).min(body.len()));
        Self {
            document: format!("doc_{document}"),
            block: format!("blk_{block}"),
            snippet: body[start..end].to_owned(),
            match_bytes: [found - start, found - start + query_len],
            leading_truncated: start != 0,
            trailing_truncated: end != body.len(),
        }
    }
}

pub(crate) struct SearchOverlay {
    pub document: i64,
    pub hits: Vec<SearchHit>,
    pub truncated: bool,
}

fn scope(document: Option<&str>) -> Option<Option<i64>> {
    match document {
        None => Some(None),
        Some(id) => parse_id(id, "doc_").map(Some),
    }
}

fn valid(query: &str, limit: usize) -> bool {
    !query.is_empty() && query.len() <= MAX_QUERY_BYTES && (1..=MAX_LIMIT).contains(&limit)
}

impl SearchRequest {
    fn reads_document(&self, active: i64) -> bool {
        let Self::SearchText {
            query,
            document,
            limit,
        } = self;
        valid(query, *limit)
            && scope(document.as_deref())
                .is_some_and(|document| document.is_none_or(|id| id == active))
    }

    pub(crate) fn capture_active(
        &self,
        store: &Store,
        active: &Document,
        blocks: &[Block],
    ) -> Result<Option<SearchOverlay>, StoreError> {
        let Self::SearchText { query, limit, .. } = self;
        if self.reads_document(active.public_id) {
            store
                .search_live_text(query, active, blocks, *limit)
                .map(Some)
        } else {
            Ok(None)
        }
    }

    pub(crate) fn execute(
        self,
        store: &Store,
        live: Option<SearchOverlay>,
    ) -> Result<DocumentResponse> {
        let Self::SearchText {
            query,
            document,
            limit,
        } = self;
        if !valid(&query, limit) {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a nonempty query of at most 256 bytes and a limit from 1 to 100",
            ));
        }
        let Some(document) = scope(document.as_deref()) else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "use a document ID from sp doc list",
            ));
        };
        let Some((matches, truncated)) = store.search_text(&query, document, limit, live)? else {
            return Ok(DocumentResponse::error(
                "not_found",
                "document not found; see sp doc list",
            ));
        };
        Ok(DocumentResponse::new(DocumentResult::Search {
            matches,
            truncated,
        }))
    }
}

pub(crate) fn parse_search(args: &[OsString]) -> Option<SearchRequest> {
    let mut args = args.iter();
    let (mut query, mut document, mut limit) = (None, None, None);
    let mut json = false;
    while let Some(arg) = args.next() {
        match arg.to_str()? {
            "--doc" if document.is_none() => document = Some(args.next()?.to_str()?.to_owned()),
            "--limit" if limit.is_none() => limit = Some(args.next()?.to_str()?.parse().ok()?),
            "--json" if !json => json = true,
            "--" if query.is_none() => {
                query = Some(args.next()?.to_str()?.to_owned());
                if args.next().is_some() {
                    return None;
                }
            }
            query_text if query.is_none() && !query_text.starts_with('-') => {
                query = Some(query_text.to_owned())
            }
            _ => return None,
        }
    }
    let query = query?;
    let limit = limit.unwrap_or(DEFAULT_LIMIT);
    if !valid(&query, limit) || scope(document.as_deref()).is_none() {
        return None;
    }
    Some(SearchRequest::SearchText {
        query,
        document,
        limit,
    })
}
