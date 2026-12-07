use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    calculation::{CalculationFinding, inspect_calculations, supports_calculations},
    editor_preferences::EditorPreferences,
    language::detect_syntax,
    store::Store,
    workspace::{DocumentResponse, DocumentResult, TEXT_LIMIT, parse_id},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum DiagnosticsRequest {
    DetectSyntax { document: String, block: String },
    CalculateBlock { document: String, block: String },
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum DiagnosticsReport {
    Syntax {
        id: String,
        label: String,
        manual: bool,
    },
    Calculations {
        enabled: bool,
        supported: bool,
        results: Vec<CalculationFinding>,
        truncated: bool,
    },
}

impl DiagnosticsRequest {
    pub(crate) fn execute(
        self,
        store: &Store,
        rates: Arc<HashMap<String, f64>>,
    ) -> Result<DocumentResponse> {
        let (document, block, calculate) = match self {
            Self::DetectSyntax { document, block } => (document, block, false),
            Self::CalculateBlock { document, block } => (document, block, true),
        };
        let (Some(document_id), Some(block_id)) =
            (parse_id(&document, "doc_"), parse_id(&block, "blk_"))
        else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a document ID and Block ID",
            ));
        };
        let Some(snapshot) = store.get_text_block(document_id, block_id)? else {
            return Ok(DocumentResponse::error(
                "not_found",
                "text Block not found in this document",
            ));
        };
        if snapshot.body.len() > TEXT_LIMIT {
            return Ok(DocumentResponse::error(
                "input_too_large",
                "inspect a text Block of at most 1 MiB",
            ));
        }
        let syntax = snapshot
            .manual_syntax
            .unwrap_or_else(|| detect_syntax(&snapshot.body));
        let diagnostics = if calculate {
            let enabled = EditorPreferences::load(store)?.calculations;
            let supported = supports_calculations(syntax.id);
            let (results, truncated) = if enabled && supported {
                let Some(results) = inspect_calculations(&snapshot.body, rates) else {
                    return Ok(DocumentResponse::error(
                        "calculation_timeout",
                        "inspect a smaller Block or simplify its formulas",
                    ));
                };
                results
            } else {
                (Vec::new(), false)
            };
            DiagnosticsReport::Calculations {
                enabled,
                supported,
                results,
                truncated,
            }
        } else {
            DiagnosticsReport::Syntax {
                id: syntax.id.to_owned(),
                label: syntax.label.to_owned(),
                manual: snapshot.manual_syntax.is_some(),
            }
        };
        Ok(DocumentResponse::new(DocumentResult::Diagnostics {
            diagnostics,
        }))
    }
}
