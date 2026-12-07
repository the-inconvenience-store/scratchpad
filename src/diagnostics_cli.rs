use std::{collections::HashMap, sync::Arc};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::{
    calculation::{
        CalculationFinding, CalculationInspectionError, MAX_CLI_FORMULA_BYTES,
        inspect_calculations, supports_calculations,
    },
    editor_preferences::EditorPreferences,
    language::detect_syntax,
    store::{Store, StoreError},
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
        let snapshot = match store.get_text_block_bounded(document_id, block_id, Some(TEXT_LIMIT)) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Ok(DocumentResponse::error(
                    "not_found",
                    "text Block not found in this document",
                ));
            }
            Err(StoreError::TextBlockTooLarge) => {
                return Ok(DocumentResponse::error(
                    "input_too_large",
                    "inspect a text Block of at most 1 MiB",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        let syntax = snapshot
            .manual_syntax
            .unwrap_or_else(|| detect_syntax(&snapshot.body));
        let diagnostics = if calculate {
            let enabled = EditorPreferences::load(store)?.calculations;
            let supported = supports_calculations(syntax.id);
            let (results, truncated) = if enabled && supported {
                match inspect_calculations(&snapshot.body, syntax.id, rates) {
                    Ok(results) => results,
                    Err(CalculationInspectionError::Timeout) => {
                        return Ok(DocumentResponse::error(
                            "calculation_timeout",
                            "inspect a smaller Block or simplify its formulas",
                        ));
                    }
                    Err(CalculationInspectionError::FormulaTooLong) => {
                        return Ok(DocumentResponse::error(
                            "input_too_large",
                            format!(
                                "split formulas longer than {MAX_CLI_FORMULA_BYTES} bytes into smaller formulas"
                            ),
                        ));
                    }
                }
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
