mod language;
mod model;
mod store;

use std::time::{Duration, Instant};

use anyhow::{Context as _, Result};
use gpui::{
    App, AppContext as _, Bounds, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, KeyBinding, ParentElement as _, Pixels, Render, Styled as _, Subscription, Task,
    Window, WindowBounds, WindowOptions, actions, div, prelude::FluentBuilder as _, px, size,
};
use gpui_component::{
    ActiveTheme as _, Root, RopeExt as _, Sizable as _, TITLE_BAR_HEIGHT, TitleBar,
    button::{Button, ButtonVariants as _},
    highlighter::SyntaxHighlighter,
    input::{
        Input, InputEvent, InputState, SelectAll, TextDecoration, TextDecorationCollection,
    },
    menu::{DropdownMenu as _, PopupMenuItem},
    h_flex,
    v_flex,
};
use ropey::Rope;

use crate::{
    language::{PLAIN_TEXT_ID, SYNTAXES, detect_syntax, syntax_by_id},
    model::{Note, NoteLayout, decode, encode, insert_note_after, layouts, note_index_at},
    store::Store,
};

actions!(scratchpad, [CreateNote]);

const EDITOR_CONTEXT: &str = "Scratchpad";
const SAVE_DEBOUNCE: Duration = Duration::from_millis(450);
const MAX_DIRTY_AGE: Duration = Duration::from_secs(2);
const LINE_NUMBER_GUTTER_WIDTH: f32 = 56.0;

struct Scratchpad {
    editor: Entity<InputState>,
    syntax_decorations: TextDecorationCollection,
    notes: Vec<Note>,
    note_layouts: Vec<NoteLayout>,
    store: Store,
    dirty_since: Option<Instant>,
    save_task: Option<Task<()>>,
    layout_refresh_pending: bool,
    last_viewport_width: Option<Pixels>,
    _subscriptions: Vec<Subscription>,
}

impl Scratchpad {
    fn new(
        mut notes: Vec<Note>,
        store: Store,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        detect_automatic_syntaxes(&mut notes);
        let document = encode(&notes);
        let note_layouts = layouts(&document);
        let editor = cx.new(|cx| {
            InputState::new(window, cx)
                .code_editor(PLAIN_TEXT_ID)
                .line_number(false)
                .folding(false)
                .indent_guides(false)
                .soft_wrap(true)
                .scroll_beyond_last_line(Some(4))
                .default_value(document)
                .placeholder("Type Rust, notes, or anything else…")
        });
        let syntax_decorations = editor.update(cx, |editor, cx| {
            editor.create_decorations_collection(Vec::new(), cx)
        });
        syntax_decorations.set(
            build_syntax_decorations(&notes, &note_layouts, cx),
            cx,
        );

        let quit_store = store.clone();
        let _subscriptions = vec![
            cx.subscribe_in(
                &editor,
                window,
                |this, editor, event: &InputEvent, _, cx| match event {
                    InputEvent::Change => this.editor_changed(editor, cx),
                    InputEvent::Blur => this.flush_now(cx),
                    InputEvent::Focus | InputEvent::PressEnter { .. } => {}
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.flush_now(cx);
                }
            }),
            cx.observe_in(&editor, window, |this, _, _, cx| {
                this.request_editor_layout_refresh();
                cx.notify();
            }),
            cx.on_app_quit(move |this, cx| {
                let store = quit_store.clone();
                let notes = this.notes.clone();
                cx.background_executor().spawn(async move {
                    if let Err(error) = store.save(&notes) {
                        eprintln!("Scratchpad final save failed: {error}");
                    }
                })
            }),
        ];

        let focus_handle = editor.focus_handle(cx);
        window.defer(cx, move |window, cx| focus_handle.focus(window, cx));

        Self {
            editor,
            syntax_decorations,
            notes,
            note_layouts,
            store,
            dirty_since: None,
            save_task: None,
            layout_refresh_pending: true,
            last_viewport_width: None,
            _subscriptions,
        }
    }

    fn editor_changed(&mut self, editor: &Entity<InputState>, cx: &mut Context<Self>) {
        let value = editor.read(cx).value();
        let mut notes = decode(&value, &self.notes);
        for (index, note) in notes.iter_mut().enumerate() {
            let changed = self
                .notes
                .get(index)
                .is_none_or(|previous| previous.body != note.body);
            if changed && !note.syntax_manually_selected {
                note.syntax = detect_syntax(&note.body).id.to_owned();
            }
        }
        self.notes = notes;
        self.note_layouts = layouts(&value);
        self.refresh_syntax_decorations(cx);
        self.schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    fn request_editor_layout_refresh(&mut self) {
        self.layout_refresh_pending = true;
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let dirty_since = *self.dirty_since.get_or_insert_with(Instant::now);
        let delay = if dirty_since.elapsed() >= MAX_DIRTY_AGE {
            Duration::ZERO
        } else {
            SAVE_DEBOUNCE
        };
        let store = self.store.clone();
        let notes = self.notes.clone();
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let result = cx
                .background_executor()
                .spawn(async move { store.save(&notes) })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.notes = saved;
                        this.dirty_since = None;
                    }
                    Err(error) => eprintln!("Scratchpad save failed: {error}"),
                }
                cx.notify();
            });
        }));
    }

    fn flush_now(&mut self, cx: &mut Context<Self>) {
        if self.dirty_since.is_none() {
            return;
        }
        self.save_task.take();
        let store = self.store.clone();
        let notes = self.notes.clone();
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.save(&notes) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.notes = saved;
                        this.dirty_since = None;
                    }
                    Err(error) => eprintln!("Scratchpad save failed: {error}"),
                }
                cx.notify();
            });
        }));
    }

    fn create_note(&mut self, _: &CreateNote, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        let cursor = self.editor.read(cx).cursor();
        let active = note_index_at(&self.note_layouts, cursor)
            .unwrap_or_else(|| self.notes.len().saturating_sub(1));
        let inserted = insert_note_after(&mut self.notes, active);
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
        self.dirty_since.get_or_insert_with(Instant::now);
        self.schedule_save(cx);
        self.request_editor_layout_refresh();
        cx.notify();
    }

    fn select_note_or_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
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

    fn select_syntax(
        &mut self,
        note_index: usize,
        syntax_id: &'static str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.notes.get_mut(note_index) else {
            return;
        };
        note.syntax = syntax_by_id(syntax_id).id.to_owned();
        note.syntax_manually_selected = true;
        self.refresh_syntax_decorations(cx);
        self.dirty_since.get_or_insert_with(Instant::now);
        self.schedule_save(cx);
        cx.notify();
    }

    fn select_auto_syntax(
        &mut self,
        note_index: usize,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(note) = self.notes.get_mut(note_index) else {
            return;
        };
        note.syntax_manually_selected = false;
        note.syntax = detect_syntax(&note.body).id.to_owned();
        self.refresh_syntax_decorations(cx);
        self.dirty_since.get_or_insert_with(Instant::now);
        self.schedule_save(cx);
        cx.notify();
    }

    fn refresh_syntax_decorations(&self, cx: &mut Context<Self>) {
        self.syntax_decorations.set(
            build_syntax_decorations(&self.notes, &self.note_layouts, cx),
            cx,
        );
    }

    fn visible_note_rows(&self, cx: &App) -> (Vec<gpui::AnyElement>, Vec<gpui::AnyElement>) {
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
}

impl Focusable for Scratchpad {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for Scratchpad {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let viewport_width = window.viewport_size().width;
        if self.last_viewport_width != Some(viewport_width) {
            self.last_viewport_width = Some(viewport_width);
            self.request_editor_layout_refresh();
        }
        if self.layout_refresh_pending {
            self.layout_refresh_pending = false;
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }

        let (backgrounds, line_numbers) = self.visible_note_rows(cx);
        let active_note_index = note_index_at(&self.note_layouts, self.editor.read(cx).cursor())
            .unwrap_or_else(|| self.notes.len().saturating_sub(1));
        let active_note = self.notes.get(active_note_index);
        let active_syntax = active_note
            .map(|note| syntax_by_id(&note.syntax))
            .unwrap_or_else(|| syntax_by_id(PLAIN_TEXT_ID));
        let active_is_automatic =
            active_note.is_none_or(|note| !note.syntax_manually_selected);
        let view = cx.entity();
        let syntax_selector = Button::new("syntax-selector")
            .xsmall()
            .ghost()
            .label(active_syntax.label)
            .dropdown_menu(move |menu, window, _| {
                let auto_view = view.clone();
                let mut menu = menu
                    .min_w(px(190.0))
                    .item(
                        PopupMenuItem::new("Auto Detect")
                            .checked(active_is_automatic)
                            .on_click(window.listener_for(
                                &auto_view,
                                move |this, _, window, cx| {
                                    this.select_auto_syntax(active_note_index, window, cx);
                                },
                            )),
                    )
                    .separator();

                for syntax in SYNTAXES {
                    let item_view = view.clone();
                    menu = menu.item(
                        PopupMenuItem::new(syntax.label)
                            .checked(!active_is_automatic && syntax.id == active_syntax.id)
                            .on_click(window.listener_for(
                                &item_view,
                                move |this, _, window, cx| {
                                    this.select_syntax(
                                        active_note_index,
                                        syntax.id,
                                        window,
                                        cx,
                                    );
                                },
                            )),
                    );
                }
                menu
            });

        v_flex()
            .id("scratchpad")
            .key_context(EDITOR_CONTEXT)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .capture_action(cx.listener(Self::create_note))
            .capture_action(cx.listener(Self::select_note_or_all))
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .pr_3()
                        .justify_between()
                        .child(div().text_sm().child("Scratchpad"))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(syntax_selector)
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("⌘↵  New note"),
                                ),
                        ),
                ),
            )
            .child(
                div()
                    .id("editor-body")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .children(backgrounds)
                    .child(
                        Input::new(&self.editor)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .pl(px(LINE_NUMBER_GUTTER_WIDTH))
                            .h_full(),
                    )
                    .children(line_numbers),
            )
    }
}

fn detect_automatic_syntaxes(notes: &mut [Note]) {
    for note in notes {
        if !note.syntax_manually_selected {
            note.syntax = detect_syntax(&note.body).id.to_owned();
        }
    }
}

fn build_syntax_decorations(
    notes: &[Note],
    note_layouts: &[NoteLayout],
    cx: &App,
) -> Vec<TextDecoration> {
    let mut decorations = Vec::new();

    for (note, layout) in notes.iter().zip(note_layouts) {
        if note.syntax == PLAIN_TEXT_ID || note.body.is_empty() {
            continue;
        }

        let text = Rope::from_str(&note.body);
        let mut highlighter = SyntaxHighlighter::new(&note.syntax);
        highlighter.update(None, &text, None);
        decorations.extend(
            highlighter
                .styles(&(0..note.body.len()), &cx.theme().highlight_theme)
                .into_iter()
                .filter(|(range, _)| !range.is_empty())
                .map(|(range, style)| {
                    TextDecoration::new(
                        layout.range.start + range.start..layout.range.start + range.end,
                        style,
                    )
                }),
        );
    }

    decorations
}

fn run() -> Result<()> {
    let store = Store::open_default().context("failed to open the Scratchpad database")?;
    let notes = store.load().context("failed to load notes")?;
    gpui_platform::application().run(move |cx: &mut App| {
        gpui_component::init(cx);
        #[cfg(target_os = "macos")]
        cx.bind_keys([KeyBinding::new("cmd-enter", CreateNote, None)]);
        #[cfg(not(target_os = "macos"))]
        cx.bind_keys([KeyBinding::new("ctrl-enter", CreateNote, None)]);

        let window_options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(860.0), px(680.0)),
                cx,
            ))),
            app_id: Some("dev.scratchpad.Scratchpad".to_owned()),
            titlebar: Some(TitleBar::title_bar_options()),
            ..Default::default()
        };

        let notes_for_window = notes.clone();
        let store_for_window = store.clone();
        if let Err(error) = cx.open_window(window_options, move |window, cx| {
            let view = cx.new(|cx| Scratchpad::new(notes_for_window, store_for_window, window, cx));
            cx.new(|cx| Root::new(view, window, cx))
        }) {
            eprintln!("failed to open Scratchpad window: {error}");
            cx.quit();
        }
    });

    Ok(())
}

fn main() {
    if let Err(error) = run() {
        eprintln!("Scratchpad could not start: {error:#}");
    }
}
