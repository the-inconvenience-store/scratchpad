use std::ffi::OsString;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    store::Store,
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
    pub(crate) fn reads_document(&self, active: i64) -> bool {
        let Self::SearchText {
            query,
            document,
            limit,
        } = self;
        valid(query, *limit)
            && scope(document.as_deref())
                .is_some_and(|document| document.is_none_or(|id| id == active))
    }

    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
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
        let Some((matches, truncated)) = store.search_text(&query, document, limit)? else {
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
