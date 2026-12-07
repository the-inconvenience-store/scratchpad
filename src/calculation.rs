use std::{
    cell::RefCell,
    collections::HashMap,
    error::Error,
    fmt,
    ops::Range,
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use anyhow::Result;
use fend_core::{
    Context as FendContext, ExchangeRateFnV2, ExchangeRateFnV2Options, FendResult, Interrupt as _,
};
use gpui::{App, BorrowAppContext as _, Context, Entity, Global, HighlightStyle, Task, Window};
use gpui_component::{
    ActiveTheme as _,
    input::{CompletionProvider, HoverProvider, InputState, Rope, RopeExt as _, TextDecoration},
};
use lsp_types::{
    CompletionContext, CompletionResponse, Hover, HoverContents, InlineCompletionContext,
    InlineCompletionItem, InlineCompletionResponse, MarkedString,
};

use crate::{
    app::Scratchpad,
    language::PLAIN_TEXT_ID,
    model::{Block, BlockKind, encode_for_editor, layouts},
};
use serde::{Deserialize, Serialize};

const MARKDOWN_ID: &str = "markdown";
pub(crate) const CALCULATION_DEBOUNCE: Duration = Duration::from_millis(220);

#[derive(Clone, Debug)]
pub struct CalculationState {
    pub enabled: bool,
    rates: Arc<HashMap<String, f64>>,
}

impl Global for CalculationState {}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct ProtectedResult {
    pub expression: Range<usize>,
    pub output: Range<usize>,
}

#[derive(Clone, Debug)]
pub(crate) struct CalculatedBlocks {
    pub blocks: Vec<Block>,
    pub document: String,
    pub results: Vec<ProtectedResult>,
    pub variables: Vec<Range<usize>>,
}

#[derive(Clone)]
struct CompletionState {
    enabled: bool,
    blocks: Vec<Block>,
    rates: Arc<HashMap<String, f64>>,
}

pub(crate) struct CalculationCompletionProvider {
    state: RefCell<CompletionState>,
}

impl CalculationCompletionProvider {
    pub(crate) fn new(
        enabled: bool,
        blocks: Vec<Block>,
        rates: Arc<HashMap<String, f64>>,
    ) -> Rc<Self> {
        Rc::new(Self {
            state: RefCell::new(CompletionState {
                enabled,
                blocks,
                rates,
            }),
        })
    }

    pub(crate) fn update(&self, enabled: bool, blocks: &[Block], rates: Arc<HashMap<String, f64>>) {
        let mut state = self.state.borrow_mut();
        state.enabled = enabled;
        state.blocks.clear();
        state.blocks.extend_from_slice(blocks);
        state.rates = rates;
    }
}

impl CompletionProvider for CalculationCompletionProvider {
    fn completions(
        &self,
        _: &Rope,
        _: usize,
        _: CompletionContext,
        _: &mut Window,
        _: &mut Context<InputState>,
    ) -> Task<Result<CompletionResponse>> {
        Task::ready(Ok(CompletionResponse::Array(Vec::new())))
    }

    fn inline_completion(
        &self,
        text: &Rope,
        offset: usize,
        _: InlineCompletionContext,
        _: &mut Window,
        _: &mut Context<InputState>,
    ) -> Task<Result<InlineCompletionResponse>> {
        let state = self.state.borrow();
        let suggestion = state.enabled.then(|| {
            calculation_suggestion(
                &text.to_string(),
                offset,
                &state.blocks,
                state.rates.clone(),
            )
        });
        let items = suggestion
            .flatten()
            .map(|insert_text| {
                vec![InlineCompletionItem {
                    insert_text,
                    filter_text: None,
                    range: None,
                    command: None,
                    insert_text_format: None,
                }]
            })
            .unwrap_or_default();
        Task::ready(Ok(InlineCompletionResponse::Array(items)))
    }

    fn inline_completion_debounce(&self) -> Duration {
        Duration::ZERO
    }

    fn is_completion_trigger(&self, _: usize, _: &str, _: &mut Context<InputState>) -> bool {
        false
    }
}

impl HoverProvider for CalculationCompletionProvider {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _: &mut Window,
        _: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let state = self.state.borrow();
        let hover = state.enabled.then(|| {
            let range = text.word_range(offset)?;
            let document = text.to_string();
            let (name, value) =
                variable_value_at(&document, &range, &state.blocks, state.rates.clone())?;
            Some(Hover {
                contents: HoverContents::Scalar(MarkedString::String(format!("{name} = {value}"))),
                range: None,
            })
        });
        Task::ready(Ok(hover.flatten()))
    }
}

#[derive(Clone, Debug)]
struct BlockCalculation {
    body: String,
    results: Vec<ProtectedResult>,
    variables: Vec<Range<usize>>,
}

#[derive(Clone, Debug)]
struct FormulaLine {
    expression: Range<usize>,
    existing_output: Option<Range<usize>>,
    line_end: usize,
    assignment: Option<String>,
    displays_result: bool,
}

#[derive(Clone)]
struct CachedExchangeRates {
    rates: Arc<HashMap<String, f64>>,
}

#[derive(Debug)]
struct RateUnavailable(String);

impl fmt::Display for RateUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "no cached exchange rate for {}", self.0)
    }
}

impl Error for RateUnavailable {}

impl ExchangeRateFnV2 for CachedExchangeRates {
    fn relative_to_base_currency(
        &self,
        currency: &str,
        _: &ExchangeRateFnV2Options,
    ) -> Result<f64, Box<dyn Error + Send + Sync + 'static>> {
        if let Some(rate) = self.rates.get(currency) {
            return Ok(*rate);
        }
        if self.rates.is_empty() && currency == "USD" {
            return Ok(1.0);
        }
        Err(Box::new(RateUnavailable(currency.to_owned())))
    }
}

pub fn install_calculations(enabled: bool, cx: &mut App) {
    cx.set_global(CalculationState {
        enabled,
        rates: Arc::new(HashMap::new()),
    });
}

pub fn set_calculations_enabled(enabled: bool, cx: &mut App) {
    cx.update_global::<CalculationState, _>(|state, _| state.enabled = enabled);
}

pub fn load_currency_rates(cx: &mut App) {
    cx.spawn(async move |cx| {
        let rates = cx
            .background_executor()
            .spawn(async { numbat_exchange_rates::fetch_exchange_rates() })
            .await;
        let Some(mut rates) = rates else {
            return;
        };
        rates.insert("EUR".to_owned(), 1.0);
        cx.update_global::<CalculationState, _>(|state, _| {
            state.rates = Arc::new(rates);
        });
    })
    .detach();
}

pub(crate) fn calculation_snapshot(cx: &App) -> (bool, Arc<HashMap<String, f64>>) {
    let state = cx.global::<CalculationState>();
    (state.enabled, state.rates.clone())
}

pub(crate) fn whiteboard_calculation_completion(
    body: &str,
    offset: usize,
    rates: Arc<HashMap<String, f64>>,
) -> Option<String> {
    let syntax = crate::language::detect_syntax(body).id;
    let blocks = [Block {
        id: None,
        kind: BlockKind::Text,
        body: body.to_owned(),
        syntax: syntax.to_owned(),
        syntax_manually_selected: false,
    }];
    calculation_suggestion(body, offset, &blocks, rates)
}

pub(crate) fn whiteboard_calculation_ranges(
    body: &str,
    rates: Arc<HashMap<String, f64>>,
) -> (Vec<ProtectedResult>, Vec<Range<usize>>) {
    let calculation = calculate_block(body, rates, &[]);
    (calculation.results, calculation.variables)
}

struct ApplyCalculation {
    editor: Entity<InputState>,
    replacements: Vec<(Range<usize>, String)>,
    selection: Range<usize>,
}

impl Scratchpad {
    pub(crate) fn schedule_calculations(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.sync_calculation_completion_provider(cx);
        self.calculation_task.take();
        if !self.calculations_enabled {
            self.clear_calculations(cx);
            return;
        }

        let blocks = self.blocks.clone();
        let rates = calculation_snapshot(cx).1;
        let known_results = self.calculation_results.clone();
        let whiteboard_rows = self.whiteboard_rows;
        self.calculation_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(CALCULATION_DEBOUNCE).await;
            let calculated = cx
                .background_executor()
                .spawn(async move {
                    calculate_blocks_with_results(&blocks, rates, &known_results, whiteboard_rows)
                })
                .await;

            let Some(apply) = this
                .update(cx, |this, cx| this.prepare_calculation(calculated, cx))
                .ok()
                .flatten()
            else {
                return;
            };

            let _ = cx.update(|window, cx| {
                apply.editor.update(cx, |editor, cx| {
                    editor.replace_ranges_in_own_undo_step(
                        apply
                            .replacements
                            .iter()
                            .rev()
                            .map(|(range, text)| (range.clone(), text.as_str())),
                        window,
                        cx,
                    );
                    editor.set_selected_range(apply.selection, cx);
                });
            });
        }));
    }

    pub(crate) fn sync_calculation_completion_provider(&self, cx: &App) {
        let (_, rates) = calculation_snapshot(cx);
        self.calculation_completion_provider
            .update(self.calculations_enabled, &self.blocks, rates);
    }

    fn prepare_calculation(
        &mut self,
        calculated: CalculatedBlocks,
        cx: &mut Context<Self>,
    ) -> Option<ApplyCalculation> {
        if !self.calculations_enabled
            || calculated.blocks.len() != self.blocks.len()
            || calculated
                .blocks
                .iter()
                .zip(&self.blocks)
                .any(|(calculated, current)| calculated.id != current.id)
        {
            return None;
        }

        let old_document = self.editor.read(cx).value().to_string();
        if old_document == calculated.document {
            self.calculation_results = calculated.results;
            self.calculation_variables = calculated.variables;
            self.refresh_calculation_decorations(cx);
            return None;
        }

        let old_selection = self.editor.read(cx).selected_range();
        let edit = document_edit(&old_document, &calculated.document);
        let selection = map_selection_after_edit(old_selection, &edit);
        let replacements: Vec<_> = self
            .blocks
            .iter()
            .zip(&calculated.blocks)
            .zip(&self.block_layouts)
            .filter(|((old, new), _)| old.kind == BlockKind::Text && old.body != new.body)
            .map(|((old, new), layout)| {
                let edit = document_edit(&old.body, &new.body);
                let start = layout.range.start;
                (
                    start + edit.old.start..start + edit.old.end,
                    new.body[edit.new].to_owned(),
                )
            })
            .collect();
        self.calculation_results = calculated.results;
        self.calculation_variables = calculated.variables;
        self.applying_calculation_update = !replacements.is_empty();
        self.refresh_calculation_decorations(cx);

        self.applying_calculation_update.then(|| ApplyCalculation {
            editor: self.editor.clone(),
            replacements,
            selection,
        })
    }

    pub(crate) fn refresh_calculation_decorations(&self, cx: &mut Context<Self>) {
        let variable_style = HighlightStyle {
            color: Some(cx.theme().primary),
            background_color: Some(cx.theme().primary.opacity(0.10)),
            ..Default::default()
        };
        let result_style = HighlightStyle {
            color: Some(cx.theme().success),
            background_color: Some(cx.theme().success.opacity(0.14)),
            ..Default::default()
        };
        let mut decorations =
            Vec::with_capacity(self.calculation_variables.len() + self.calculation_results.len());
        decorations.extend(
            self.calculation_variables
                .iter()
                .cloned()
                .map(|range| TextDecoration::new(range, variable_style)),
        );
        decorations.extend(
            self.calculation_results
                .iter()
                .map(|result| TextDecoration::new(result.output.clone(), result_style)),
        );
        self.calculation_decorations.set(decorations, cx);
    }

    pub(crate) fn clear_calculations(&mut self, cx: &mut Context<Self>) {
        self.calculation_task.take();
        self.calculation_results.clear();
        self.calculation_variables.clear();
        self.calculation_decorations.set(Vec::new(), cx);
    }

    pub(crate) fn calculation_edit_is_protected(
        &self,
        old_document: &str,
        new_document: &str,
    ) -> bool {
        let edit = document_edit(old_document, new_document);
        self.calculation_results.iter().any(|result| {
            if edit.old.is_empty() {
                let inserted = &new_document[edit.new.clone()];
                let inside_result =
                    edit.old.start >= result.output.start && edit.old.start < result.output.end;
                let appends_to_result =
                    edit.old.start == result.output.end && !inserted.starts_with('\n');
                return inside_result || appends_to_result;
            }
            if !ranges_overlap(&edit.old, &result.output) {
                return false;
            }

            // Replacing or deleting the complete formula (including its generated
            // result) is a normal source edit. Partial edits of the result are not.
            !(edit.old.start <= result.expression.start && edit.old.end >= result.output.end)
        })
    }

    pub(crate) fn adjust_calculation_ranges_after_edit(
        &mut self,
        old_document: &str,
        new_document: &str,
    ) {
        let edit = document_edit(old_document, new_document);
        for result in &mut self.calculation_results {
            result.expression = adjust_range_for_edit(&result.expression, &edit);
            result.output = adjust_range_for_edit(&result.output, &edit);
        }
        for variable in &mut self.calculation_variables {
            *variable = adjust_range_for_edit(variable, &edit);
        }
    }
}

#[derive(Clone, Debug)]
struct DocumentEdit {
    old: Range<usize>,
    new: Range<usize>,
    new_len: usize,
}

fn document_edit(old: &str, new: &str) -> DocumentEdit {
    let prefix = old
        .chars()
        .zip(new.chars())
        .take_while(|(left, right)| left == right)
        .map(|(character, _)| character.len_utf8())
        .sum::<usize>();
    let suffix = old[prefix..]
        .chars()
        .rev()
        .zip(new[prefix..].chars().rev())
        .take_while(|(left, right)| left == right)
        .map(|(character, _)| character.len_utf8())
        .sum::<usize>();
    let new_len = new.len() - prefix - suffix;
    DocumentEdit {
        old: prefix..old.len() - suffix,
        new: prefix..prefix + new_len,
        new_len,
    }
}

fn ranges_overlap(left: &Range<usize>, right: &Range<usize>) -> bool {
    left.start < right.end && right.start < left.end
}

fn adjust_range_for_edit(range: &Range<usize>, edit: &DocumentEdit) -> Range<usize> {
    let delta = edit.new_len as isize - edit.old.len() as isize;
    if edit.old.is_empty() {
        let position = edit.old.start;
        let start = if range.start < position {
            range.start
        } else {
            range.start.saturating_add_signed(delta)
        };
        let end = if range.end <= position {
            range.end
        } else {
            range.end.saturating_add_signed(delta)
        };
        return start..end;
    }

    let start = if range.start <= edit.old.start {
        range.start
    } else if range.start >= edit.old.end {
        range.start.saturating_add_signed(delta)
    } else {
        edit.old.start + edit.new_len
    };
    let end = if range.end <= edit.old.start {
        range.end
    } else if range.end >= edit.old.end {
        range.end.saturating_add_signed(delta)
    } else {
        edit.old.start + edit.new_len
    };
    start.min(end)..end
}

fn map_selection_after_edit(selection: Range<usize>, edit: &DocumentEdit) -> Range<usize> {
    adjust_range_for_edit(&selection, edit)
}

fn calculate_blocks_with_results(
    blocks: &[Block],
    rates: Arc<HashMap<String, f64>>,
    known_results: &[ProtectedResult],
    whiteboard_rows: usize,
) -> CalculatedBlocks {
    let original_document = encode_for_editor(blocks, whiteboard_rows);
    let original_layouts = layouts(&original_document);
    let calculations = blocks
        .iter()
        .zip(&original_layouts)
        .map(|(block, layout)| {
            if block.kind == BlockKind::Text && supports_calculations(&block.syntax) {
                let known_outputs = known_results
                    .iter()
                    .filter(|result| ranges_overlap(&result.output, &layout.range))
                    .map(|result| {
                        result.output.start.saturating_sub(layout.range.start)
                            ..result.output.end.saturating_sub(layout.range.start)
                    })
                    .collect::<Vec<_>>();
                calculate_block(&block.body, rates.clone(), &known_outputs)
            } else {
                BlockCalculation {
                    body: block.body.clone(),
                    results: Vec::new(),
                    variables: Vec::new(),
                }
            }
        })
        .collect::<Vec<_>>();

    let blocks = blocks
        .iter()
        .zip(&calculations)
        .map(|(block, calculation)| Block {
            body: calculation.body.clone(),
            ..block.clone()
        })
        .collect::<Vec<_>>();
    let document = encode_for_editor(&blocks, whiteboard_rows);
    let block_layouts = layouts(&document);
    let mut results = Vec::new();
    let mut variables = Vec::new();

    for (calculation, layout) in calculations.iter().zip(block_layouts) {
        results.extend(calculation.results.iter().map(|result| ProtectedResult {
            expression: offset_range(&result.expression, layout.range.start),
            output: offset_range(&result.output, layout.range.start),
        }));
        variables.extend(
            calculation
                .variables
                .iter()
                .map(|range| offset_range(range, layout.range.start)),
        );
    }

    CalculatedBlocks {
        blocks,
        document,
        results,
        variables,
    }
}

fn calculation_suggestion(
    document: &str,
    offset: usize,
    blocks: &[Block],
    rates: Arc<HashMap<String, f64>>,
) -> Option<String> {
    let block_layouts = layouts(document);
    let block_index = block_layouts
        .iter()
        .position(|layout| layout.range.contains(&offset) || offset == layout.range.end)?;
    let block = blocks.get(block_index)?;
    if block.kind != BlockKind::Text || !supports_calculations(&block.syntax) {
        return None;
    }

    let layout = &block_layouts[block_index];
    let body = document.get(layout.range.clone())?;
    let block_offset = offset.checked_sub(layout.range.start)?;
    if block.syntax == MARKDOWN_ID && is_inside_markdown_fence(body, block_offset) {
        return None;
    }
    let line_start = body[..block_offset]
        .rfind('\n')
        .map_or(0, |index| index + 1);
    let line = &body[line_start..block_offset];
    let formula = parse_formula_line(line, line_start)?;
    if !formula.displays_result
        || formula.existing_output.is_some()
        || formula.line_end != block_offset
    {
        return None;
    }

    let mut context = context_with_assignments(body, rates);
    let value = displayed_value(&body[formula.expression], &mut context, None)?;
    let prefix = if line.chars().next_back().is_some_and(char::is_whitespace) {
        ""
    } else {
        " "
    };
    Some(format!("{prefix}{}", value.get_main_result()))
}

fn variable_value_at(
    document: &str,
    word_range: &Range<usize>,
    blocks: &[Block],
    rates: Arc<HashMap<String, f64>>,
) -> Option<(String, String)> {
    let block_layouts = layouts(document);
    let block_index = block_layouts.iter().position(|layout| {
        word_range.start >= layout.range.start && word_range.end <= layout.range.end
    })?;
    let block = blocks.get(block_index)?;
    if block.kind != BlockKind::Text || !supports_calculations(&block.syntax) {
        return None;
    }

    let layout = &block_layouts[block_index];
    let body = document.get(layout.range.clone())?;
    let local_range = word_range.start.checked_sub(layout.range.start)?
        ..word_range.end.checked_sub(layout.range.start)?;
    if block.syntax == MARKDOWN_ID && is_inside_markdown_fence(body, local_range.start) {
        return None;
    }

    let name = body.get(local_range)?;
    if !is_identifier(name)
        || !formula_lines(body)
            .iter()
            .filter_map(|formula| formula.assignment.as_deref())
            .any(|defined| defined == name)
    {
        return None;
    }

    let mut context = context_with_assignments(body, rates);
    let value = fend_core::evaluate(name, &mut context).ok()?;
    if value.output_is_empty() {
        return None;
    }
    Some((name.to_owned(), value.get_main_result().to_owned()))
}

fn is_inside_markdown_fence(body: &str, offset: usize) -> bool {
    body[..offset]
        .lines()
        .filter(|line| {
            let trimmed = line.trim_start();
            trimmed.starts_with("```") || trimmed.starts_with("~~~")
        })
        .count()
        % 2
        == 1
}

pub(crate) fn supports_calculations(syntax: &str) -> bool {
    matches!(syntax, PLAIN_TEXT_ID | MARKDOWN_ID)
}

#[derive(Serialize, Deserialize)]
pub(crate) struct CalculationFinding {
    pub expression_bytes: [usize; 2],
    pub output_bytes: Option<[usize; 2]>,
    pub value: String,
    pub value_truncated: bool,
}

struct CalculationDeadline(Instant);

impl fend_core::Interrupt for CalculationDeadline {
    fn should_interrupt(&self) -> bool {
        Instant::now() >= self.0
    }
}

pub(crate) const MAX_CLI_FORMULA_BYTES: usize = 256;

#[derive(Debug)]
pub(crate) enum CalculationInspectionError {
    Timeout,
    FormulaTooLong,
}

pub(crate) fn inspect_calculations(
    body: &str,
    syntax: &str,
    rates: Arc<HashMap<String, f64>>,
) -> Result<(Vec<CalculationFinding>, bool), CalculationInspectionError> {
    const MAX_RESULTS: usize = 100;
    const MAX_VALUE_BYTES: usize = 4096;
    let deadline = CalculationDeadline(Instant::now() + Duration::from_millis(750));
    let formulas = formula_lines(body);
    let plain_text_suggestions;
    let visible = if syntax == MARKDOWN_ID {
        &formulas
    } else {
        plain_text_suggestions = scan_formulas(body, true);
        &plain_text_suggestions
    };
    // Fend's interrupt only bounds evaluation, not recursive parsing.
    if visible
        .iter()
        .any(|formula| formula.expression.len() > MAX_CLI_FORMULA_BYTES)
    {
        return Err(CalculationInspectionError::FormulaTooLong);
    }
    let mut context = context_for_formulas(body, &formulas, rates, Some(&deadline));
    let preview_context = visible
        .iter()
        .any(|formula| formula.displays_result && formula.existing_output.is_none())
        .then(|| context.clone());
    let mut findings = Vec::new();
    for formula in visible.iter().filter(|formula| formula.displays_result) {
        if deadline.should_interrupt() {
            return Err(CalculationInspectionError::Timeout);
        }
        let expression = &body[formula.expression.clone()];
        let result = if let Some(preview) = preview_context
            .as_ref()
            .filter(|_| formula.existing_output.is_none())
        {
            displayed_value(expression, &mut preview.clone(), Some(&deadline))
        } else {
            displayed_value(expression, &mut context, Some(&deadline))
        };
        let Some(result) = result else {
            continue;
        };
        let value = result.get_main_result();
        let output_bytes = if let Some(output) = &formula.existing_output {
            if &body[output.clone()] != value {
                // Neither the editor nor the CLI treats user-written suffixes
                // that differ from the evaluation as generated results.
                continue;
            }
            Some([output.start, output.end])
        } else {
            None
        };
        if findings.len() == MAX_RESULTS {
            return Ok((findings, true));
        }
        let end = value.floor_char_boundary(value.len().min(MAX_VALUE_BYTES));
        findings.push(CalculationFinding {
            expression_bytes: [formula.expression.start, formula.expression.end],
            output_bytes,
            value: value[..end].to_owned(),
            value_truncated: end != value.len(),
        });
    }
    if deadline.should_interrupt() {
        return Err(CalculationInspectionError::Timeout);
    }
    Ok((findings, false))
}

pub(crate) fn saved_spelling_exclusions(
    body: &str,
    rates: Arc<HashMap<String, f64>>,
) -> (Vec<Range<usize>>, bool) {
    let deadline = CalculationDeadline(Instant::now() + Duration::from_millis(750));
    let formulas = formula_lines(body);
    if formulas.is_empty() {
        return (Vec::new(), true);
    }
    let fits = |formula: &FormulaLine| formula.expression.len() <= MAX_CLI_FORMULA_BYTES;
    let mut complete = formulas.iter().all(|formula| {
        (formula.assignment.is_none() && formula.existing_output.is_none()) || fits(formula)
    });
    let mut context = context_for_formulas(
        body,
        formulas.iter().filter(|formula| fits(formula)),
        rates,
        Some(&deadline),
    );
    let mut outputs = Vec::new();
    for formula in formulas
        .iter()
        .filter(|formula| formula.displays_result && fits(formula))
    {
        if deadline.should_interrupt() {
            complete = false;
            break;
        }
        if let Some(output) = &formula.existing_output
            && displayed_value(
                &body[formula.expression.clone()],
                &mut context,
                Some(&deadline),
            )
            .is_some_and(|value| value.get_main_result() == &body[output.clone()])
        {
            outputs.push(output.clone());
        }
    }
    let names = formulas
        .iter()
        .filter_map(|formula| formula.assignment.as_deref())
        .collect::<Vec<_>>();
    let mut variables = variable_ranges(body, &names, &outputs, Some(&deadline));
    outputs.append(&mut variables);
    (outputs, complete && !deadline.should_interrupt())
}

fn evaluate_formula(
    expression: &str,
    context: &mut FendContext,
    deadline: Option<&CalculationDeadline>,
) -> Result<FendResult, String> {
    let normalized = normalize_expression(expression);
    match deadline {
        Some(deadline) => fend_core::evaluate_with_interrupt(&normalized, context, deadline),
        None => fend_core::evaluate(&normalized, context),
    }
}

fn displayed_value(
    expression: &str,
    context: &mut FendContext,
    deadline: Option<&CalculationDeadline>,
) -> Option<FendResult> {
    let value = evaluate_formula(expression, context, deadline).ok()?;
    (!value.output_is_empty()).then_some(value)
}

fn calculate_block(
    body: &str,
    rates: Arc<HashMap<String, f64>>,
    known_outputs: &[Range<usize>],
) -> BlockCalculation {
    let formulas = formula_lines(body);
    if formulas.is_empty() {
        return BlockCalculation {
            body: body.to_owned(),
            results: Vec::new(),
            variables: Vec::new(),
        };
    }

    let mut context = context_for_formulas(body, &formulas, rates, None);

    let mut calculated = String::with_capacity(body.len());
    let mut copied_to = 0;
    let mut results = Vec::new();

    for formula in formulas
        .iter()
        .filter(|formula| formula.displays_result && formula.existing_output.is_some())
    {
        let Some(value) = displayed_value(&body[formula.expression.clone()], &mut context, None)
        else {
            continue;
        };
        let value = value.get_main_result();
        let Some(existing_output) = formula.existing_output.as_ref() else {
            continue;
        };
        let was_generated = known_outputs
            .iter()
            .any(|known| ranges_overlap(known, existing_output));
        if !was_generated && &body[existing_output.clone()] != value {
            continue;
        }
        let replacement_start = existing_output.start;
        let replacement_end = existing_output.end;

        calculated.push_str(&body[copied_to..replacement_start]);
        let expression_shift = calculated.len() as isize - replacement_start as isize;
        let expression_shifted = shift_range(&formula.expression, expression_shift);
        let output_start = calculated.len();
        calculated.push_str(value);
        let output_end = calculated.len();
        results.push(ProtectedResult {
            expression: expression_shifted,
            output: output_start..output_end,
        });
        copied_to = replacement_end;
    }
    calculated.push_str(&body[copied_to..]);

    let defined_names = formulas
        .iter()
        .filter_map(|formula| formula.assignment.as_deref())
        .collect::<Vec<_>>();
    let output_ranges = results
        .iter()
        .map(|result| result.output.clone())
        .collect::<Vec<_>>();
    let variables = variable_ranges(&calculated, &defined_names, &output_ranges, None);

    BlockCalculation {
        body: calculated,
        results,
        variables,
    }
}

fn calculator_context(rates: Arc<HashMap<String, f64>>) -> FendContext {
    let mut context = FendContext::new();
    context.set_exchange_rate_handler_v2(CachedExchangeRates { rates });
    context
}

fn context_with_assignments(body: &str, rates: Arc<HashMap<String, f64>>) -> FendContext {
    let formulas = formula_lines(body);
    context_for_formulas(body, &formulas, rates, None)
}

fn context_for_formulas<'a>(
    body: &str,
    formulas: impl IntoIterator<Item = &'a FormulaLine>,
    rates: Arc<HashMap<String, f64>>,
    deadline: Option<&CalculationDeadline>,
) -> FendContext {
    let assignments = formulas
        .into_iter()
        .filter(|formula| formula.assignment.is_some())
        .collect::<Vec<_>>();
    let mut context = calculator_context(rates);

    // Definitions may refer to variables declared later in the block. Bounded
    // repeated evaluation resolves those dependencies without allowing cycles
    // to keep the editor busy indefinitely.
    for _ in 0..=assignments.len() {
        for formula in &assignments {
            if deadline.is_some_and(fend_core::Interrupt::should_interrupt) {
                return context;
            }
            let _ = evaluate_formula(&body[formula.expression.clone()], &mut context, deadline);
        }
    }
    context
}

fn formula_lines(body: &str) -> Vec<FormulaLine> {
    scan_formulas(body, false)
}

fn scan_formulas(body: &str, include_fenced_suggestions: bool) -> Vec<FormulaLine> {
    let mut formulas = Vec::new();
    let mut line_start = 0;
    let mut in_markdown_fence = false;

    for segment in body.split_inclusive('\n') {
        let line = segment.strip_suffix('\n').unwrap_or(segment);
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_markdown_fence = !in_markdown_fence;
            line_start += segment.len();
            continue;
        }
        if (!in_markdown_fence || include_fenced_suggestions)
            && let Some(formula) = parse_formula_line(line, line_start)
            && (!in_markdown_fence || formula.displays_result && formula.existing_output.is_none())
        {
            formulas.push(formula);
        }
        line_start += segment.len();
    }

    formulas
}

fn parse_formula_line(line: &str, line_start: usize) -> Option<FormulaLine> {
    let content_start = markdown_prefix_len(line);
    let content = &line[content_start..];
    let equal_offsets = content
        .match_indices('=')
        .filter_map(|(offset, _)| is_calculation_equal(content, offset).then_some(offset))
        .collect::<Vec<_>>();
    let last_equal = *equal_offsets.last()?;
    let lhs = trim_byte_range(content, 0..last_equal);
    let rhs = trim_byte_range(content, last_equal + 1..content.len());

    if equal_offsets.len() == 1 && is_identifier(&content[lhs.clone()]) && !rhs.is_empty() {
        return Some(FormulaLine {
            expression: offset_range(
                &trim_byte_range(content, 0..content.len()),
                line_start + content_start,
            ),
            existing_output: None,
            line_end: line_start + line.len(),
            assignment: Some(content[lhs].to_owned()),
            displays_result: false,
        });
    }

    if lhs.is_empty() {
        return None;
    }
    let expression_local = trim_byte_range(content, 0..last_equal);
    let assignment = equal_offsets.first().and_then(|first_equal| {
        let name = trim_byte_range(content, 0..*first_equal);
        is_identifier(&content[name.clone()]).then(|| content[name].to_owned())
    });

    Some(FormulaLine {
        expression: offset_range(&expression_local, line_start + content_start),
        existing_output: (!rhs.is_empty()).then(|| offset_range(&rhs, line_start + content_start)),
        line_end: line_start + line.len(),
        assignment,
        displays_result: true,
    })
}

fn markdown_prefix_len(line: &str) -> usize {
    let leading = line.len() - line.trim_start().len();
    let rest = &line[leading..];
    for prefix in ["- ", "* ", "+ ", "> "] {
        if rest.starts_with(prefix) {
            return leading + prefix.len();
        }
    }
    leading
}

fn is_calculation_equal(content: &str, offset: usize) -> bool {
    let previous = content[..offset].chars().next_back();
    let next = content[offset + 1..].chars().next();
    !matches!(previous, Some('=' | '!' | '<' | '>')) && next != Some('=')
}

fn trim_byte_range(text: &str, range: Range<usize>) -> Range<usize> {
    let slice = &text[range.clone()];
    let trimmed_start = slice.trim_start();
    let start = range.start + slice.len() - trimmed_start.len();
    start..start + trimmed_start.trim_end().len()
}

fn normalize_expression(expression: &str) -> String {
    let normalized = expression
        .replace(" × ", " * ")
        .replace(" x ", " * ")
        .replace('÷', "/")
        .replace('−', "-");
    normalize_currency_addends(normalized)
}

fn normalize_currency_addends(mut expression: String) -> String {
    let Some(symbol) = expression
        .chars()
        .find(|character| matches!(character, '$' | '€' | '£' | '¥'))
    else {
        return expression;
    };

    let mut search_from = 0;
    while search_from < expression.len() {
        let operator = expression[search_from..]
            .char_indices()
            .find(|(_, character)| matches!(character, '+' | '-'))
            .map(|(index, _)| search_from + index);
        let Some(operator) = operator else {
            break;
        };
        let surrounded_by_space = expression[..operator]
            .chars()
            .next_back()
            .is_some_and(char::is_whitespace)
            && expression[operator + 1..]
                .chars()
                .next()
                .is_some_and(char::is_whitespace);
        let rhs_start = operator
            + 1
            + expression[operator + 1..]
                .len()
                .saturating_sub(expression[operator + 1..].trim_start().len());
        let bare_number = expression[rhs_start..]
            .chars()
            .next()
            .is_some_and(|character| character.is_ascii_digit() || character == '.');
        if surrounded_by_space && bare_number {
            expression.insert(rhs_start, symbol);
            search_from = rhs_start + symbol.len_utf8();
        } else {
            search_from = operator + 1;
        }
    }
    expression
}

fn is_identifier(value: &str) -> bool {
    let mut characters = value.chars();
    characters
        .next()
        .is_some_and(|character| character.is_alphabetic() || character == '_')
        && characters.all(|character| character.is_alphanumeric() || character == '_')
}

fn variable_ranges(
    body: &str,
    names: &[&str],
    excluded: &[Range<usize>],
    deadline: Option<&CalculationDeadline>,
) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    for name in names {
        if deadline.is_some_and(fend_core::Interrupt::should_interrupt) {
            return ranges;
        }
        for (start, _) in body.match_indices(name) {
            if deadline.is_some_and(fend_core::Interrupt::should_interrupt) {
                return ranges;
            }
            let range = start..start + name.len();
            if is_identifier_boundary(body, range.clone())
                && !excluded
                    .iter()
                    .any(|excluded| ranges_overlap(&range, excluded))
            {
                ranges.push(range);
            }
        }
    }
    ranges.sort_by_key(|range| (range.start, range.end));
    ranges.dedup();
    ranges
}

fn is_identifier_boundary(text: &str, range: Range<usize>) -> bool {
    let before = text[..range.start].chars().next_back();
    let after = text[range.end..].chars().next();
    !before.is_some_and(|character| character.is_alphanumeric() || character == '_')
        && !after.is_some_and(|character| character.is_alphanumeric() || character == '_')
}

fn offset_range(range: &Range<usize>, offset: usize) -> Range<usize> {
    offset + range.start..offset + range.end
}

fn shift_range(range: &Range<usize>, offset: isize) -> Range<usize> {
    range.start.saturating_add_signed(offset)..range.end.saturating_add_signed(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(body: &str, syntax: &str) -> Block {
        Block {
            id: None,
            kind: Default::default(),
            body: body.to_owned(),
            syntax: syntax.to_owned(),
            syntax_manually_selected: true,
        }
    }

    fn suggestion(body: &str, syntax: &str, rates: Arc<HashMap<String, f64>>) -> Option<String> {
        calculation_suggestion(body, body.len(), &[block(body, syntax)], rates)
    }

    #[test]
    fn inspection_matches_plain_text_completion_between_fence_markers() -> anyhow::Result<()> {
        let body = "~~~\n2 + 2 =\n~~~";
        let rates = Arc::new(HashMap::new());
        let offset = "~~~\n2 + 2 =".len();
        let editor =
            calculation_suggestion(body, offset, &[block(body, PLAIN_TEXT_ID)], rates.clone());
        let (cli, _) = inspect_calculations(body, PLAIN_TEXT_ID, rates)
            .map_err(|error| anyhow::anyhow!("{error:?}"))?;
        assert_eq!(editor.as_deref(), Some(" 4"));
        assert_eq!(
            cli.first().map(|result| result.value.as_str()),
            editor.as_deref().map(str::trim)
        );
        Ok(())
    }

    #[test]
    fn suggestion_should_calculate_currency_division() {
        let result = suggestion("$300 / 2 =", "text", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" $150"));
    }

    #[test]
    fn suggestion_should_treat_a_bare_addend_as_the_expression_currency() {
        let result = suggestion("$200 + 2 =", "text", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" $202"));
    }

    #[test]
    fn suggestion_should_resolve_variables_declared_later() {
        let body = "Airfare = $100\nLodging = $300 x Days =\nDays = 3\nPeople = 4\nTotal = (Airfare + Lodging) x People =";
        let result = suggestion(body, "text", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" $4000"));
    }

    #[test]
    fn suggestion_should_support_scientific_functions() {
        let result = suggestion("sqrt(81) =", "markdown", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" 9"));
    }

    #[test]
    fn suggestion_should_support_temperature_conversion() {
        let result = suggestion("100 °C to °F =", "markdown", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" 212 °F"));
    }

    #[test]
    fn suggestion_should_convert_cached_currencies() {
        let rates = Arc::new(HashMap::from([
            ("EUR".to_owned(), 1.0),
            ("USD".to_owned(), 1.2),
        ]));
        let result = suggestion("$12 to EUR =", "text", rates);

        assert_eq!(result.as_deref(), Some(" 10 EUR"));
    }

    #[test]
    fn suggestion_should_use_variables_from_the_same_block() {
        let body = "Price = 10\nPrice * 2 =";
        let result = suggestion(body, "text", Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" 20"));
    }

    #[test]
    fn whiteboard_suggestion_should_use_variables_from_the_same_text_element() {
        let body = "hello = 23\nhello * 3 =";
        let result = whiteboard_calculation_completion(body, body.len(), Arc::new(HashMap::new()));

        assert_eq!(result.as_deref(), Some(" 69"));
    }

    #[test]
    fn suggestion_should_not_use_variables_from_another_block() {
        let blocks = vec![block("Price = 10", "text"), block("Price * 2 =", "text")];
        let document = encode_for_editor(&blocks, 1);
        let result =
            calculation_suggestion(&document, document.len(), &blocks, Arc::new(HashMap::new()));

        assert_eq!(result, None);
    }

    #[test]
    fn variable_hover_should_show_the_current_value_at_a_use() {
        let body = "Airfare = $100\nTotal = Airfare * 2 =";
        let start = body.len() - "Airfare * 2 =".len();
        let result = variable_value_at(
            body,
            &(start..start + "Airfare".len()),
            &[block(body, "text")],
            Arc::new(HashMap::new()),
        );

        assert_eq!(result, Some(("Airfare".to_owned(), "$100".to_owned())));
    }

    #[test]
    fn variable_hover_should_resolve_a_later_definition() {
        let body = "Lodging = $300 x Days =\nDays = 3";
        let start = "Lodging = $300 x ".len();
        let result = variable_value_at(
            body,
            &(start..start + "Days".len()),
            &[block(body, "markdown")],
            Arc::new(HashMap::new()),
        );

        assert_eq!(result, Some(("Days".to_owned(), "3".to_owned())));
    }

    #[test]
    fn variable_hover_should_ignore_code_blocks() {
        let body = "Price = 10";
        let result = variable_value_at(
            body,
            &(0.."Price".len()),
            &[block(body, "rust")],
            Arc::new(HashMap::new()),
        );

        assert_eq!(result, None);
    }

    #[test]
    fn document_edits_should_keep_utf8_boundaries() {
        let edit = document_edit("Cost = €10", "Cost = £10");

        assert_eq!(&"Cost = €10"[edit.old], "€");
        assert_eq!(&"Cost = £10"[edit.new], "£");
    }

    #[test]
    fn suggestion_should_ignore_code_blocks() {
        let result = suggestion("2 + 2 =", "rust", Arc::new(HashMap::new()));

        assert_eq!(result, None);
    }

    #[test]
    fn suggestion_should_ignore_markdown_fences() {
        let result = suggestion("```\n2 + 2 =", "markdown", Arc::new(HashMap::new()));

        assert_eq!(result, None);
    }

    #[test]
    fn calculation_should_recognize_an_accepted_result() {
        let result = calculate_blocks_with_results(
            &[block("$300 / 2 = $150", "text")],
            Arc::new(HashMap::new()),
            &[],
            1,
        );

        assert_eq!(result.results.len(), 1);
    }

    #[test]
    fn calculation_should_leave_a_custom_answer_editable() {
        let result = calculate_blocks_with_results(
            &[block("$300 / 2 = my estimate", "text")],
            Arc::new(HashMap::new()),
            &[],
            1,
        );

        assert!(result.results.is_empty());
    }

    #[test]
    fn calculation_should_replace_a_stale_result() {
        let body = "Price = $20\nQuantity = 3\nTotal = Price x Quantity = $1";
        let output_start = body.len() - 2;
        let known = [ProtectedResult {
            expression: 31..output_start,
            output: output_start..body.len(),
        }];
        let result = calculate_blocks_with_results(
            &[block(body, "text")],
            Arc::new(HashMap::new()),
            &known,
            1,
        );

        assert_eq!(
            result.blocks[0].body,
            "Price = $20\nQuantity = 3\nTotal = Price x Quantity = $60"
        );
    }
}
