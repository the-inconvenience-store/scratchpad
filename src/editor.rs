use std::ops::Range;

use gpui::{
    AnyElement, App, ClipboardItem, Context, Entity, EntityInputHandler as _, Focusable as _, Font,
    Hsla, IntoElement, ParentElement as _, Pixels, SharedString, Styled as _, TextRun, Window,
    canvas, div, fill, point, px, size,
};
use gpui_component::{
    ActiveTheme as _, RopeExt as _,
    highlighter::SyntaxHighlighter,
    input::{Copy, InputState, MoveDown, MoveUp, SelectAll, TextDecoration},
};
use ropey::Rope;

use crate::{
    app::{SCRATCHPAD_TITLE_BAR_HEIGHT, Scratchpad},
    block_structure::{BlockStructureRequest, PublishedStructure},
    keybinds::{
        CreateBlockAfter, CreateBlockAtEnd, CreateBlockAtStart, CreateBlockBefore,
        CreateWhiteboardBlock, MoveToBlockEnd, MoveToBlockStart, SplitBlock,
    },
    language::{PLAIN_TEXT_ID, detect_syntax, syntax_by_id},
    model::{
        BLOCK_SEPARATOR, Block, BlockKind, BlockLayout, block_index_at, encode_for_editor,
        insert_block_at, layouts, layouts_after_edit, split_block_at, sync_blocks,
        text_for_selection,
    },
    workspace::{DocumentResponse, TextBlockChange, TextBlockCommand},
};

const LINE_NUMBER_HORIZONTAL_INSET: Pixels = px(4.0);
const CODE_EDITOR_LINE_NUMBER_MARGIN: Pixels = px(10.0);
const CODE_EDITOR_FOLDING_MARGIN: Pixels = px(18.0);

pub(crate) struct GutterLayoutCache {
    label: SharedString,
    font: Font,
    font_size: Pixels,
    folding_enabled: bool,
    layout: (Pixels, Pixels),
}

struct BlockBackground {
    top: Pixels,
    height: Pixels,
    color: Hsla,
    border_color: Option<Hsla>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum BlockBoundaryDirection {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingBlockBoundaryMove {
    direction: BlockBoundaryDirection,
    block_index: usize,
    pub(crate) target: usize,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BlockInsertion {
    BeforeCurrent,
    AfterCurrent,
    Start,
    End,
}

#[derive(Clone, Copy)]
enum WhiteboardMoveDirection {
    Up,
    Down,
}

impl Scratchpad {
    pub(crate) fn editor_interaction_pending(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editing_whiteboard.is_some() || self.editor_text_composing(window, cx)
    }

    pub(crate) fn editor_text_composing(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> bool {
        self.editor.update(cx, |editor, cx| {
            editor.marked_text_range(window, cx).is_some()
        })
    }

    pub(crate) fn execute_text_block(
        &mut self,
        command: TextBlockCommand,
        settle_active: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        if settle_active {
            if let Some(response) = command.prior_update(&self.store) {
                return response;
            }
            if self.editor_interaction_pending(window, cx) {
                return DocumentResponse::error(
                    "busy",
                    "finish the current editor or Whiteboard interaction and retry",
                );
            }
            // The save reserves a newer sequence before joining the store writer.
            // No older snapshot can commit past it, including one already queued
            // on a worker whose GPUI task has been canceled.
            if let Err(error) = self.settle_active_document(cx) {
                return DocumentResponse::error(
                    "workspace_error",
                    format!("could not settle the pending editor save: {error}"),
                );
            }
        }
        match command.execute(&self.store) {
            Ok((response, change)) => {
                if settle_active && let Some(change) = change {
                    self.publish_text_block(change, window, cx);
                }
                response
            }
            Err(error) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
    }

    pub(crate) fn execute_block_structure(
        &mut self,
        request: BlockStructureRequest<'_>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        match request.prior(&self.store) {
            Ok(Some(receipt)) => return receipt,
            Err(error) => return DocumentResponse::error("workspace_error", format!("{error:#}")),
            Ok(None) => {}
        }
        if let BlockStructureRequest::Transfer(transfer) = &request
            && self.documents.iter().any(|doc| {
                doc.id == self.active_document_id && doc.public_id == transfer.source.document
            })
            && let Some((index, _)) = self
                .whiteboards
                .iter()
                .enumerate()
                .find(|(index, _)| self.whiteboard_slot_focused(*index, window, cx))
        {
            match self.store.block_row(transfer.block) {
                Ok(Some(row)) if self.blocks[index].id == Some(row) => {
                    return DocumentResponse::error(
                        "busy",
                        "leave the focused Whiteboard before moving it to another document",
                    );
                }
                Ok(_) => {}
                Err(error) => {
                    return DocumentResponse::error("workspace_error", format!("{error:#}"));
                }
            }
        }
        if let Some(error) =
            self.settle_content_read(|active| request.settles_document(active), window, cx)
        {
            return error;
        }
        match request.execute(&self.store, Some(self.active_document_id)) {
            Ok((response, Some(change))) => {
                self.publish_block_structure(change, window, cx);
                response
            }
            Ok((response, None)) => response,
            Err(error) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        }
    }

    fn publish_block_structure(
        &mut self,
        change: PublishedStructure,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let row = match change {
            PublishedStructure::Delete { row } => {
                self.collaboration.retire_board(row);
                self.publish_block_deletion(row, window, cx);
                cx.notify();
                return;
            }
            PublishedStructure::Transfer { row, arrived } => {
                self.collaboration.retire_board(row);
                if let Some((index, block)) = arrived {
                    self.publish_incoming_block(index, block, window, cx);
                } else {
                    self.publish_block_deletion(row, window, cx);
                }
                cx.notify();
                return;
            }
            PublishedStructure::Split { row, .. } | PublishedStructure::Move { row, .. } => row,
        };
        let Some(index) = self.blocks.iter().position(|block| block.id == Some(row)) else {
            return;
        };
        let mut sources = self
            .block_layouts
            .iter()
            .map(|layout| layout.range.clone())
            .collect::<Vec<_>>();
        let (reordered, original, first, last) = match change {
            PublishedStructure::Split {
                new_row, offset, ..
            } => {
                let Some(new) = split_block_at(&mut self.blocks, index, offset) else {
                    return;
                };
                self.blocks[new].id = Some(new_row);
                self.syntax_styles[index] =
                    Self::build_block_syntax_styles(&self.blocks[index], cx);
                self.syntax_styles
                    .insert(new, Self::build_block_syntax_styles(&self.blocks[new], cx));
                self.whiteboards.insert(new, None);
                self.whiteboard_thumbnails.insert(new, None);
                let source = &mut sources[index];
                let right = source.start + offset..source.end;
                source.end = right.start;
                let gap = right.start;
                sources.insert(new, right);
                (false, gap..gap, index, new)
            }
            PublishedStructure::Move {
                neighbor_row,
                after,
                ..
            } => {
                let Some(neighbor) = self
                    .blocks
                    .iter()
                    .position(|block| block.id == Some(neighbor_row))
                else {
                    return;
                };
                let destination = neighbor + usize::from(after) - usize::from(index < neighbor);
                let (first, last) = (index.min(destination), index.max(destination));
                let original = sources[first].start..sources[last].end;
                relocate_block(&mut self.blocks, index, destination);
                relocate_block(&mut self.syntax_styles, index, destination);
                relocate_block(&mut self.whiteboards, index, destination);
                relocate_block(&mut self.whiteboard_thumbnails, index, destination);
                relocate_block(&mut sources, index, destination);
                (true, original, first, last)
            }
            PublishedStructure::Delete { .. } | PublishedStructure::Transfer { .. } => {
                unreachable!("published above")
            }
        };
        let replacement = if reordered {
            std::borrow::Cow::Owned(encode_for_editor(
                &self.blocks[first..=last],
                self.whiteboard_rows,
            ))
        } else {
            std::borrow::Cow::Borrowed(BLOCK_SEPARATOR)
        };
        let new_layouts = layouts_after_edit(&self.editor_document, &original, &replacement);
        let mut pieces = sources
            .into_iter()
            .zip(&new_layouts)
            .map(|(source, new)| (source, new.range.start))
            .collect::<Vec<_>>();
        if reordered {
            pieces.sort_unstable_by_key(|(source, _)| source.start);
        }
        self.block_layouts = new_layouts;
        self.publish_mapped_layout(original, &replacement, &pieces, reordered, window, cx);
    }

    fn publish_incoming_block(
        &mut self,
        index: usize,
        block: Block,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let placeholder = self.blocks.len() == 1 && self.blocks[0].id.is_none();
        let mut sources = if placeholder {
            self.blocks.clear();
            self.syntax_styles.clear();
            self.whiteboards.clear();
            self.whiteboard_thumbnails.clear();
            Vec::new()
        } else {
            self.block_layouts
                .iter()
                .map(|layout| Some(layout.range.clone()))
                .collect::<Vec<_>>()
        };
        let at = self
            .block_layouts
            .get(index)
            .map_or(self.editor_document.len(), |layout| layout.range.start);
        let original = if placeholder {
            0..self.editor_document.len()
        } else {
            at..at
        };
        self.syntax_styles
            .insert(index, Self::build_block_syntax_styles(&block, cx));
        self.blocks.insert(index, block);
        self.whiteboards.insert(index, None);
        self.whiteboard_thumbnails.insert(index, None);
        self.mount_whiteboard_slots(index..index + 1, cx);
        sources.insert(index, None);
        let mut replacement = encode_for_editor(&self.blocks[index..=index], self.whiteboard_rows);
        if !placeholder {
            if index + 1 == self.blocks.len() {
                replacement.insert_str(0, BLOCK_SEPARATOR);
            } else {
                replacement.push_str(BLOCK_SEPARATOR);
            }
        }
        let new_layouts = layouts_after_edit(&self.editor_document, &original, &replacement);
        let pieces = sources
            .into_iter()
            .zip(&new_layouts)
            .filter_map(|(source, layout)| source.map(|source| (source, layout.range.start)))
            .collect::<Vec<_>>();
        self.block_layouts = new_layouts;
        self.publish_mapped_layout(original, &replacement, &pieces, true, window, cx);
    }

    fn publish_mapped_layout(
        &mut self,
        original: Range<usize>,
        replacement: &str,
        pieces: &[(Range<usize>, usize)],
        preserve_only_contiguous: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.editor_document = self.editor.update(cx, |editor, cx| {
            let selection = if pieces.is_empty() {
                0..0
            } else if original.is_empty() {
                let at = original.start;
                let selected = editor.selected_range();
                let cursor = editor.cursor();
                let shift = |offset| offset + if offset >= at { replacement.len() } else { 0 };
                if selected.is_empty()
                    || (preserve_only_contiguous && selected.start < at && at < selected.end)
                {
                    shift(cursor)..shift(cursor)
                } else {
                    let (start, end) = (
                        shift(selected.start),
                        if selected.end == at {
                            at
                        } else {
                            shift(selected.end)
                        },
                    );
                    if cursor == selected.start {
                        end..start
                    } else {
                        start..end
                    }
                }
            } else {
                let selected = editor.selected_range();
                let cursor = editor.cursor();
                let (start_piece, start) = relocate_offset(pieces, selected.start);
                let (end_piece, end) = relocate_offset(pieces, selected.end);
                let (base_source, base_target) = &pieces[start_piece];
                let contiguous = pieces[start_piece..=end_piece]
                    .iter()
                    .all(|(source, target)| {
                        target + base_source.start == base_target + source.start
                    });
                if preserve_only_contiguous && !contiguous {
                    let (_, at) = relocate_offset(pieces, cursor);
                    at..at
                } else if cursor == selected.start {
                    end..start
                } else {
                    start..end
                }
            };
            let scroll = editor.scroll_offset();
            editor.replace_layout_outside_history(original, replacement, pieces, window, cx);
            editor.set_selected_range(selection, cx);
            editor.set_scroll_offset(scroll, cx);
            editor.value()
        });
        self.pending_block_boundary_move = None;
        self.clear_calculations(cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    fn whiteboard_slot_focused(&self, index: usize, window: &Window, cx: &Context<Self>) -> bool {
        self.whiteboards
            .get(index)
            .and_then(Option::as_ref)
            .is_some_and(|board| {
                board.read(cx).is_focused(window)
                    || (self.selected_whiteboard == Some(board.entity_id())
                        && self.whiteboard_preview_focus.is_focused(window))
            })
    }

    fn publish_block_deletion(&mut self, row: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(index) = self.blocks.iter().position(|block| block.id == Some(row)) else {
            return;
        };
        let range = &self.block_layouts[index].range;
        let has_next = index + 1 < self.block_layouts.len();
        let keep_boundary_edits = (!has_next && index > 0, has_next);
        let removed = if let Some(next) = self.block_layouts.get(index + 1) {
            range.start..next.range.start
        } else if index > 0 {
            self.block_layouts[index - 1].range.end..range.end
        } else {
            range.clone()
        };
        self.blocks.remove(index);
        self.syntax_styles.remove(index);
        self.whiteboard_thumbnails.remove(index);
        let focus_editor = self.whiteboard_slot_focused(index, window, cx);
        if let Some(board) = self.whiteboards.remove(index) {
            let board = board.entity_id();
            self.settled_whiteboards.remove(&board);
            if self.editing_whiteboard == Some(board) {
                self.editing_whiteboard = None;
            }
            if self.selected_whiteboard == Some(board) {
                self.selected_whiteboard = None;
            }
        }
        if self.blocks.is_empty() {
            self.blocks.push(Block::empty_text());
            self.syntax_styles.push(Vec::new());
            self.whiteboards.push(None);
            self.whiteboard_thumbnails.push(None);
        }
        let (left, right) = (removed.start, removed.end);
        let remap = |offset: usize| offset - offset.min(right).saturating_sub(left);
        self.editor_document = self.editor.update(cx, |editor, cx| {
            let selection = editor.selected_range();
            let reversed = !selection.is_empty() && editor.cursor() == selection.start;
            let (start, end) = (remap(selection.start), remap(selection.end));
            let scroll = editor.scroll_offset();
            editor.remove_outside_history(removed, keep_boundary_edits, window, cx);
            editor.set_selected_range(if reversed { end..start } else { start..end }, cx);
            editor.set_scroll_offset(scroll, cx);
            editor.value()
        });
        if focus_editor {
            self.editor.focus_handle(cx).focus(window, cx);
        }
        self.block_layouts = layouts(&self.editor_document);
        self.pending_block_boundary_move = None;
        self.clear_calculations(cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.request_editor_layout_refresh();
    }

    fn publish_text_block(
        &mut self,
        change: TextBlockChange,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self
            .blocks
            .iter()
            .position(|block| block.id == Some(change.row))
        else {
            return;
        };
        let range = self.block_layouts[index].range.clone();
        let adjust = |offset: usize| {
            if offset <= range.start {
                offset
            } else if offset >= range.end {
                offset - range.end + range.start + change.body.len()
            } else {
                range.start
                    + change
                        .body
                        .floor_char_boundary((offset - range.start).min(change.body.len()))
            }
        };
        let replacement = SharedString::from(change.body.as_str());
        let editor_document = self.editor.update(cx, |editor, cx| {
            if self.blocks[index].body != change.body {
                let selection = editor.selected_range();
                let reversed = !selection.is_empty() && editor.cursor() == selection.start;
                let scroll = editor.scroll_offset();
                editor.set_selected_range(range.clone(), cx);
                editor.replace_in_own_undo_step(replacement, window, cx);
                let (start, end) = (adjust(selection.start), adjust(selection.end));
                editor.set_selected_range(if reversed { end..start } else { start..end }, cx);
                editor.set_scroll_offset(scroll, cx);
            }
            editor.value()
        });
        self.blocks[index].body = change.body;
        self.blocks[index].syntax = change.syntax;
        self.editor_document = editor_document;
        self.block_layouts = layouts(&self.editor_document);
        self.syntax_styles[index] = Self::build_block_syntax_styles(&self.blocks[index], cx);
        self.pending_block_boundary_move = None;
        self.clear_calculations(cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }
    pub(crate) fn append_text_block(
        &mut self,
        text: String,
        syntax: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_block_boundary_move = None;
        self.dirty_block_ids
            .extend(self.blocks.iter().filter_map(|block| block.id));

        let mut block = Block::empty_text();
        block.body = text;
        if let Some(syntax) = syntax {
            block.syntax = syntax;
            block.syntax_manually_selected = true;
        } else {
            block.syntax = detect_syntax(&block.body).id.to_owned();
        }
        self.syntax_styles
            .push(Self::build_block_syntax_styles(&block, cx));
        self.blocks.push(block);
        self.whiteboards.push(None);
        self.whiteboard_thumbnails.push(None);

        let document: gpui::SharedString =
            encode_for_editor(&self.blocks, self.whiteboard_rows).into();
        self.block_layouts = layouts(&document);
        self.editor_document = document.clone();
        self.editor.update(cx, |editor, cx| {
            let selection = editor.selected_range();
            let scroll_offset = editor.scroll_offset();
            editor.set_value(document, window, cx);
            let start = selection.start.min(editor.value().len());
            let end = selection.end.min(editor.value().len());
            editor.set_selected_range(start..end, cx);
            editor.set_scroll_offset(scroll_offset, cx);
        });

        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn editor_changed(
        &mut self,
        editor: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.switching_document {
            return;
        }
        self.pending_block_boundary_move = None;
        let value = editor.read(cx).value();
        if value == self.editor_document {
            self.applying_calculation_update = false;
            return;
        }
        let previous_document = self.editor_document.clone();
        let applying_calculation_update = self.applying_calculation_update;
        if applying_calculation_update {
            self.applying_calculation_update = false;
        } else if self.calculations_enabled
            && self.calculation_edit_is_protected(&previous_document, &value)
        {
            let selection = editor.read(cx).selected_range();
            editor.update(cx, |editor, cx| {
                editor.set_value(previous_document, window, cx);
                let cursor = selection.start.min(editor.value().len());
                editor.set_selected_range(cursor..cursor, cx);
            });
            return;
        } else {
            self.adjust_calculation_ranges_after_edit(&previous_document, &value);
        }

        let previous_structure = self
            .blocks
            .iter()
            .map(|block| (block.id, block.kind))
            .collect::<Vec<_>>();
        let synced = sync_blocks(&value, std::mem::take(&mut self.blocks));
        let mut blocks = synced.blocks;
        for (block, changed) in blocks.iter_mut().zip(&synced.changed) {
            if *changed && block.kind == BlockKind::Text && !block.syntax_manually_selected {
                block.syntax = detect_syntax(&block.body).id.to_owned();
            }
        }
        self.dirty_block_ids.extend(
            blocks
                .iter()
                .zip(&synced.changed)
                .filter_map(|(block, changed)| changed.then_some(block.id).flatten()),
        );
        let structure_changed = previous_structure.len() != blocks.len()
            || previous_structure
                .iter()
                .zip(&blocks)
                .any(|(&(id, kind), block)| id != block.id || kind != block.kind);
        self.blocks = blocks;
        self.editor_document = value.clone();
        self.block_layouts = synced.layouts;
        if structure_changed {
            self.syntax_styles = self
                .blocks
                .iter()
                .map(|block| Self::build_block_syntax_styles(block, cx))
                .collect();
            self.editing_whiteboard = None;
            self.rebuild_whiteboards(cx);
        } else {
            self.syntax_styles.resize_with(self.blocks.len(), Vec::new);
            self.syntax_styles.truncate(self.blocks.len());
            for (index, changed) in synced.changed.into_iter().enumerate() {
                if changed {
                    self.syntax_styles[index] =
                        Self::build_block_syntax_styles(&self.blocks[index], cx);
                }
            }
        }
        self.refresh_syntax_decorations(cx);
        self.refresh_calculation_decorations(cx);
        self.schedule_spellcheck(cx);
        if !applying_calculation_update {
            self.schedule_calculations(window, cx);
        }
        self.mark_dirty_and_schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn create_block_after(
        &mut self,
        _: &CreateBlockAfter,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_block(BlockInsertion::AfterCurrent, window, cx);
    }

    pub(crate) fn create_block_before(
        &mut self,
        _: &CreateBlockBefore,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_block(BlockInsertion::BeforeCurrent, window, cx);
    }

    pub(crate) fn create_block_at_end(
        &mut self,
        _: &CreateBlockAtEnd,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_block(BlockInsertion::End, window, cx);
    }

    pub(crate) fn create_block_at_start(
        &mut self,
        _: &CreateBlockAtStart,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.create_block(BlockInsertion::Start, window, cx);
    }

    pub(crate) fn create_whiteboard_block(
        &mut self,
        _: &CreateWhiteboardBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.pending_block_boundary_move = None;
        let cursor = self.editor.read(cx).cursor();
        let active = block_index_at(&self.block_layouts, cursor)
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let inserted = insert_block_at(&mut self.blocks, active.saturating_add(1));
        let Some(block) = self.blocks.get_mut(inserted) else {
            return;
        };
        block.kind = BlockKind::Whiteboard;
        block.body = gpui_whiteboard::Scene::default().to_json();
        self.syntax_styles.insert(inserted, Vec::new());
        self.rebuild_whiteboards(cx);
        self.apply_block_structure_change(inserted, 0, window, cx);
    }

    fn create_block(
        &mut self,
        insertion: BlockInsertion,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.pending_block_boundary_move = None;
        let cursor = self.editor.read(cx).cursor();
        let active = block_index_at(&self.block_layouts, cursor)
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let insertion_index = block_insertion_index(insertion, active, self.blocks.len());
        let inserted = insert_block_at(&mut self.blocks, insertion_index);
        self.syntax_styles.insert(inserted, Vec::new());
        if !insert_block_indexed_whiteboard_slots(
            self.blocks.len(),
            inserted,
            &mut self.whiteboards,
            &mut self.whiteboard_thumbnails,
        ) {
            self.rebuild_whiteboards(cx);
        }
        self.apply_block_structure_change(inserted, 0, window, cx);
    }

    pub(crate) fn split_block(
        &mut self,
        _: &SplitBlock,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.pending_block_boundary_move = None;
        let cursor = self.editor.read(cx).cursor();
        let Some(active) = block_index_at(&self.block_layouts, cursor) else {
            return;
        };
        let Some(layout) = self.block_layouts.get(active) else {
            return;
        };
        let local_offset = cursor
            .saturating_sub(layout.range.start)
            .min(layout.range.len());
        let Some(inserted) = split_block_at(&mut self.blocks, active, local_offset) else {
            return;
        };
        self.syntax_styles[active] = Self::build_block_syntax_styles(&self.blocks[active], cx);
        self.syntax_styles.insert(
            inserted,
            Self::build_block_syntax_styles(&self.blocks[inserted], cx),
        );
        if !insert_block_indexed_whiteboard_slots(
            self.blocks.len(),
            inserted,
            &mut self.whiteboards,
            &mut self.whiteboard_thumbnails,
        ) {
            self.rebuild_whiteboards(cx);
        }
        self.apply_block_structure_change(inserted, 0, window, cx);
    }

    pub(crate) fn apply_block_structure_change(
        &mut self,
        target_block: usize,
        local_offset: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dirty_block_ids
            .extend(self.blocks.iter().filter_map(|block| block.id));
        let document: gpui::SharedString =
            encode_for_editor(&self.blocks, self.whiteboard_rows).into();
        self.block_layouts = layouts(&document);
        let target = self
            .block_layouts
            .get(target_block)
            .map(|layout| layout.range.start + local_offset.min(layout.range.len()))
            .unwrap_or(document.len());
        self.editor_document = document.clone();

        self.editor.update(cx, |editor, cx| {
            editor.set_value(document, window, cx);
            editor.set_selected_range(target..target, cx);
            editor.focus(window, cx);
        });
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn move_to_block_start(
        &mut self,
        _: &MoveToBlockStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_block_boundary(BlockBoundaryDirection::Start, cx);
    }

    pub(crate) fn move_to_block_end(
        &mut self,
        _: &MoveToBlockEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_block_boundary(BlockBoundaryDirection::End, cx);
    }

    fn move_to_block_boundary(
        &mut self,
        direction: BlockBoundaryDirection,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        let cursor = self.editor.read(cx).cursor();
        let document_len = self.editor.read(cx).value().len();
        let Some((target, pending)) = block_boundary_destination(
            cursor,
            &self.block_layouts,
            document_len,
            direction,
            self.pending_block_boundary_move,
        ) else {
            return;
        };
        self.pending_block_boundary_move = pending;
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(target..target, cx);
        });
    }

    pub(crate) fn select_block_or_all(
        &mut self,
        _: &SelectAll,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_whiteboard().is_some() {
            self.run_standard_whiteboard_command(
                gpui_whiteboard::WhiteboardCommand::SelectAll,
                window,
                cx,
            );
            return;
        }
        self.pending_block_boundary_move = None;
        let (cursor, selected, document_len) = {
            let editor = self.editor.read(cx);
            (
                editor.cursor(),
                editor.selected_range(),
                editor.value().len(),
            )
        };
        let Some(active) = block_index_at(&self.block_layouts, cursor) else {
            return;
        };
        let block_range = self.block_layouts[active].range.clone();

        self.editor.update(cx, |editor, cx| {
            if selected == block_range {
                editor.set_selected_range(0..document_len, cx);
            } else {
                editor.set_selected_range(block_range, cx);
            }
        });
        cx.stop_propagation();
    }

    pub(crate) fn move_up_over_whiteboard(
        &mut self,
        _: &MoveUp,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_over_whiteboard(WhiteboardMoveDirection::Up, window, cx);
    }

    pub(crate) fn move_down_over_whiteboard(
        &mut self,
        _: &MoveDown,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_over_whiteboard(WhiteboardMoveDirection::Down, window, cx);
    }

    fn move_over_whiteboard(
        &mut self,
        direction: WhiteboardMoveDirection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.editor.focus_handle(cx).is_focused(window) {
            return;
        }
        let (cursor, value) = {
            let editor = self.editor.read(cx);
            if !editor.selected_range().is_empty() {
                return;
            }
            (editor.cursor(), editor.value())
        };
        let Some(target) = whiteboard_vertical_destination(
            &value,
            &self.blocks,
            &self.block_layouts,
            cursor,
            direction,
        ) else {
            return;
        };

        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(target..target, cx);
        });
        cx.stop_propagation();
    }

    pub(crate) fn copy_text_selection(
        &mut self,
        _: &Copy,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_whiteboard().is_some() || !self.editor.focus_handle(cx).is_focused(window) {
            return;
        }
        let editor = self.editor.read(cx);
        let selection = editor.selected_range();
        if selection.is_empty() {
            return;
        }
        let value = editor.value();
        let selected = text_for_selection(&value, &self.blocks, &self.block_layouts, selection);
        cx.write_to_clipboard(ClipboardItem::new_string(selected));
        cx.stop_propagation();
    }

    pub(crate) fn select_syntax(
        &mut self,
        block_index: usize,
        syntax_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(block) = self.blocks.get_mut(block_index) else {
            return;
        };
        if let Some(block_id) = block.id {
            self.dirty_block_ids.insert(block_id);
        }
        block.syntax = syntax_by_id(syntax_id).id.to_owned();
        block.syntax_manually_selected = true;
        self.syntax_styles[block_index] = Self::build_block_syntax_styles(block, cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn select_auto_syntax(
        &mut self,
        block_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(block) = self.blocks.get_mut(block_index) else {
            return;
        };
        if let Some(block_id) = block.id {
            self.dirty_block_ids.insert(block_id);
        }
        block.syntax_manually_selected = false;
        block.syntax = detect_syntax(&block.body).id.to_owned();
        self.syntax_styles[block_index] = Self::build_block_syntax_styles(block, cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn refresh_syntax_decorations(&self, cx: &mut Context<Self>) {
        self.syntax_decorations.set(
            Self::build_document_syntax_decorations(&self.syntax_styles, &self.block_layouts),
            cx,
        );
    }

    pub(crate) fn visible_block_rows(
        &self,
        gutter_width: Pixels,
        cx: &App,
    ) -> (AnyElement, Vec<AnyElement>) {
        let editor = self.editor.read(cx);
        let Some(visible_rows) = editor.visible_row_range() else {
            return (block_background_canvas(Vec::new()), Vec::new());
        };

        let mut backgrounds = Vec::new();
        let mut line_numbers = Vec::new();

        let visible_blocks = visible_block_layout_range(&self.block_layouts, visible_rows.clone());
        for (relative_index, block) in self.block_layouts[visible_blocks.clone()]
            .iter()
            .enumerate()
        {
            let block_index = visible_blocks.start + relative_index;
            if self
                .blocks
                .get(block_index)
                .is_some_and(|block| block.kind == BlockKind::Whiteboard)
            {
                continue;
            }
            let block_rows = block.start_row..block.start_row + block.row_count;
            let start_row = block_rows.start.max(visible_rows.start);
            let end_row = block_rows.end.min(visible_rows.end);

            for row in start_row..end_row {
                let line_start = editor.text().line_start_offset(row);
                let line_end = editor.text().line_end_offset(row);
                let Some(bounds) = editor.range_to_bounds(&(line_start..line_end)) else {
                    continue;
                };
                let top = bounds.origin.y - SCRATCHPAD_TITLE_BAR_HEIGHT;
                let height = bounds.size.height;
                let line_number_height = editor.line_height().unwrap_or(height);
                let is_last_row = row + 1 == block_rows.end;

                backgrounds.push(BlockBackground {
                    top,
                    height,
                    color: if block_index.is_multiple_of(2) {
                        cx.theme().background
                    } else {
                        cx.theme().muted.opacity(0.28)
                    },
                    border_color: is_last_row.then(|| cx.theme().border.opacity(0.55)),
                });

                line_numbers.push(
                    div()
                        .absolute()
                        .left_0()
                        .top(top)
                        .w(gutter_width)
                        .h(line_number_height)
                        .pr(LINE_NUMBER_HORIZONTAL_INSET)
                        .flex()
                        .items_center()
                        .justify_end()
                        .font_family(cx.theme().mono_font_family.clone())
                        .text_size(cx.theme().mono_font_size)
                        .text_color(cx.theme().muted_foreground)
                        .child((row - block.start_row + 1).to_string())
                        .into_any_element(),
                );
            }
        }

        (block_background_canvas(backgrounds), line_numbers)
    }

    pub(crate) fn line_number_gutter_layout(
        &mut self,
        window: &mut Window,
        cx: &App,
    ) -> (Pixels, Pixels) {
        let label: SharedString = largest_line_number(&self.block_layouts).to_string().into();
        let font = Font {
            family: cx.theme().mono_font_family.clone(),
            ..window.text_style().font()
        };
        let font_size = cx.theme().mono_font_size;
        let folding_enabled = self.folding_enabled.get();
        if let Some(cache) = &self.gutter_layout_cache
            && cache.label == label
            && cache.font == font
            && cache.font_size == font_size
            && cache.folding_enabled == folding_enabled
        {
            return cache.layout;
        }

        let shaped = window.text_system().shape_line(
            label.clone(),
            font_size,
            &[TextRun {
                len: label.len(),
                font: font.clone(),
                color: cx.theme().muted_foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );

        let layout = gutter_layout(shaped.width, folding_enabled);
        self.gutter_layout_cache = Some(GutterLayoutCache {
            label,
            font,
            font_size,
            folding_enabled,
            layout,
        });
        layout
    }

    pub(crate) fn whiteboard_rows_for_viewport(
        viewport_height: Pixels,
        line_height: Pixels,
    ) -> usize {
        let pane_height = (viewport_height - SCRATCHPAD_TITLE_BAR_HEIGHT).max(line_height);
        (f32::from(pane_height) / f32::from(line_height))
            .ceil()
            .max(1.0) as usize
    }

    pub(crate) fn refresh_whiteboard_placeholder_rows(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let viewport_height = window.viewport_size().height;
        if self.last_viewport_height == Some(viewport_height) {
            return;
        }
        self.last_viewport_height = Some(viewport_height);
        let line_height = self
            .editor
            .read(cx)
            .line_height()
            .unwrap_or(cx.theme().mono_font_size * 1.4);
        let rows = Self::whiteboard_rows_for_viewport(viewport_height, line_height);
        if rows == self.whiteboard_rows {
            return;
        }

        let previous_layouts = self.block_layouts.clone();
        let previous_selection = self.editor.read(cx).selected_range();
        self.whiteboard_rows = rows;
        let document: gpui::SharedString = encode_for_editor(&self.blocks, rows).into();
        let next_layouts = layouts(&document);
        let selection =
            map_selection_between_layouts(previous_selection, &previous_layouts, &next_layouts);

        self.editor_document = document.clone();
        self.block_layouts = next_layouts;
        self.switching_document = true;
        self.editor.update(cx, |editor, cx| {
            editor.set_value(document, window, cx);
            editor.set_selected_range(selection, cx);
        });
        self.switching_document = false;
        self.refresh_syntax_decorations(cx);
        self.refresh_calculation_decorations(cx);
        self.schedule_spellcheck(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn detect_automatic_syntaxes(blocks: &mut [Block]) {
        for block in blocks {
            if block.kind == BlockKind::Text && !block.syntax_manually_selected {
                block.syntax = detect_syntax(&block.body).id.to_owned();
            }
        }
    }

    pub(crate) fn build_block_syntax_styles(block: &Block, cx: &App) -> Vec<TextDecoration> {
        if block.kind != BlockKind::Text || block.syntax == PLAIN_TEXT_ID || block.body.is_empty() {
            return Vec::new();
        }

        let text = Rope::from_str(&block.body);
        let mut highlighter = SyntaxHighlighter::new(&block.syntax);
        highlighter.update(None, &text, None);
        highlighter
            .styles(&(0..block.body.len()), &cx.theme().highlight_theme)
            .into_iter()
            .filter(|(range, _)| !range.is_empty())
            .map(|(range, style)| TextDecoration::new(range, style))
            .collect()
    }

    pub(crate) fn build_document_syntax_decorations(
        syntax_styles: &[Vec<TextDecoration>],
        block_layouts: &[BlockLayout],
    ) -> Vec<TextDecoration> {
        let mut decorations = Vec::new();

        for (styles, layout) in syntax_styles.iter().zip(block_layouts) {
            decorations.extend(styles.iter().map(|decoration| {
                TextDecoration::new(
                    layout.range.start + decoration.range.start
                        ..layout.range.start + decoration.range.end,
                    decoration.style,
                )
            }));
        }

        decorations
    }
}

fn block_background_canvas(backgrounds: Vec<BlockBackground>) -> AnyElement {
    canvas(
        |_, _, _| (),
        move |bounds, (), window, _| {
            for row in backgrounds {
                let row_bounds = gpui::Bounds::new(
                    point(bounds.origin.x, bounds.origin.y + row.top),
                    size(bounds.size.width, row.height),
                );
                window.paint_quad(fill(row_bounds, row.color));
                if let Some(border_color) = row.border_color {
                    let border_bounds = gpui::Bounds::new(
                        point(
                            row_bounds.origin.x,
                            row_bounds.origin.y + row_bounds.size.height - px(1.0),
                        ),
                        size(row_bounds.size.width, px(1.0)),
                    );
                    window.paint_quad(fill(border_bounds, border_color));
                }
            }
        },
    )
    .absolute()
    .size_full()
    .into_any_element()
}

fn map_selection_between_layouts(
    selection: std::ops::Range<usize>,
    previous: &[BlockLayout],
    next: &[BlockLayout],
) -> std::ops::Range<usize> {
    map_offset_between_layouts(selection.start, previous, next)
        ..map_offset_between_layouts(selection.end, previous, next)
}

fn map_offset_between_layouts(
    offset: usize,
    previous: &[BlockLayout],
    next: &[BlockLayout],
) -> usize {
    let Some(index) = block_index_at(previous, offset) else {
        return 0;
    };
    let Some((old, new)) = previous.get(index).zip(next.get(index)) else {
        return next.last().map_or(0, |layout| layout.range.end);
    };
    let local = offset.saturating_sub(old.range.start).min(old.range.len());
    let mapped_local = if old.range.is_empty() {
        0
    } else {
        local.saturating_mul(new.range.len()) / old.range.len()
    };
    new.range.start + mapped_local.min(new.range.len())
}

fn block_insertion_index(
    insertion: BlockInsertion,
    active_block: usize,
    block_count: usize,
) -> usize {
    match insertion {
        BlockInsertion::BeforeCurrent => active_block.min(block_count),
        BlockInsertion::AfterCurrent => active_block.saturating_add(1).min(block_count),
        BlockInsertion::Start => 0,
        BlockInsertion::End => block_count,
    }
}

fn insert_block_indexed_whiteboard_slots<T, U>(
    block_count: usize,
    inserted: usize,
    whiteboards: &mut Vec<Option<T>>,
    thumbnails: &mut Vec<Option<U>>,
) -> bool {
    let previous_block_count = block_count.saturating_sub(1);
    if inserted > previous_block_count
        || whiteboards.len() != previous_block_count
        || thumbnails.len() != previous_block_count
    {
        return false;
    }

    whiteboards.insert(inserted, None);
    thumbnails.insert(inserted, None);
    true
}

fn relocate_block<T>(items: &mut [T], from: usize, to: usize) {
    if from < to {
        items[from..=to].rotate_left(1);
    } else if to < from {
        items[to..=from].rotate_right(1);
    }
}

fn relocate_offset(pieces: &[(Range<usize>, usize)], offset: usize) -> (usize, usize) {
    let piece = pieces
        .partition_point(|(range, _)| range.start <= offset)
        .saturating_sub(1);
    let (source, target) = &pieces[piece];
    (
        piece,
        target + offset.min(source.end).saturating_sub(source.start),
    )
}

fn block_boundary_destination(
    cursor: usize,
    layouts: &[BlockLayout],
    document_len: usize,
    direction: BlockBoundaryDirection,
    pending: Option<PendingBlockBoundaryMove>,
) -> Option<(usize, Option<PendingBlockBoundaryMove>)> {
    let block_index = block_index_at(layouts, cursor)?;
    let block = layouts.get(block_index)?;
    let block_target = match direction {
        BlockBoundaryDirection::Start => block.range.start,
        BlockBoundaryDirection::End => block.range.end,
    };
    let is_second_press = pending.is_some_and(|pending| {
        pending.direction == direction
            && pending.block_index == block_index
            && pending.target == cursor
    });
    if is_second_press {
        let document_target = match direction {
            BlockBoundaryDirection::Start => 0,
            BlockBoundaryDirection::End => document_len,
        };
        Some((document_target, None))
    } else {
        Some((
            block_target,
            Some(PendingBlockBoundaryMove {
                direction,
                block_index,
                target: block_target,
            }),
        ))
    }
}

fn whiteboard_vertical_destination(
    value: &str,
    blocks: &[Block],
    layouts: &[BlockLayout],
    cursor: usize,
    direction: WhiteboardMoveDirection,
) -> Option<usize> {
    let cursor = cursor.min(value.len());
    let cursor_row = value[..cursor]
        .bytes()
        .filter(|byte| *byte == b'\n')
        .count();
    let block_start = block_index_at(layouts, cursor)
        .and_then(|index| layouts.get(index))
        .map_or(0, |layout| layout.range.start);
    let line_start = value[..cursor]
        .rfind('\n')
        .map_or(block_start, |newline| (newline + 1).max(block_start));
    let cursor_column = cursor.saturating_sub(line_start);
    let whiteboard_index =
        blocks
            .iter()
            .zip(layouts)
            .enumerate()
            .find_map(|(index, (block, layout))| {
                if block.kind != BlockKind::Whiteboard {
                    return None;
                }
                let contains_cursor = cursor >= layout.range.start && cursor <= layout.range.end;
                let touches_cursor_row = match direction {
                    WhiteboardMoveDirection::Up => {
                        layout.start_row + layout.row_count == cursor_row
                    }
                    WhiteboardMoveDirection::Down => layout.start_row == cursor_row + 1,
                };
                (contains_cursor || touches_cursor_row).then_some(index)
            })?;

    match direction {
        WhiteboardMoveDirection::Up => {
            let target = (0..whiteboard_index)
                .rev()
                .find(|&index| blocks[index].kind == BlockKind::Text)
                .and_then(|index| layouts.get(index))
                .map(|layout| offset_on_last_line(value, layout, cursor_column))
                .unwrap_or(cursor);
            Some(target)
        }
        WhiteboardMoveDirection::Down => {
            let target = (whiteboard_index + 1..blocks.len())
                .find(|&index| blocks[index].kind == BlockKind::Text)
                .and_then(|index| layouts.get(index))
                .map(|layout| offset_on_first_line(value, layout, cursor_column))
                .unwrap_or(cursor);
            Some(target)
        }
    }
}

fn offset_on_first_line(value: &str, layout: &BlockLayout, column: usize) -> usize {
    let line_end = value[layout.range.clone()]
        .find('\n')
        .map_or(layout.range.end, |newline| layout.range.start + newline);
    layout.range.start + column.min(line_end.saturating_sub(layout.range.start))
}

fn offset_on_last_line(value: &str, layout: &BlockLayout, column: usize) -> usize {
    let line_start = value[layout.range.clone()]
        .rfind('\n')
        .map_or(layout.range.start, |newline| {
            layout.range.start + newline + 1
        });
    line_start + column.min(layout.range.end.saturating_sub(line_start))
}

fn largest_line_number(block_layouts: &[BlockLayout]) -> usize {
    block_layouts
        .iter()
        .map(|layout| layout.row_count)
        .max()
        .unwrap_or(1)
        .max(1)
}

fn visible_block_layout_range(
    block_layouts: &[BlockLayout],
    visible_rows: std::ops::Range<usize>,
) -> std::ops::Range<usize> {
    if visible_rows.is_empty() {
        return 0..0;
    }
    let start = block_layouts.partition_point(|block| {
        block.start_row.saturating_add(block.row_count) <= visible_rows.start
    });
    let end =
        start + block_layouts[start..].partition_point(|block| block.start_row < visible_rows.end);
    start..end
}

fn gutter_layout(label_width: Pixels, folding_enabled: bool) -> (Pixels, Pixels) {
    let component_margin = CODE_EDITOR_LINE_NUMBER_MARGIN
        + if folding_enabled {
            CODE_EDITOR_FOLDING_MARGIN
        } else {
            px(0.0)
        };
    let measured_gutter = label_width + LINE_NUMBER_HORIZONTAL_INSET * 2.0;
    let gutter_width = if measured_gutter > component_margin {
        measured_gutter
    } else {
        component_margin
    };

    (gutter_width, gutter_width - component_margin)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_block(body: &str) -> Block {
        Block {
            id: None,
            kind: BlockKind::Text,
            body: body.to_owned(),
            syntax: "text".to_owned(),
            syntax_manually_selected: false,
        }
    }

    fn whiteboard_block() -> Block {
        Block {
            kind: BlockKind::Whiteboard,
            body: "{}".to_owned(),
            ..text_block("")
        }
    }

    #[test]
    fn block_insertion_index_should_place_blocks_relative_to_the_active_block() {
        assert_eq!(
            [
                block_insertion_index(BlockInsertion::BeforeCurrent, 2, 5),
                block_insertion_index(BlockInsertion::AfterCurrent, 2, 5),
                block_insertion_index(BlockInsertion::Start, 2, 5),
                block_insertion_index(BlockInsertion::End, 2, 5),
            ],
            [2, 3, 0, 5]
        );
    }

    #[test]
    fn text_block_insertion_should_shift_whiteboard_views_to_their_new_block_index() {
        let mut whiteboards = vec![None, Some("whiteboard")];
        let mut thumbnails = vec![None, Some("thumbnail")];

        let inserted =
            insert_block_indexed_whiteboard_slots(3, 1, &mut whiteboards, &mut thumbnails);

        assert_eq!(
            (inserted, whiteboards, thumbnails),
            (
                true,
                vec![None, None, Some("whiteboard")],
                vec![None, None, Some("thumbnail")],
            )
        );
    }

    #[test]
    fn largest_line_number_should_use_the_longest_block() {
        let mut layouts = layouts();
        layouts[1].row_count = 12;

        assert_eq!(largest_line_number(&layouts), 12);
    }

    #[test]
    fn visible_block_layout_range_should_skip_blocks_outside_the_viewport() {
        assert_eq!(visible_block_layout_range(&layouts(), 2..3), 1..2);
        assert_eq!(visible_block_layout_range(&layouts(), 3..5), 2..3);
    }

    #[test]
    fn visible_block_layout_range_should_include_partially_visible_blocks() {
        let mut layouts = layouts();
        layouts[1].row_count = 3;

        assert_eq!(visible_block_layout_range(&layouts, 3..4), 1..2);
    }

    #[test]
    fn visible_block_layout_range_should_handle_empty_or_distant_viewports() {
        assert_eq!(visible_block_layout_range(&layouts(), 2..2), 0..0);
        assert_eq!(visible_block_layout_range(&layouts(), 20..30), 3..3);
    }

    #[test]
    fn gutter_layout_should_not_duplicate_the_component_folding_margin() {
        let (gutter_width, editor_padding) = gutter_layout(px(8.0), true);

        assert_eq!((gutter_width, editor_padding), (px(28.0), px(0.0)));
    }

    #[test]
    fn gutter_layout_should_preserve_measured_width_when_folding_is_disabled() {
        let (gutter_width, editor_padding) = gutter_layout(px(8.0), false);

        assert_eq!((gutter_width, editor_padding), (px(16.0), px(6.0)));
    }

    fn layouts() -> Vec<BlockLayout> {
        vec![
            BlockLayout {
                range: 0..10,
                start_row: 0,
                row_count: 1,
            },
            BlockLayout {
                range: 14..30,
                start_row: 2,
                row_count: 1,
            },
            BlockLayout {
                range: 34..48,
                start_row: 4,
                row_count: 1,
            },
        ]
    }

    #[test]
    fn move_to_start_should_target_the_active_block_on_first_press() {
        let result =
            block_boundary_destination(22, &layouts(), 48, BlockBoundaryDirection::Start, None);

        assert_eq!(result.map(|(target, _)| target), Some(14));
    }

    #[test]
    fn move_to_start_should_target_the_document_on_second_press() {
        let pending = PendingBlockBoundaryMove {
            direction: BlockBoundaryDirection::Start,
            block_index: 1,
            target: 14,
        };
        let result = block_boundary_destination(
            14,
            &layouts(),
            48,
            BlockBoundaryDirection::Start,
            Some(pending),
        );

        assert_eq!(result, Some((0, None)));
    }

    #[test]
    fn move_to_end_should_target_the_active_block_on_first_press() {
        let result =
            block_boundary_destination(22, &layouts(), 48, BlockBoundaryDirection::End, None);

        assert_eq!(result.map(|(target, _)| target), Some(30));
    }

    #[test]
    fn move_to_end_should_target_the_document_on_second_press() {
        let pending = PendingBlockBoundaryMove {
            direction: BlockBoundaryDirection::End,
            block_index: 1,
            target: 30,
        };
        let result = block_boundary_destination(
            30,
            &layouts(),
            48,
            BlockBoundaryDirection::End,
            Some(pending),
        );

        assert_eq!(result, Some((48, None)));
    }

    #[test]
    fn move_down_should_skip_whiteboard_spacer_rows() {
        let blocks = vec![
            text_block("before"),
            whiteboard_block(),
            text_block("after"),
        ];
        let value = encode_for_editor(&blocks, 40);
        let block_layouts = crate::model::layouts(&value);

        let target = whiteboard_vertical_destination(
            &value,
            &blocks,
            &block_layouts,
            "before".len(),
            WhiteboardMoveDirection::Down,
        );

        assert_eq!(target, Some(block_layouts[2].range.end));
    }

    #[test]
    fn move_up_should_skip_whiteboard_spacer_rows() {
        let blocks = vec![
            text_block("before"),
            whiteboard_block(),
            text_block("after"),
        ];
        let value = encode_for_editor(&blocks, 40);
        let block_layouts = crate::model::layouts(&value);

        let target = whiteboard_vertical_destination(
            &value,
            &blocks,
            &block_layouts,
            block_layouts[2].range.start,
            WhiteboardMoveDirection::Up,
        );

        assert_eq!(target, Some(block_layouts[0].range.start));
    }

    #[test]
    fn move_down_should_not_enter_a_trailing_whiteboard() {
        let blocks = vec![text_block("before"), whiteboard_block()];
        let value = encode_for_editor(&blocks, 40);
        let block_layouts = crate::model::layouts(&value);

        let target = whiteboard_vertical_destination(
            &value,
            &blocks,
            &block_layouts,
            "before".len(),
            WhiteboardMoveDirection::Down,
        );

        assert_eq!(target, Some("before".len()));
    }
}
