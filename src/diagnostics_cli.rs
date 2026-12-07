use std::{collections::HashMap, ops::Range, sync::Arc};

use anyhow::Result;
use os_spellcheck::SpellChecker;
use serde::{Deserialize, Serialize};

use crate::{
    calculation::{
        CalculationFinding, CalculationInspectionError, MAX_CLI_FORMULA_BYTES,
        inspect_calculations, saved_spelling_exclusions, supports_calculations,
    },
    editor_preferences::EditorPreferences,
    language::detect_syntax,
    spellcheck::{SpellingExclusions, misspellings, supports_spellcheck},
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult, TEXT_LIMIT, parse_id},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum DiagnosticsRequest {
    DetectSyntax { document: String, block: String },
    CalculateBlock { document: String, block: String },
    SpellcheckBlock { document: String, block: String },
}

#[derive(Clone, Copy)]
pub(crate) enum DiagnosticsKind {
    Syntax,
    Calculations,
    Spellcheck,
}

impl DiagnosticsKind {
    pub(crate) fn request(self, document: String, block: String) -> DiagnosticsRequest {
        match self {
            Self::Syntax => DiagnosticsRequest::DetectSyntax { document, block },
            Self::Calculations => DiagnosticsRequest::CalculateBlock { document, block },
            Self::Spellcheck => DiagnosticsRequest::SpellcheckBlock { document, block },
        }
    }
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
    Spellcheck {
        enabled: bool,
        supported: bool,
        results: Vec<SpellingFinding>,
        truncated: bool,
        calculation_exclusions_complete: bool,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SpellingFinding {
    range_bytes: [usize; 2],
}

// Internal IPC result. Only the requesting CLI process invokes NSSpellChecker,
// on its own main thread, so an inspection cannot block the GUI event loop.
#[derive(Serialize, Deserialize)]
pub(crate) struct SpellingInput {
    body: String,
    excluded: Vec<Range<usize>>,
    calculation_exclusions_complete: bool,
}

impl SpellingInput {
    pub(crate) fn check(self) -> DocumentResponse {
        const MAX_FINDINGS: usize = 100;
        let excluded = SpellingExclusions::new(self.excluded);
        let mut ranges = misspellings(&SpellChecker::new(), &self.body, 0, &excluded);
        let results = ranges
            .by_ref()
            .take(MAX_FINDINGS)
            .map(|range| SpellingFinding {
                range_bytes: [range.start, range.end],
            })
            .collect();
        let truncated = ranges.next().is_some();
        report(DiagnosticsReport::Spellcheck {
            enabled: true,
            supported: true,
            results,
            truncated,
            calculation_exclusions_complete: self.calculation_exclusions_complete,
        })
    }
}

fn report(diagnostics: DiagnosticsReport) -> DocumentResponse {
    DocumentResponse::new(DocumentResult::Diagnostics { diagnostics })
}

fn calculation_error(error: CalculationInspectionError) -> DocumentResponse {
    match error {
        CalculationInspectionError::Timeout => DocumentResponse::error(
            "calculation_timeout",
            "inspect a smaller Block or simplify its formulas",
        ),
        CalculationInspectionError::FormulaTooLong => DocumentResponse::error(
            "input_too_large",
            format!(
                "split formulas longer than {MAX_CLI_FORMULA_BYTES} bytes into smaller formulas"
            ),
        ),
    }
}

impl DiagnosticsRequest {
    pub(crate) fn execute(
        self,
        store: &Store,
        rates: Arc<HashMap<String, f64>>,
    ) -> Result<DocumentResponse> {
        let (document, block, kind) = match self {
            Self::DetectSyntax { document, block } => (document, block, DiagnosticsKind::Syntax),
            Self::CalculateBlock { document, block } => {
                (document, block, DiagnosticsKind::Calculations)
            }
            Self::SpellcheckBlock { document, block } => {
                (document, block, DiagnosticsKind::Spellcheck)
            }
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
        let diagnostics = match kind {
            DiagnosticsKind::Calculations => {
                let enabled = EditorPreferences::load(store)?.calculations;
                let supported = supports_calculations(syntax.id);
                let (results, truncated) = if enabled && supported {
                    match inspect_calculations(&snapshot.body, syntax.id, rates) {
                        Ok(results) => results,
                        Err(error) => return Ok(calculation_error(error)),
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
            }
            DiagnosticsKind::Syntax => DiagnosticsReport::Syntax {
                id: syntax.id.to_owned(),
                label: syntax.label.to_owned(),
                manual: snapshot.manual_syntax.is_some(),
            },
            DiagnosticsKind::Spellcheck => {
                let preferences = EditorPreferences::load(store)?;
                let supported = supports_spellcheck(syntax.id);
                if preferences.spellcheck && supported {
                    let (excluded, calculation_exclusions_complete) = if preferences.calculations {
                        saved_spelling_exclusions(&snapshot.body, rates)
                    } else {
                        (Vec::new(), true)
                    };
                    return Ok(DocumentResponse::new(DocumentResult::SpellingInput {
                        spelling_input: SpellingInput {
                            body: snapshot.body,
                            excluded,
                            calculation_exclusions_complete,
                        },
                    }));
                }
                DiagnosticsReport::Spellcheck {
                    enabled: preferences.spellcheck,
                    supported,
                    results: Vec::new(),
                    truncated: false,
                    calculation_exclusions_complete: true,
                }
            }
        };
        Ok(report(diagnostics))
    }
}
