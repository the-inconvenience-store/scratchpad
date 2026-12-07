use std::{
    cell::{Cell, RefCell},
    collections::{BTreeSet, HashMap},
    rc::Rc,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    App, AppContext as _, Context, DismissEvent, Entity, EntityId, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, MouseMoveEvent, ParentElement as _, Pixels, Render,
    SharedString, Styled as _, Subscription, Task, Window, div, px,
};
use gpui_component::{
    ActiveTheme as _, Root, Sizable as _, Theme, TitleBar,
    button::{Button, ButtonVariants as _},
    input::{Input, InputEvent, InputState, TextDecoration, TextDecorationCollection},
    menu::{PopupMenu, PopupMenuItem},
    popover::Popover,
    v_flex,
};
use gpui_whiteboard::{BoardThumbnailView, Scene, WhiteboardStyle, WhiteboardView};

use crate::{
    calculation::{
        CalculationCompletionProvider, CalculationState, ProtectedResult, calculation_snapshot,
    },
    collaboration::Collaboration,
    documents::Document,
    editor::{GutterLayoutCache, PendingBlockBoundaryMove},
    editor_preferences::EditorPreferences,
    global_capture::GlobalCaptureService,
    keybinds::{
        BindingId, ChangeSyntax, KeybindingConfig, SCRATCHPAD_CONTEXT, WHITEBOARD_CONTEXT,
        WHITEBOARD_PREVIEW_SELECTED_KEY_CONTEXT, WHITEBOARD_TEXT_EDITING_CONTEXT,
        WhiteboardBinding,
    },
    language::{PLAIN_TEXT_ID, SYNTAXES, syntax_by_id},
    model::{Block, BlockLayout, block_index_at, encode_for_editor, layouts},
    settings::{KeybindingChanged, SettingsLiveState, SettingsView, register_settings_launcher},
    spellcheck::SpellcheckPreference,
    store::Store,
    theme_preferences::ThemePreference,
    whiteboard::style_from_theme,
};

const SAVE_DEBOUNCE: Duration = Duration::from_millis(450);
const MAX_DIRTY_AGE: Duration = Duration::from_secs(2);
pub(crate) const SCRATCHPAD_TITLE_BAR_HEIGHT: Pixels = px(32.0);
pub(crate) const SCRATCHPAD_TITLE_BAR_HOVER_GROUP: &str = "scratchpad-title-bar";
// gpui-component installs its hover popover after 150 ms without notifying the
// editor to repaint. Refresh just after that delay so the new popover is shown.
const HOVER_REPAINT_DELAY: Duration = Duration::from_millis(175);

pub struct Scratchpad {
    pub(crate) editor: Entity<InputState>,
    pub(crate) editor_document: SharedString,
    pub(crate) calculation_decorations: TextDecorationCollection,
    pub(crate) syntax_decorations: TextDecorationCollection,
    pub(crate) spellcheck_decorations: TextDecorationCollection,
    pub(crate) syntax_styles: Vec<Vec<TextDecoration>>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) block_layouts: Vec<BlockLayout>,
    pub(crate) documents: Vec<Document>,
    pub(crate) active_document_id: i64,
    pub(crate) switching_document: bool,
    pub(crate) store: Store,
    pub(crate) dirty_since: Option<Instant>,
    pub(crate) dirty_block_ids: BTreeSet<i64>,
    pub(crate) settled_whiteboards: HashMap<EntityId, Arc<Scene>>,
    pub(crate) settled_assignment_bounds: Vec<crate::collaboration::assignments::Fallback>,
    pub(crate) save_generation: u64,
    pub(crate) save_task: Option<Task<()>>,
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
    pub(crate) whiteboard_rows: usize,
    pub(crate) last_viewport_height: Option<Pixels>,
    pub(crate) whiteboards: Vec<Option<Entity<WhiteboardView>>>,
    pub(crate) whiteboard_thumbnails: Vec<Option<Entity<BoardThumbnailView>>>,
    pub(crate) whiteboard_style: Rc<RefCell<WhiteboardStyle>>,
    pub(crate) editing_whiteboard: Option<EntityId>,
    pub(crate) selected_whiteboard: Option<EntityId>,
    pub(crate) whiteboard_preview_focus: FocusHandle,
    pub(crate) folding_enabled: Rc<Cell<bool>>,
    pub(crate) gutter_layout_cache: Option<GutterLayoutCache>,
    pub(crate) settings: Entity<SettingsView>,
    pub(crate) collaboration: Collaboration,
    syntax_selector_open: bool,
    syntax_menu: Option<Entity<PopupMenu>>,
    pub(crate) footer_timestamp: String,
    pub(crate) footer_clock_task: Option<Task<()>>,
    hover_repaint_task: Option<Task<()>>,
    pub(crate) global_capture_task: Option<Task<()>>,
    pub(crate) cli_open_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

pub struct ScratchpadInit {
    pub blocks: Vec<Block>,
    pub documents: Vec<Document>,
    pub active_document_id: i64,
    pub store: Store,
    pub keybindings: KeybindingConfig,
    pub editor_preferences: EditorPreferences,
    pub theme_preference: ThemePreference,
    pub global_capture: GlobalCaptureService,
    pub focus_editor: bool,
}

impl Scratchpad {
    pub fn new(init: ScratchpadInit, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let ScratchpadInit {
            mut blocks,
            documents,
            active_document_id,
            store,
            keybindings,
            editor_preferences,
            theme_preference,
            global_capture,
            focus_editor,
        } = init;
        Self::detect_automatic_syntaxes(&mut blocks);
        let initial_line_height = cx.theme().mono_font_size * 1.4;
        let whiteboard_rows =
            Self::whiteboard_rows_for_viewport(window.viewport_size().height, initial_line_height);
        let document: SharedString = encode_for_editor(&blocks, whiteboard_rows).into();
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
                    .default_value(document.clone())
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
                SettingsLiveState {
                    folding_enabled: folding_enabled.clone(),
                    global_capture: global_capture.clone(),
                },
                cx,
            )
        });
        register_settings_launcher(cx.entity_id(), settings.clone(), cx);

        let quit_store = store.clone();
        let spellcheck_enabled = cx.global::<SpellcheckPreference>().enabled;
        let whiteboard_style = Rc::new(RefCell::new(style_from_theme(cx.theme())));
        let whiteboard_style_for_theme = whiteboard_style.clone();
        let _subscriptions = vec![
            cx.subscribe(&settings, |this, _, event: &KeybindingChanged, cx| {
                if event.id == BindingId::Whiteboard(WhiteboardBinding::Pan) {
                    this.set_whiteboard_temporary_pan_binding(&event.binding, cx);
                }
            }),
            cx.observe_global::<SpellcheckPreference>(|this, cx| {
                this.spellcheck_enabled = cx.global::<SpellcheckPreference>().enabled;
                this.invalidate_whiteboard_text_features(cx);
                this.schedule_spellcheck(cx);
            }),
            cx.observe_global_in::<CalculationState>(window, |this, window, cx| {
                this.calculations_enabled = calculation_snapshot(cx).0;
                this.invalidate_whiteboard_text_features(cx);
                this.sync_calculation_completion_provider(cx);
                if this.calculations_enabled {
                    this.schedule_calculations(window, cx);
                } else {
                    this.clear_calculations(cx);
                }
            }),
            cx.observe_global::<Theme>(move |this, cx| {
                *whiteboard_style_for_theme.borrow_mut() = style_from_theme(cx.theme());
                this.invalidate_whiteboard_text_features(cx);
                this.refresh_whiteboard_thumbnails(cx);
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
                this.save_task.take();
                this.serialize_dirty_whiteboards_now();
                let store = quit_store.clone();
                let blocks = this.blocks.clone();
                let changed_block_count = this.changed_block_count();
                let assignment_bounds = this.settled_assignment_bounds.clone();
                let document_id = this.active_document_id;
                let sequence = store.reserve_save();
                cx.background_executor().spawn(async move {
                    if let Err(error) = store.save_snapshot(
                        document_id,
                        blocks,
                        changed_block_count,
                        sequence,
                        &assignment_bounds,
                    ) {
                        eprintln!("Scratchpad final save failed: {error}");
                    }
                })
            }),
        ];

        if focus_editor {
            let focus_handle = editor.focus_handle(cx);
            window.defer(cx, move |window, cx| focus_handle.focus(window, cx));
        }

        let mut scratchpad = Self {
            editor,
            editor_document: document,
            calculation_decorations,
            syntax_decorations,
            spellcheck_decorations,
            syntax_styles,
            blocks,
            block_layouts,
            documents,
            active_document_id,
            switching_document: false,
            store,
            dirty_since: None,
            dirty_block_ids: BTreeSet::new(),
            settled_whiteboards: HashMap::new(),
            settled_assignment_bounds: Vec::new(),
            save_generation: 0,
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
            whiteboard_rows,
            last_viewport_height: None,
            whiteboards: Vec::new(),
            whiteboard_thumbnails: Vec::new(),
            whiteboard_style,
            editing_whiteboard: None,
            selected_whiteboard: None,
            whiteboard_preview_focus: cx.focus_handle(),
            folding_enabled,
            gutter_layout_cache: None,
            settings,
            collaboration: Collaboration::default(),
            syntax_selector_open: false,
            syntax_menu: None,
            footer_timestamp: crate::footer::formatted_local_time(),
            footer_clock_task: None,
            hover_repaint_task: None,
            global_capture_task: None,
            cli_open_task: None,
            _subscriptions,
        };
        scratchpad.start_footer_clock(cx);
        scratchpad.start_global_capture_task(global_capture, window, cx);
        scratchpad.rebuild_whiteboards(cx);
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
        self.save_generation = self.save_generation.wrapping_add(1);
        self.schedule_save(cx);
    }

    pub(crate) fn changed_block_count(&self) -> usize {
        self.dirty_block_ids.len()
            + self
                .blocks
                .iter()
                .filter(|block| block.id.is_none())
                .count()
    }

    fn schedule_save(&mut self, cx: &mut Context<Self>) {
        let dirty_since = *self.dirty_since.get_or_insert_with(Instant::now);
        let delay = if dirty_since.elapsed() >= MAX_DIRTY_AGE {
            Duration::ZERO
        } else {
            SAVE_DEBOUNCE
        };
        self.start_save_task(delay, cx);
    }

    fn start_save_task(&mut self, delay: Duration, cx: &mut Context<Self>) {
        self.save_task = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(delay).await;
            let Ok((document_id, generation, snapshots)) = this.update(cx, |this, _| {
                (
                    this.active_document_id,
                    this.save_generation,
                    this.dirty_whiteboard_snapshots(),
                )
            }) else {
                return;
            };
            let serialized = cx
                .background_executor()
                .spawn(async move {
                    snapshots
                        .into_iter()
                        .map(|(index, scene)| (index, scene.to_json()))
                        .collect::<Vec<_>>()
                })
                .await;
            let Ok(Some((store, blocks, changed_block_count, sequence, assignment_bounds))) = this
                .update(cx, |this, _| {
                    if this.active_document_id != document_id || this.save_generation != generation
                    {
                        return None;
                    }
                    this.apply_serialized_whiteboards(serialized);
                    Some((
                        this.store.clone(),
                        this.blocks.clone(),
                        this.changed_block_count(),
                        this.store.reserve_save(),
                        this.settled_assignment_bounds.clone(),
                    ))
                })
            else {
                return;
            };
            let result = cx
                .background_executor()
                .spawn(async move {
                    store.save_snapshot(
                        document_id,
                        blocks,
                        changed_block_count,
                        sequence,
                        &assignment_bounds,
                    )
                })
                .await;

            let _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Some(saved)) => {
                        if this.active_document_id == document_id
                            && this.save_generation == generation
                        {
                            this.blocks = saved;
                            this.dirty_since = None;
                            this.dirty_block_ids.clear();
                            this.settled_whiteboards.clear();
                            this.settled_assignment_bounds.clear();
                        }
                    }
                    Ok(None) => {}
                    Err(error)
                        if error.is_writer_busy()
                            && this.active_document_id == document_id
                            && this.save_generation == generation
                            && this.dirty_since.is_some() =>
                    {
                        this.start_save_task(SAVE_DEBOUNCE, cx);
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
        self.start_save_task(Duration::ZERO, cx);
    }

    pub(crate) fn render_syntax_selector(
        &self,
        active_block_index: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active_block = self.blocks.get(active_block_index);
        let active_syntax = active_block
            .map(|block| syntax_by_id(&block.syntax))
            .unwrap_or_else(|| syntax_by_id(PLAIN_TEXT_ID));
        let view = cx.entity();
        let mut selector = Popover::new("syntax-selector-popover")
            .appearance(false)
            .overlay_closable(true)
            .open(self.syntax_selector_open)
            .on_open_change({
                let view = view.clone();
                move |open, window, cx| {
                    view.update(cx, |this, cx| {
                        if *open {
                            this.open_syntax_selector(window, cx);
                        } else {
                            this.close_syntax_selector(window, cx);
                        }
                    });
                }
            })
            .trigger(
                Button::new("syntax-selector")
                    .xsmall()
                    .ghost()
                    .label(active_syntax.label),
            );

        if let Some(menu) = self.syntax_menu.clone() {
            let menu_focus = menu.focus_handle(cx);
            selector = selector
                .track_focus(&menu_focus)
                .content(move |_, _, _| menu.clone());
        }

        selector.into_any_element()
    }

    fn open_syntax_selector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(menu) = self.syntax_menu.as_ref() {
            menu.focus_handle(cx).focus(window, cx);
            return;
        }

        let active_block_index = block_index_at(&self.block_layouts, self.editor.read(cx).cursor())
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let active_block = self.blocks.get(active_block_index);
        let active_syntax = active_block
            .map(|block| syntax_by_id(&block.syntax))
            .unwrap_or_else(|| syntax_by_id(PLAIN_TEXT_ID));
        let active_is_automatic = active_block.is_none_or(|block| !block.syntax_manually_selected);
        let editor_focus = self.editor.focus_handle(cx);
        let view = cx.entity();
        let menu = PopupMenu::build(window, cx, {
            let view = view.clone();
            move |menu, window, _| {
                let auto_view = view.clone();
                let mut menu = menu
                    .action_context(editor_focus)
                    .min_w(px(190.0))
                    .max_h(
                        (window.viewport_size().height - SCRATCHPAD_TITLE_BAR_HEIGHT - px(8.0))
                            .max(px(64.0)),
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
            }
        });
        window
            .subscribe(&menu, cx, {
                let view = view.clone();
                move |_, _: &DismissEvent, window, cx| {
                    view.update(cx, |this, cx| {
                        this.close_syntax_selector(window, cx);
                    });
                }
            })
            .detach();
        self.syntax_selector_open = true;
        self.syntax_menu = Some(menu.clone());
        menu.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn close_syntax_selector(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.syntax_selector_open = false;
        self.syntax_menu = None;
        self.editor.focus_handle(cx).focus(window, cx);
        cx.notify();
    }

    fn change_syntax(&mut self, _: &ChangeSyntax, window: &mut Window, cx: &mut Context<Self>) {
        cx.stop_propagation();
        self.open_syntax_selector(window, cx);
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
        let preview_size_changed = self.last_viewport_width != Some(viewport_width)
            || self.last_viewport_height != Some(window.viewport_size().height);
        if self.last_viewport_width != Some(viewport_width) {
            self.last_viewport_width = Some(viewport_width);
            self.request_editor_layout_refresh();
        }
        self.refresh_whiteboard_placeholder_rows(window, cx);
        if preview_size_changed {
            self.refresh_whiteboard_thumbnails(cx);
        }
        if self.layout_refresh_pending {
            self.layout_refresh_pending = false;
            cx.on_next_frame(window, |_, _, cx| cx.notify());
        }

        let (line_number_gutter_width, editor_left_padding) =
            self.line_number_gutter_layout(window, cx);
        let (backgrounds, line_numbers) = self.visible_block_rows(line_number_gutter_width, cx);
        let whiteboard_previews = self.render_whiteboard_previews(cx);
        let whiteboard_hit_areas = self.render_whiteboard_hit_areas(cx);
        let active_block_index = block_index_at(&self.block_layouts, self.editor.read(cx).cursor())
            .unwrap_or_else(|| self.blocks.len().saturating_sub(1));
        let footer = self.render_footer(active_block_index, cx);
        let document_tabs = self.render_document_tabs(cx);
        let dialog_layer = Root::render_dialog_layer(window, cx);
        let editor_body = if let Some(board) = self.active_whiteboard() {
            let key_context = if board.read(cx).is_editing_text() {
                WHITEBOARD_TEXT_EDITING_CONTEXT
            } else {
                WHITEBOARD_CONTEXT
            };
            div()
                .id("editor-body")
                .key_context(key_context)
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .child(board)
                .into_any_element()
        } else {
            div()
                .id("editor-body")
                .relative()
                .flex_1()
                .min_h_0()
                .overflow_hidden()
                .on_mouse_move(cx.listener(Self::repaint_editor_after_hover_delay))
                .child(backgrounds)
                .children(whiteboard_previews)
                .child(
                    Input::new(&self.editor)
                        .appearance(false)
                        .bordered(false)
                        .focus_bordered(false)
                        .pl(editor_left_padding)
                        .py_0()
                        .h_full(),
                )
                .children(line_numbers)
                .children(whiteboard_hit_areas)
                .child(footer)
                .into_any_element()
        };

        let scratchpad_key_context = if self.selected_whiteboard.is_some() {
            WHITEBOARD_PREVIEW_SELECTED_KEY_CONTEXT
        } else {
            SCRATCHPAD_CONTEXT
        };

        v_flex()
            .id("scratchpad")
            .key_context(scratchpad_key_context)
            .track_focus(&self.whiteboard_preview_focus)
            .size_full()
            .overflow_hidden()
            .bg(cx.theme().background)
            .capture_key_down(cx.listener(Self::capture_selected_whiteboard_key))
            .capture_key_down(cx.listener(Self::capture_whiteboard_escape))
            .capture_action(cx.listener(Self::create_block_after))
            .capture_action(cx.listener(Self::create_block_before))
            .capture_action(cx.listener(Self::create_block_at_end))
            .capture_action(cx.listener(Self::create_block_at_start))
            .capture_action(cx.listener(Self::create_whiteboard_block))
            .capture_action(cx.listener(Self::split_block))
            .capture_action(cx.listener(Self::change_syntax))
            .capture_action(cx.listener(Self::create_document))
            .capture_action(cx.listener(Self::open_document_picker))
            .capture_action(cx.listener(Self::close_active_document))
            .capture_action(cx.listener(Self::rename_active_document))
            .capture_action(cx.listener(Self::delete_active_document))
            .capture_action(cx.listener(Self::move_to_block_start))
            .capture_action(cx.listener(Self::move_to_block_end))
            .capture_action(cx.listener(Self::move_up_over_whiteboard))
            .capture_action(cx.listener(Self::move_down_over_whiteboard))
            .capture_action(cx.listener(Self::select_block_or_all))
            .capture_action(cx.listener(Self::copy_text_selection))
            .capture_action(cx.listener(Self::open_selected_whiteboard))
            .capture_action(cx.listener(Self::run_whiteboard_action))
            .capture_action(cx.listener(Self::whiteboard_undo))
            .capture_action(cx.listener(Self::whiteboard_redo))
            .capture_action(cx.listener(Self::whiteboard_cut))
            .capture_action(cx.listener(Self::whiteboard_copy))
            .capture_action(cx.listener(Self::whiteboard_paste))
            .child(
                TitleBar::new().h(SCRATCHPAD_TITLE_BAR_HEIGHT).child(
                    div()
                        .group(SCRATCHPAD_TITLE_BAR_HOVER_GROUP)
                        .flex()
                        .size_full()
                        .child(document_tabs),
                ),
            )
            .children(self.render_collaboration(cx))
            .child(editor_body)
            .children(dialog_layer)
    }
}
