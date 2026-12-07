use std::{borrow::Cow, collections::HashMap, ops::Range, sync::Arc};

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
    spellcheck::{misspellings, supports_spellcheck},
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
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SpellingFinding {
    range_bytes: [usize; 2],
}

pub(crate) enum PreparedDiagnostics {
    Report(DiagnosticsReport),
    Error {
        code: &'static str,
        message: Cow<'static, str>,
    },
    Spellcheck {
        body: String,
        excluded: Vec<Range<usize>>,
    },
}

impl PreparedDiagnostics {
    fn error(code: &'static str, message: impl Into<Cow<'static, str>>) -> Self {
        Self::Error {
            code,
            message: message.into(),
        }
    }

    // Called by the standalone CLI or by the live owner on GPUI's foreground executor.
    pub(crate) fn finish(self) -> DocumentResponse {
        match self {
            Self::Report(diagnostics) => report(diagnostics),
            Self::Error { code, message } => DocumentResponse::error(code, message),
            Self::Spellcheck { body, excluded } => {
                const MAX_FINDINGS: usize = 100;
                let mut ranges = misspellings(&SpellChecker::new(), &body, 0, &excluded);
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
                })
            }
        }
    }
}

fn report(diagnostics: DiagnosticsReport) -> DocumentResponse {
    DocumentResponse::new(DocumentResult::Diagnostics { diagnostics })
}

fn calculation_error(error: CalculationInspectionError) -> PreparedDiagnostics {
    match error {
        CalculationInspectionError::Timeout => PreparedDiagnostics::error(
            "calculation_timeout",
            "inspect a smaller Block or simplify its formulas",
        ),
        CalculationInspectionError::FormulaTooLong => PreparedDiagnostics::error(
            "input_too_large",
            format!(
                "split formulas longer than {MAX_CLI_FORMULA_BYTES} bytes into smaller formulas"
            ),
        ),
    }
}

impl DiagnosticsRequest {
    pub(crate) fn prepare(
        self,
        store: &Store,
        rates: Arc<HashMap<String, f64>>,
    ) -> Result<PreparedDiagnostics> {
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
            return Ok(PreparedDiagnostics::error(
                "invalid_input",
                "provide a document ID and Block ID",
            ));
        };
        let snapshot = match store.get_text_block_bounded(document_id, block_id, Some(TEXT_LIMIT)) {
            Ok(Some(snapshot)) => snapshot,
            Ok(None) => {
                return Ok(PreparedDiagnostics::error(
                    "not_found",
                    "text Block not found in this document",
                ));
            }
            Err(StoreError::TextBlockTooLarge) => {
                return Ok(PreparedDiagnostics::error(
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
                    let excluded = if preferences.calculations {
                        match saved_spelling_exclusions(&snapshot.body, rates) {
                            Ok(excluded) => excluded,
                            Err(error) => return Ok(calculation_error(error)),
                        }
                    } else {
                        Vec::new()
                    };
                    return Ok(PreparedDiagnostics::Spellcheck {
                        body: snapshot.body,
                        excluded,
                    });
                }
                DiagnosticsReport::Spellcheck {
                    enabled: preferences.spellcheck,
                    supported,
                    results: Vec::new(),
                    truncated: false,
                }
            }
        };
        Ok(PreparedDiagnostics::Report(diagnostics))
    }
}
