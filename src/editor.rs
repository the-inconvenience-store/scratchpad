use gpui::{
    App, Context, Entity, Font, IntoElement, ParentElement as _, Pixels, Styled as _, TextRun,
    Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, RopeExt as _, TITLE_BAR_HEIGHT,
    highlighter::SyntaxHighlighter,
    input::{InputState, SelectAll, TextDecoration},
};
use ropey::Rope;

use crate::{
    app::Scratchpad,
    keybinds::{CreateNote, MoveToNoteEnd, MoveToNoteStart},
    language::{PLAIN_TEXT_ID, detect_syntax, syntax_by_id},
    model::{Note, NoteLayout, decode, encode, insert_note_after, layouts, note_index_at},
};

const LINE_NUMBER_HORIZONTAL_INSET: Pixels = px(4.0);
const CODE_EDITOR_LINE_NUMBER_MARGIN: Pixels = px(10.0);
const CODE_EDITOR_FOLDING_MARGIN: Pixels = px(18.0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum NoteBoundaryDirection {
    Start,
    End,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PendingNoteBoundaryMove {
    direction: NoteBoundaryDirection,
    note_index: usize,
    pub(crate) target: usize,
}

impl Scratchpad {
    pub(crate) fn editor_changed(
        &mut self,
        editor: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_note_boundary_move = None;
        let value = editor.read(cx).value();
        let previous_document = encode(&self.notes);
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

        let mut notes = decode(&value, &self.notes);
        let mut changed_notes = Vec::with_capacity(notes.len());
        for (index, note) in notes.iter_mut().enumerate() {
            let changed = self
                .notes
                .get(index)
                .is_none_or(|previous| previous.body != note.body);
            if changed && !note.syntax_manually_selected {
                note.syntax = detect_syntax(&note.body).id.to_owned();
            }
            changed_notes.push(changed);
        }
        self.notes = notes;
        self.note_layouts = layouts(&value);
        self.syntax_styles.resize_with(self.notes.len(), Vec::new);
        self.syntax_styles.truncate(self.notes.len());
        for (index, changed) in changed_notes.into_iter().enumerate() {
            if changed {
                self.syntax_styles[index] = Self::build_note_syntax_styles(&self.notes[index], cx);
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

    pub(crate) fn create_note(
        &mut self,
        _: &CreateNote,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.stop_propagation();
        self.pending_note_boundary_move = None;
        let cursor = self.editor.read(cx).cursor();
        let active = note_index_at(&self.note_layouts, cursor)
            .unwrap_or_else(|| self.notes.len().saturating_sub(1));
        let inserted = insert_note_after(&mut self.notes, active);
        self.syntax_styles.insert(inserted, Vec::new());
        let document = encode(&self.notes);
        self.note_layouts = layouts(&document);
        let new_range = self
            .note_layouts
            .get(inserted)
            .map(|layout| layout.range.clone())
            .unwrap_or(document.len()..document.len());

        self.editor.update(cx, |editor, cx| {
            editor.set_value(document, window, cx);
            editor.set_selected_range(new_range.start..new_range.start, cx);
            editor.focus(window, cx);
        });
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    pub(crate) fn move_to_note_start(
        &mut self,
        _: &MoveToNoteStart,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_note_boundary(NoteBoundaryDirection::Start, cx);
    }

    pub(crate) fn move_to_note_end(
        &mut self,
        _: &MoveToNoteEnd,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.move_to_note_boundary(NoteBoundaryDirection::End, cx);
    }

    fn move_to_note_boundary(&mut self, direction: NoteBoundaryDirection, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let cursor = self.editor.read(cx).cursor();
        let document_len = self.editor.read(cx).value().len();
        let Some((target, pending)) = note_boundary_destination(
            cursor,
            &self.note_layouts,
            document_len,
            direction,
            self.pending_note_boundary_move,
        ) else {
            return;
        };
        self.pending_note_boundary_move = pending;
        self.editor.update(cx, |editor, cx| {
            editor.set_selected_range(target..target, cx);
        });
    }

    pub(crate) fn select_note_or_all(
        &mut self,
        _: &SelectAll,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_note_boundary_move = None;
        let (cursor, selected, document_len) = {
            let editor = self.editor.read(cx);
            (
                editor.cursor(),
                editor.selected_range(),
                editor.value().len(),
            )
        };
        let Some(active) = note_index_at(&self.note_layouts, cursor) else {
            return;
        };
        let note_range = self.note_layouts[active].range.clone();

        self.editor.update(cx, |editor, cx| {
            if selected == note_range {
                editor.set_selected_range(0..document_len, cx);
            } else {
                editor.set_selected_range(note_range, cx);
            }
        });
        cx.stop_propagation();
    }

    pub(crate) fn select_syntax(
        &mut self,
        note_index: usize,
        syntax_id: &'static str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.notes.get_mut(note_index) else {
            return;
        };
        note.syntax = syntax_by_id(syntax_id).id.to_owned();
        note.syntax_manually_selected = true;
        self.syntax_styles[note_index] = Self::build_note_syntax_styles(note, cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn select_auto_syntax(
        &mut self,
        note_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.notes.get_mut(note_index) else {
            return;
        };
        note.syntax_manually_selected = false;
        note.syntax = detect_syntax(&note.body).id.to_owned();
        self.syntax_styles[note_index] = Self::build_note_syntax_styles(note, cx);
        self.refresh_syntax_decorations(cx);
        self.schedule_spellcheck(cx);
        self.schedule_calculations(window, cx);
        self.mark_dirty_and_schedule_save(cx);
        cx.notify();
    }

    pub(crate) fn refresh_syntax_decorations(&self, cx: &mut Context<Self>) {
        self.syntax_decorations.set(
            Self::build_document_syntax_decorations(&self.syntax_styles, &self.note_layouts),
            cx,
        );
    }

    pub(crate) fn visible_note_rows(
        &self,
        gutter_width: Pixels,
        cx: &App,
    ) -> (Vec<gpui::AnyElement>, Vec<gpui::AnyElement>) {
        let editor = self.editor.read(cx);
        let Some(visible_rows) = editor.visible_row_range() else {
            return (Vec::new(), Vec::new());
        };

        let mut backgrounds = Vec::new();
        let mut line_numbers = Vec::new();

        for (note_index, note) in self.note_layouts.iter().enumerate() {
            let note_rows = note.start_row..note.start_row + note.row_count;
            let start_row = note_rows.start.max(visible_rows.start);
            let end_row = note_rows.end.min(visible_rows.end);

            for row in start_row..end_row {
                let line_start = editor.text().line_start_offset(row);
                let line_end = editor.text().line_end_offset(row);
                let Some(bounds) = editor.range_to_bounds(&(line_start..line_end)) else {
                    continue;
                };
                let top = bounds.origin.y - TITLE_BAR_HEIGHT;
                let height = bounds.size.height;
                let line_number_height = editor.line_height().unwrap_or(height);
                let is_first_row = row == note_rows.start;
                let is_last_row = row + 1 == note_rows.end;

                backgrounds.push(
                    div()
                        .absolute()
                        .left_0()
                        .right_0()
                        .top(top)
                        .h(height)
                        .bg(if note_index % 2 == 0 {
                            cx.theme().background
                        } else {
                            cx.theme().muted.opacity(0.28)
                        })
                        .when(is_first_row, |row| row.border_t_1())
                        .when(is_last_row, |row| row.border_b_1())
                        .border_color(cx.theme().border.opacity(0.55))
                        .into_any_element(),
                );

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
                        .child((row - note.start_row + 1).to_string())
                        .into_any_element(),
                );
            }
        }

        (backgrounds, line_numbers)
    }

    pub(crate) fn line_number_gutter_layout(
        &self,
        window: &mut Window,
        cx: &App,
    ) -> (Pixels, Pixels) {
        let label = largest_line_number(&self.note_layouts).to_string();
        let font = Font {
            family: cx.theme().mono_font_family.clone(),
            ..window.text_style().font()
        };
        let shaped = window.text_system().shape_line(
            label.clone().into(),
            cx.theme().mono_font_size,
            &[TextRun {
                len: label.len(),
                font,
                color: cx.theme().muted_foreground,
                background_color: None,
                underline: None,
                strikethrough: None,
            }],
            None,
        );

        gutter_layout(shaped.width, self.folding_enabled.get())
    }

    pub(crate) fn detect_automatic_syntaxes(notes: &mut [Note]) {
        for note in notes {
            if !note.syntax_manually_selected {
                note.syntax = detect_syntax(&note.body).id.to_owned();
            }
        }
    }

    pub(crate) fn build_note_syntax_styles(note: &Note, cx: &App) -> Vec<TextDecoration> {
        if note.syntax == PLAIN_TEXT_ID || note.body.is_empty() {
            return Vec::new();
        }

        let text = Rope::from_str(&note.body);
        let mut highlighter = SyntaxHighlighter::new(&note.syntax);
        highlighter.update(None, &text, None);
        highlighter
            .styles(&(0..note.body.len()), &cx.theme().highlight_theme)
            .into_iter()
            .filter(|(range, _)| !range.is_empty())
            .map(|(range, style)| TextDecoration::new(range, style))
            .collect()
    }

    pub(crate) fn build_document_syntax_decorations(
        syntax_styles: &[Vec<TextDecoration>],
        note_layouts: &[NoteLayout],
    ) -> Vec<TextDecoration> {
        let mut decorations = Vec::new();

        for (styles, layout) in syntax_styles.iter().zip(note_layouts) {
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

fn note_boundary_destination(
    cursor: usize,
    layouts: &[NoteLayout],
    document_len: usize,
    direction: NoteBoundaryDirection,
    pending: Option<PendingNoteBoundaryMove>,
) -> Option<(usize, Option<PendingNoteBoundaryMove>)> {
    let note_index = note_index_at(layouts, cursor)?;
    let note = layouts.get(note_index)?;
    let note_target = match direction {
        NoteBoundaryDirection::Start => note.range.start,
        NoteBoundaryDirection::End => note.range.end,
    };
    let is_second_press = pending.is_some_and(|pending| {
        pending.direction == direction
            && pending.note_index == note_index
            && pending.target == cursor
    });
    if is_second_press {
        let document_target = match direction {
            NoteBoundaryDirection::Start => 0,
            NoteBoundaryDirection::End => document_len,
        };
        Some((document_target, None))
    } else {
        Some((
            note_target,
            Some(PendingNoteBoundaryMove {
                direction,
                note_index,
                target: note_target,
            }),
        ))
    }
}

fn largest_line_number(note_layouts: &[NoteLayout]) -> usize {
    note_layouts
        .iter()
        .map(|layout| layout.row_count)
        .max()
        .unwrap_or(1)
        .max(1)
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

    #[test]
    fn largest_line_number_should_use_the_longest_note() {
        let mut layouts = layouts();
        layouts[1].row_count = 12;

        assert_eq!(largest_line_number(&layouts), 12);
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

    fn layouts() -> Vec<NoteLayout> {
        vec![
            NoteLayout {
                range: 0..10,
                start_row: 0,
                row_count: 1,
            },
            NoteLayout {
                range: 14..30,
                start_row: 2,
                row_count: 1,
            },
            NoteLayout {
                range: 34..48,
                start_row: 4,
                row_count: 1,
            },
        ]
    }

    #[test]
    fn move_to_start_should_target_the_active_note_on_first_press() {
        let result =
            note_boundary_destination(22, &layouts(), 48, NoteBoundaryDirection::Start, None);

        assert_eq!(result.map(|(target, _)| target), Some(14));
    }

    #[test]
    fn move_to_start_should_target_the_document_on_second_press() {
        let pending = PendingNoteBoundaryMove {
            direction: NoteBoundaryDirection::Start,
            note_index: 1,
            target: 14,
        };
        let result = note_boundary_destination(
            14,
            &layouts(),
            48,
            NoteBoundaryDirection::Start,
            Some(pending),
        );

        assert_eq!(result, Some((0, None)));
    }

    #[test]
    fn move_to_end_should_target_the_active_note_on_first_press() {
        let result =
            note_boundary_destination(22, &layouts(), 48, NoteBoundaryDirection::End, None);

        assert_eq!(result.map(|(target, _)| target), Some(30));
    }

    #[test]
    fn move_to_end_should_target_the_document_on_second_press() {
        let pending = PendingNoteBoundaryMove {
            direction: NoteBoundaryDirection::End,
            note_index: 1,
            target: 30,
        };
        let result = note_boundary_destination(
            30,
            &layouts(),
            48,
            NoteBoundaryDirection::End,
            Some(pending),
        );

        assert_eq!(result, Some((48, None)));
    }
}
