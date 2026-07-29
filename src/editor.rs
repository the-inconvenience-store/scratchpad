use gpui::{
    App, Context, Entity, IntoElement, ParentElement as _, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, RopeExt as _, TITLE_BAR_HEIGHT,
    highlighter::SyntaxHighlighter,
    input::{InputState, SelectAll, TextDecoration},
};
use ropey::Rope;

use crate::{
    app::{LINE_NUMBER_GUTTER_WIDTH, Scratchpad},
    keybinds::CreateNote,
    language::{PLAIN_TEXT_ID, detect_syntax, syntax_by_id},
    model::{Note, NoteLayout, decode, encode, insert_note_after, layouts, note_index_at},
};

impl Scratchpad {
    pub(crate) fn editor_changed(
        &mut self,
        editor: &Entity<InputState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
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

    pub(crate) fn select_note_or_all(
        &mut self,
        _: &SelectAll,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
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
                        .w(px(LINE_NUMBER_GUTTER_WIDTH))
                        .h(line_number_height)
                        .pr_3()
                        .flex()
                        .items_center()
                        .justify_end()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child((row - note.start_row + 1).to_string())
                        .into_any_element(),
                );
            }
        }

        (backgrounds, line_numbers)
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
