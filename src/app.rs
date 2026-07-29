use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    App, AppContext as _, Context, Entity, FocusHandle, Focusable, InteractiveElement as _,
    IntoElement, MouseMoveEvent, ParentElement as _, Pixels, Render, Styled as _, Subscription,
    Task, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Root, Sizable as _, TITLE_BAR_HEIGHT, Theme, TitleBar,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{Input, InputEvent, InputState, TextDecoration, TextDecorationCollection},
    kbd::Kbd,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};

use crate::{
    calculation::{
        CalculationCompletionProvider, CalculationState, ProtectedResult, calculation_snapshot,
    },
    editor::PendingBlockBoundaryMove,
    editor_preferences::EditorPreferences,
    keybinds::{CreateBlock, KeybindingConfig, SCRATCHPAD_CONTEXT},
    language::{PLAIN_TEXT_ID, SYNTAXES, syntax_by_id},
    model::{Block, BlockLayout, block_index_at, encode, layouts},
    settings::{SettingsView, register_settings_launcher},
    spellcheck::SpellcheckPreference,
    store::Store,
    theme_preferences::ThemePreference,
};

const SAVE_DEBOUNCE: Duration = Duration::from_millis(450);
const MAX_DIRTY_AGE: Duration = Duration::from_secs(2);
// gpui-component installs its hover popover after 150 ms without notifying the
// editor to repaint. Refresh just after that delay so the new popover is shown.
const HOVER_REPAINT_DELAY: Duration = Duration::from_millis(175);

pub struct Scratchpad {
    pub(crate) editor: Entity<InputState>,
    pub(crate) calculation_decorations: TextDecorationCollection,
    pub(crate) syntax_decorations: TextDecorationCollection,
    pub(crate) spellcheck_decorations: TextDecorationCollection,
    pub(crate) syntax_styles: Vec<Vec<TextDecoration>>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) block_layouts: Vec<BlockLayout>,
    store: Store,
    dirty_since: Option<Instant>,
    save_task: Option<Task<()>>,
    pub(crate) spellcheck_enabled: bool,
    pub(crate) spellcheck_task: Option<Task<()>>,
    pub(crate) calculations_enabled: bool,
    pub(crate) calculation_completion_provider: Rc<CalculationCompletionProvider>,
    pub(crate) calculation_task: Option<Task<()>>,
    pub(crate) calculation_results: Vec<ProtectedResult>,
    pub(crate) calculation_variables: Vec<std::ops::Range<usize>>,
    pub(crate) applying_calculation_update: bool,
    pub(crate) pending_block_boundary_move: Option<PendingBlockBoundaryMove>,
    pub(crate) layout_refresh_pending: bool,
    pub(crate) last_viewport_width: Option<Pixels>,
    pub(crate) folding_enabled: Rc<Cell<bool>>,
    hover_repaint_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Scratchpad {
    pub fn new(
        mut blocks: Vec<Block>,
        store: Store,
        keybindings: KeybindingConfig,
        editor_preferences: EditorPreferences,
        theme_preference: ThemePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::detect_automatic_syntaxes(&mut blocks);
        let document = encode(&blocks);
        let block_layouts = layouts(&document);
        let (calculations_enabled, calculation_rates) = calculation_snapshot(cx);
        let calculation_completion_provider = CalculationCompletionProvider::new(
            calculations_enabled,
            blocks.clone(),
            calculation_rates,
        );
        let completion_provider_for_editor = calculation_completion_provider.clone();
        let hover_provider_for_editor = calculation_completion_provider.clone();
        let editor_preferences_for_state = editor_preferences.clone();
        let editor = cx.new(|cx| {
            let mut editor = editor_preferences_for_state.configure(
                InputState::new(window, cx)
                    .code_editor(PLAIN_TEXT_ID)
                    .line_number(false)
                    .default_value(document)
                    .placeholder("Type code, prose, or anything else…"),
            );
            editor.lsp.completion_provider = Some(completion_provider_for_editor);
            editor.lsp.hover_provider = Some(hover_provider_for_editor);
            editor
        });
        let calculation_decorations = editor.update(cx, |editor, cx| {
            editor.create_decorations_collection(Vec::new(), cx)
        });
        let syntax_decorations = editor.update(cx, |editor, cx| {
            editor.create_decorations_collection(Vec::new(), cx)
        });
        let spellcheck_decorations = editor.update(cx, |editor, cx| {
            editor.create_decorations_collection(Vec::new(), cx)
        });
        let folding_enabled = Rc::new(Cell::new(editor_preferences.folding));
        let syntax_styles = blocks
            .iter()
            .map(|block| Self::build_block_syntax_styles(block, cx))
            .collect::<Vec<_>>();
        syntax_decorations.set(
            Self::build_document_syntax_decorations(&syntax_styles, &block_layouts),
            cx,
        );
        let editor_for_settings = editor.clone();
        let settings = cx.new(|cx| {
            SettingsView::new(
                store.clone(),
                keybindings,
                editor_preferences,
                theme_preference,
                editor_for_settings,
                folding_enabled.clone(),
                cx,
            )
        });
        register_settings_launcher(cx.entity_id(), settings.clone(), cx);

        let quit_store = store.clone();
        let spellcheck_enabled = cx.global::<SpellcheckPreference>().enabled;
        let _subscriptions = vec![
            cx.observe_global::<SpellcheckPreference>(|this, cx| {
                this.spellcheck_enabled = cx.global::<SpellcheckPreference>().enabled;
                this.schedule_spellcheck(cx);
            }),
            cx.observe_global_in::<CalculationState>(window, |this, window, cx| {
                this.calculations_enabled = calculation_snapshot(cx).0;
                this.sync_calculation_completion_provider(cx);
                if this.calculations_enabled {
                    this.schedule_calculations(window, cx);
                } else {
                    this.clear_calculations(cx);
                }
            }),
            cx.observe_global::<Theme>(|this, cx| {
                this.syntax_styles = this
                    .blocks
                    .iter()
                    .map(|block| Self::build_block_syntax_styles(block, cx))
                    .collect();
                this.refresh_syntax_decorations(cx);
                this.refresh_calculation_decorations(cx);
                this.schedule_spellcheck(cx);
                cx.notify();
            }),
            cx.subscribe_in(
                &editor,
                window,
                |this, editor, event: &InputEvent, window, cx| match event {
                    InputEvent::Change => this.editor_changed(editor, window, cx),
                    InputEvent::Blur => this.flush_now(cx),
                    InputEvent::Focus | InputEvent::PressEnter { .. } => {}
                },
            ),
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.flush_now(cx);
                }
            }),
            cx.observe_in(&editor, window, |this, editor, _, cx| {
                if this
                    .pending_block_boundary_move
                    .is_some_and(|pending| editor.read(cx).cursor() != pending.target)
                {
                    this.pending_block_boundary_move = None;
                }
                this.request_editor_layout_refresh();
                cx.notify();
            }),
            cx.on_app_quit(move |this, cx| {
                let store = quit_store.clone();
                let blocks = this.blocks.clone();
                cx.background_executor().spawn(async move {
                    if let Err(error) = store.save(&blocks) {
                        eprintln!("Scratchpad final save failed: {error}");
                    }
                })
            }),
        ];

        let focus_handle = editor.focus_handle(cx);
        window.defer(cx, move |window, cx| focus_handle.focus(window, cx));

        let mut scratchpad = Self {
            editor,
            calculation_decorations,
            syntax_decorations,
            spellcheck_decorations,
            syntax_styles,
            blocks,
            block_layouts,
            store,
            dirty_since: None,
            save_task: None,
            spellcheck_enabled,
            spellcheck_task: None,
            calculations_enabled,
            calculation_completion_provider,
            calculation_task: None,
            calculation_results: Vec::new(),
            calculation_variables: Vec::new(),
            applying_calculation_update: false,
            pending_block_boundary_move: None,
            layout_refresh_pending: true,
            last_viewport_width: None,
            folding_enabled,
            hover_repaint_task: None,
            _subscriptions,
        };
        scratchpad.schedule_spellcheck(cx);
        scratchpad.schedule_calculations(window, cx);
        scratchpad
    }

    pub(crate) fn request_editor_layout_refresh(&mut self) {
        self.layout_refresh_pending = true;
    }

    fn repaint_editor_after_hover_delay(
        &mut self,
        _: &MouseMoveEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.hover_repaint_task.take();
        let editor = self.editor.clone();
        self.hover_repaint_task = Some(cx.spawn(async move |_, cx| {
            cx.background_executor().timer(HOVER_REPAINT_DELAY).await;
            editor.update(cx, |_, cx| cx.notify());
        }));
    }

    pub(crate) fn mark_dirty_and_schedule_save(&mut self, cx: &mut Context<Self>) {
        self.dirty_since.get_or_insert_with(Instant::now);
        self.schedule_save(cx);
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let dirty_since = *self.dirty_since.get_or_insert_with(Instant::now);
        let delay = if dirty_since.elapsed() >= MAX_DIRTY_AGE {
            Duration::ZERO
        } else {
            SAVE_DEBOUNCE
        };
        let store = self.store.clone();
        let blocks = self.blocks.clone();
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let result = cx
                .background_executor()
                .spawn(async move { store.save(&blocks) })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.blocks = saved;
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
        let blocks = self.blocks.clone();
        self.save_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.save(&blocks) })
                .await;
            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(saved) => {
                        this.blocks = saved;
                        this.dirty_since = None;
                    }
                    Err(error) => eprintln!("Scratchpad save failed: {error}"),
                }
                cx.notify();
            });
        }));
    }

    fn render_syntax_selector(
        &self,
        active_block_index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active_block = self.blocks.get(active_block_index);
        let active_syntax = active_block
            .map(|block| syntax_by_id(&block.syntax))
            .unwrap_or_else(|| syntax_by_id(PLAIN_TEXT_ID));
        let active_is_automatic = active_block.is_none_or(|block| !block.syntax_manually_selected);
        let view = cx.entity();

        Button::new("syntax-selector")
            .xsmall()
            .ghost()
            .label(active_syntax.label)
            .dropdown_menu(move |menu, window, _| {
                let auto_view = view.clone();
                let mut menu = menu
                    .min_w(px(190.0))
                    .max_h(
                        (window.viewport_size().height - TITLE_BAR_HEIGHT - px(8.0)).max(px(64.0)),
                    )
                    .scrollable(true)
                    .item(
                        PopupMenuItem::new("Auto Detect")
                            .checked(active_is_automatic)
                            .on_click(window.listener_for(
                                &auto_view,
                                move |this, _, window, cx| {
                                    this.select_auto_syntax(active_block_index, window, cx);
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
                                    this.select_syntax(active_block_index, syntax.id, window, cx);
                                },
                            )),
                    );
                }
                menu
            })
            .into_any_element()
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

        let (line_number_gutter_width, editor_left_padding) =
            self.line_number_gutter_layout(window, cx);
        let (backgrounds, line_numbers) = self.visible_block_rows(line_number_gutter_width, cx);
        let active_block_index = block_index_at(&self.block_layouts, self.editor.read(cx).cursor())
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let syntax_selector = self.render_syntax_selector(active_block_index, cx);
        let new_block_shortcut =
            Kbd::binding_for_action(&CreateBlock, Some(SCRATCHPAD_CONTEXT), window);
        let dialog_layer = Root::render_dialog_layer(window, cx);

        v_flex()
            .id("scratchpad")
            .key_context(SCRATCHPAD_CONTEXT)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .capture_action(cx.listener(Self::create_block))
            .capture_action(cx.listener(Self::move_to_block_start))
            .capture_action(cx.listener(Self::move_to_block_end))
            .capture_action(cx.listener(Self::select_block_or_all))
            .child(
                TitleBar::new().child(
                    h_flex()
                        .w_full()
                        .pr_3()
                        .justify_between()
                        .child(div().text_sm().child("Scratchpad"))
                        .child(h_flex().gap_2().child(syntax_selector).when_some(
                            new_block_shortcut,
                            |bar, shortcut| {
                                bar.child(
                                    h_flex()
                                        .gap_1()
                                        .text_xs()
                                        .text_color(cx.theme().muted_foreground)
                                        .child(shortcut)
                                        .child("New block"),
                                )
                            },
                        )),
                ),
            )
            .child(
                div()
                    .id("editor-body")
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .on_mouse_move(cx.listener(Self::repaint_editor_after_hover_delay))
                    .children(backgrounds)
                    .child(
                        Input::new(&self.editor)
                            .appearance(false)
                            .bordered(false)
                            .focus_bordered(false)
                            .pl(editor_left_padding)
                            .py_0()
                            .h_full(),
                    )
                    .children(line_numbers),
            )
            .children(dialog_layer)
    }
}
