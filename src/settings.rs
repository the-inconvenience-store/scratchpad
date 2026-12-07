use std::{cell::Cell, rc::Rc};

use gpui::{
    App, Context, Entity, EntityId, EventEmitter, FocusHandle, Focusable, Global,
    InteractiveElement as _, IntoElement, KeyDownEvent, ModifiersChangedEvent, ParentElement as _,
    Render, Styled as _, Window, div, prelude::FluentBuilder as _, px,
};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::InputState,
    menu::{DropdownMenu as _, PopupMenuItem},
    setting::{RenderOptions, SettingGroup, SettingItem, SettingPage, Settings},
    switch::Switch,
    v_flex,
};

use crate::{
    calculation::set_calculations_enabled,
    cli,
    editor_preferences::{EditorPreferenceId, EditorPreferences},
    global_capture::{GlobalCaptureService, capture_binding_for_key},
    keybind_cli::KeybindingRequest,
    keybinds::{
        self, BINDING_DEFINITIONS, BindingDefinition, BindingId, KeybindingConfig, KeybindingError,
        OpenSettings, definition_categories, display_binding,
    },
    preferences_cli::PreferenceRequest,
    spellcheck::set_spellcheck_enabled,
    store::{Store, StoreError},
    theme_preferences::{DEFAULT_THEME_NAME, ThemePreference, available_theme_names},
    workspace::DocumentResponse,
};

#[derive(Clone, Copy)]
pub(crate) enum EditorControl {
    Toggle,
    Choice(&'static [usize]),
}

#[derive(Clone, Copy)]
pub(crate) struct EditorSettingDefinition {
    pub(crate) id: EditorPreferenceId,
    pub(crate) cli_name: &'static str,
    pub(crate) restart_required: bool,
    group: &'static str,
    title: &'static str,
    pub(crate) description: &'static str,
    pub(crate) control: EditorControl,
}

#[derive(Clone)]
struct EditorRowSnapshot {
    definition: EditorSettingDefinition,
    is_default: bool,
    error: Option<String>,
    value: EditorRowValue,
}

#[derive(Clone)]
enum EditorRowValue {
    Toggle(bool),
    Choice {
        selected: usize,
        values: &'static [usize],
    },
}

#[derive(Clone)]
struct KeybindingRowSnapshot {
    definition: BindingDefinition,
    is_default: bool,
    label: String,
    error: Option<String>,
}

#[derive(Clone)]
struct ThemeRowSnapshot {
    selected: String,
    themes: Vec<String>,
    is_default: bool,
    error: Option<String>,
}

const TAB_WIDTHS: &[usize] = &[2, 4, 8];
const SCROLL_MARGINS: &[usize] = &[0, 2, 4, 8, 12];
const CURSOR_MARGINS: &[usize] = &[0, 1, 2, 4, 8];
pub(crate) const EDITOR_SETTINGS: &[EditorSettingDefinition] = &[
    EditorSettingDefinition {
        id: EditorPreferenceId::CaptureSelectedText,
        cli_name: "capture-selected-text",
        restart_required: false,
        group: "Writing",
        title: "Capture selected text globally",
        description: "When Scratchpad is open, use the global capture shortcut in any app to append its selected text as a new Block. macOS requires Input Monitoring and Accessibility permission.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::Calculations,
        cli_name: "calculations",
        restart_required: false,
        group: "Writing",
        title: "Inline calculations",
        description: "Calculate formulas, variables, units, temperatures, and currencies in Plain Text and Markdown blocks.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::Spellcheck,
        cli_name: "spellcheck",
        restart_required: false,
        group: "Writing",
        title: "Spellcheck",
        description: "Underline possible misspellings in Plain Text and Markdown blocks.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::Replaceable,
        cli_name: "replaceable",
        restart_required: true,
        group: "Search",
        title: "Search and replace",
        description: "Show replacement controls in the Cmd/Ctrl+F search panel. Takes effect next launch.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::ShowWhitespaces,
        cli_name: "show-whitespaces",
        restart_required: false,
        group: "Display",
        title: "Whitespace markers",
        description: "Show spaces and tabs as visible markers.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::SoftWrap,
        cli_name: "soft-wrap",
        restart_required: false,
        group: "Display",
        title: "Wrap long lines",
        description: "Visually wrap long lines without inserting newline characters.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::Folding,
        cli_name: "folding",
        restart_required: false,
        group: "Display",
        title: "Code folding",
        description: "Show fold controls for syntax-aware regions when the active syntax supports them.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::IndentGuides,
        cli_name: "indent-guides",
        restart_required: false,
        group: "Display",
        title: "Indentation guides",
        description: "Draw vertical guides at indentation levels.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::TabWidth,
        cli_name: "tab-width",
        restart_required: true,
        group: "Indentation",
        title: "Tab width",
        description: "Number of columns represented by a tab. Takes effect next launch.",
        control: EditorControl::Choice(TAB_WIDTHS),
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::HardTabs,
        cli_name: "hard-tabs",
        restart_required: true,
        group: "Indentation",
        title: "Use hard tabs",
        description: "Insert tab characters instead of spaces. Takes effect next launch.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::ScrollBeyondLastLine,
        cli_name: "scroll-beyond-last-line",
        restart_required: false,
        group: "Scrolling",
        title: "Scroll beyond last line",
        description: "Number of empty rows available below the final line.",
        control: EditorControl::Choice(SCROLL_MARGINS),
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::CursorSurroundingLines,
        cli_name: "cursor-surrounding-lines",
        restart_required: false,
        group: "Scrolling",
        title: "Cursor scroll margin",
        description: "Minimum visible rows kept above and below the cursor.",
        control: EditorControl::Choice(CURSOR_MARGINS),
    },
];

pub struct SettingsView {
    store: Store,
    config: KeybindingConfig,
    editor_preferences: EditorPreferences,
    theme_preference: ThemePreference,
    editor: Entity<InputState>,
    folding_enabled: Rc<Cell<bool>>,
    global_capture: GlobalCaptureService,
    recording: Option<BindingId>,
    error: Option<(BindingId, String)>,
    editor_error: Option<(EditorPreferenceId, String)>,
    theme_error: Option<String>,
    cli_error: Option<String>,
    focus_handle: FocusHandle,
}

pub(crate) struct SettingsLiveState {
    pub(crate) folding_enabled: Rc<Cell<bool>>,
    pub(crate) global_capture: GlobalCaptureService,
}

#[derive(Clone)]
pub(crate) struct KeybindingChanged {
    pub(crate) id: BindingId,
    pub(crate) binding: String,
}

impl EventEmitter<KeybindingChanged> for SettingsView {}

#[derive(Clone)]
struct SettingsLauncher {
    owner: EntityId,
    settings: Entity<SettingsView>,
}

impl Global for SettingsLauncher {}

impl SettingsView {
    pub fn new(
        store: Store,
        config: KeybindingConfig,
        editor_preferences: EditorPreferences,
        theme_preference: ThemePreference,
        editor: Entity<InputState>,
        live_state: SettingsLiveState,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            store,
            config,
            editor_preferences,
            theme_preference,
            editor,
            folding_enabled: live_state.folding_enabled,
            global_capture: live_state.global_capture,
            recording: None,
            error: None,
            editor_error: None,
            theme_error: None,
            cli_error: None,
            focus_handle: cx.focus_handle(),
        }
    }

    fn begin_recording(&mut self, id: BindingId, window: &mut Window, cx: &mut Context<Self>) {
        self.recording = Some(id);
        self.error = None;
        self.focus_handle.focus(window, cx);
        cx.notify();
    }

    fn capture_shortcut(&mut self, event: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let Some(id) = self.recording else {
            return;
        };
        cx.stop_propagation();

        if event.keystroke.key == "escape" && !event.keystroke.modifiers.modified() {
            self.recording = None;
            self.error = None;
            cx.notify();
            return;
        }
        let binding = if id == BindingId::CaptureSelectedText {
            let Some(binding) = capture_binding_for_key(&event.keystroke.key) else {
                self.error = Some((
                    id,
                    "Double-tap Shift, Control, Option, or Command to choose it.".to_owned(),
                ));
                cx.notify();
                return;
            };
            binding.to_owned()
        } else if is_modifier_key(&event.keystroke.key) {
            return;
        } else {
            event.keystroke.unparse()
        };
        self.save_recorded_binding(id, binding, cx);
    }

    fn capture_modifier_shortcut(
        &mut self,
        event: &ModifiersChangedEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.recording != Some(BindingId::CaptureSelectedText) {
            return;
        }
        let modifier_count = [
            event.modifiers.shift,
            event.modifiers.control,
            event.modifiers.alt,
            event.modifiers.platform,
        ]
        .into_iter()
        .filter(|pressed| *pressed)
        .count();
        if modifier_count != 1 {
            return;
        }
        let binding = if event.modifiers.shift {
            "double-shift"
        } else if event.modifiers.control {
            "double-control"
        } else if event.modifiers.alt {
            "double-option"
        } else {
            "double-command"
        };
        cx.stop_propagation();
        self.save_recorded_binding(BindingId::CaptureSelectedText, binding.to_owned(), cx);
    }

    fn save_recorded_binding(&mut self, id: BindingId, binding: String, cx: &mut Context<Self>) {
        match Self::persist_keybinding(
            &self.store,
            &mut self.config,
            &self.global_capture,
            id,
            &binding,
            cx,
        ) {
            Ok(()) => {
                self.recording = None;
                self.error = None;
            }
            Err(error) => self.error = Some((id, error.to_string())),
        }
        cx.notify();
    }

    fn reset_binding(&mut self, id: BindingId, cx: &mut Context<Self>) {
        match Self::persist_keybinding(
            &self.store,
            &mut self.config,
            &self.global_capture,
            id,
            keybinds::default_binding(id),
            cx,
        ) {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some((id, error.to_string())),
        }
        cx.notify();
    }

    pub(crate) fn execute_keybinding(
        &mut self,
        command: KeybindingRequest,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        command.execute(&mut self.config, |config, id, binding| {
            Self::persist_keybinding(&self.store, config, &self.global_capture, id, binding, cx)?;
            self.error = None;
            cx.notify();
            Ok(())
        })
    }

    fn persist_keybinding(
        store: &Store,
        config: &mut KeybindingConfig,
        capture: &GlobalCaptureService,
        id: BindingId,
        binding: &str,
        cx: &mut Context<Self>,
    ) -> Result<(), KeybindingError> {
        keybinds::replace(store, config, id, binding, cx)?;
        if id == BindingId::CaptureSelectedText {
            capture.set_binding(binding);
        }
        cx.emit(KeybindingChanged {
            id,
            binding: binding.to_owned(),
        });
        Ok(())
    }

    pub(crate) fn keybinding(&self, id: BindingId) -> &str {
        self.config.binding(id)
    }

    fn setting_pages(&self, cx: &mut Context<Self>) -> Vec<SettingPage> {
        let view = cx.entity();
        let appearance_groups = vec![
            SettingGroup::new()
                .title("Color theme")
                .items([theme_setting_item(self.theme_row_snapshot(cx), &view)]),
        ];
        let editor_groups = ["Writing", "Search", "Display", "Indentation", "Scrolling"]
            .into_iter()
            .map(|group| {
                SettingGroup::new().title(group).items(
                    EDITOR_SETTINGS
                        .iter()
                        .filter(|definition| definition.group == group)
                        .map(|definition| {
                            editor_setting_item(self.editor_row_snapshot(*definition), &view)
                        }),
                )
            })
            .collect::<Vec<_>>();
        let keybinding_groups = definition_categories()
            .map(|category| {
                SettingGroup::new().title(category).items(
                    BINDING_DEFINITIONS
                        .iter()
                        .filter(|definition| definition.category == category)
                        .map(|definition| {
                            keybinding_item(self.keybinding_row_snapshot(*definition), &view)
                        }),
                )
            })
            .collect::<Vec<_>>();
        let cli_path = cli::installed_path();
        let integration_groups = vec![SettingGroup::new().title("Command line").items([
            cli_setting_item(cli_path.is_some(), cli_path, self.cli_error.clone(), &view),
        ])];

        vec![
            SettingPage::new("Appearance")
                .icon(Icon::new(IconName::Settings2))
                .description("Choose a bundled color and syntax theme.")
                .default_open(false)
                .resettable(false)
                .groups(appearance_groups),
            SettingPage::new("Editor")
                .icon(Icon::new(IconName::Settings2))
                .description(
                    "Search is always available with Cmd/Ctrl+F. Diagnostics are displayed when a diagnostic provider supplies them.",
                )
                .default_open(true)
                .resettable(false)
                .groups(editor_groups),
            SettingPage::new("Keybinds")
                .icon(Icon::new(IconName::Settings2))
                .description(
                    "Click a shortcut, then press the replacement. Global Capture records a double-tapped modifier. Press Escape to cancel.",
                )
                .default_open(false)
                .resettable(false)
                .groups(keybinding_groups),
            SettingPage::new("Integrations")
                .icon(Icon::new(IconName::Settings2))
                .description("Optional ways to send content into Scratchpad.")
                .default_open(false)
                .resettable(false)
                .groups(integration_groups),
        ]
    }

    fn theme_row_snapshot(&self, cx: &App) -> ThemeRowSnapshot {
        ThemeRowSnapshot {
            selected: self.theme_preference.theme_name().to_owned(),
            themes: available_theme_names(cx),
            is_default: self.theme_preference.is_default(),
            error: self.theme_error.clone(),
        }
    }

    fn editor_row_snapshot(&self, definition: EditorSettingDefinition) -> EditorRowSnapshot {
        let id = definition.id;
        let value = match definition.control {
            EditorControl::Toggle => {
                EditorRowValue::Toggle(self.editor_preferences.bool_value(id).unwrap_or(false))
            }
            EditorControl::Choice(values) => EditorRowValue::Choice {
                selected: self.editor_preferences.usize_value(id).unwrap_or_default(),
                values,
            },
        };

        EditorRowSnapshot {
            definition,
            is_default: self.editor_preferences.is_default(id),
            error: self
                .editor_error
                .as_ref()
                .filter(|(error_id, _)| *error_id == id)
                .map(|(_, message)| message.clone()),
            value,
        }
    }

    fn keybinding_row_snapshot(&self, definition: BindingDefinition) -> KeybindingRowSnapshot {
        let id = definition.id;
        KeybindingRowSnapshot {
            definition,
            is_default: self.config.is_default(id),
            label: if self.recording == Some(id) {
                "Press shortcut…".to_owned()
            } else {
                display_binding(self.config.binding(id))
            },
            error: self
                .error
                .as_ref()
                .filter(|(error_id, _)| *error_id == id)
                .map(|(_, message)| message.clone()),
        }
    }

    pub(crate) fn set_editor_bool(
        &mut self,
        id: EditorPreferenceId,
        value: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.editor_preferences.clone();
        next.set_bool(id, value);
        self.save_editor_preferences(id, next, window, cx);
    }

    fn set_editor_usize(
        &mut self,
        id: EditorPreferenceId,
        value: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.editor_preferences.clone();
        next.set_usize(id, value);
        self.save_editor_preferences(id, next, window, cx);
    }

    fn reset_editor_preference(
        &mut self,
        id: EditorPreferenceId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mut next = self.editor_preferences.clone();
        next.reset(id);
        self.save_editor_preferences(id, next, window, cx);
    }

    fn save_editor_preferences(
        &mut self,
        id: EditorPreferenceId,
        next: EditorPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self.persist_editor_preferences(id, next, window, cx) {
            self.editor_error = Some((id, format!("Could not save this setting: {error}")));
            cx.notify();
        }
    }

    pub(crate) fn execute_preference(
        &mut self,
        command: PreferenceRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<DocumentResponse, StoreError> {
        let current = self.editor_preferences.clone();
        command.execute(&current, |id, next| {
            self.persist_editor_preferences(id, next, window, cx)
        })
    }

    fn persist_editor_preferences(
        &mut self,
        id: EditorPreferenceId,
        next: EditorPreferences,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<(), StoreError> {
        next.persist(&self.store, id)?;
        self.editor_preferences = next;
        self.editor_error = None;
        if id == EditorPreferenceId::Spellcheck {
            set_spellcheck_enabled(self.editor_preferences.spellcheck, cx);
        }
        if id == EditorPreferenceId::Calculations {
            set_calculations_enabled(self.editor_preferences.calculations, cx);
        }
        if id == EditorPreferenceId::CaptureSelectedText {
            self.global_capture
                .set_enabled(self.editor_preferences.capture_selected_text);
        }
        self.folding_enabled.set(self.editor_preferences.folding);
        let preferences = &self.editor_preferences;
        self.editor
            .update(cx, |state, cx| preferences.apply_live(state, window, cx));
        cx.notify();
        Ok(())
    }

    fn select_theme(&mut self, theme_name: &str, cx: &mut Context<Self>) {
        match self.theme_preference.select(theme_name, &self.store, cx) {
            Ok(()) => self.theme_error = None,
            Err(error) => {
                self.theme_error = Some(format!("Could not save this setting: {error}"));
            }
        }
        cx.notify();
    }

    fn reset_theme(&mut self, cx: &mut Context<Self>) {
        self.select_theme(DEFAULT_THEME_NAME, cx);
    }

    fn set_cli_enabled(&mut self, enabled: bool, cx: &mut Context<Self>) {
        let result = if enabled {
            cli::install().map(|_| ())
        } else {
            cli::uninstall()
        };
        self.cli_error = result
            .err()
            .map(|error| format!("Could not update the command: {error:#}"));
        cx.notify();
    }
}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("scratchpad-settings")
            .track_focus(&self.focus_handle)
            .capture_key_down(cx.listener(Self::capture_shortcut))
            .on_modifiers_changed(cx.listener(Self::capture_modifier_shortcut))
            .size_full()
            .child(
                Settings::new("scratchpad-settings-pages")
                    .sidebar_width(px(190.0))
                    .pages(self.setting_pages(cx)),
            )
    }
}

pub fn open_settings_dialog(settings: Entity<SettingsView>, window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .w(px(820.0))
            .h(px(600.0))
            .p_0()
            .overflow_hidden()
            .child(settings.clone())
    });
}

pub fn install_settings_action(cx: &mut App) {
    cx.on_action(|_: &OpenSettings, cx| {
        let Some(launcher) = cx.try_global::<SettingsLauncher>().cloned() else {
            return;
        };
        cx.defer(move |cx| {
            let _ = cx.with_window(launcher.owner, |window, cx| {
                if !window.has_active_dialog(cx) {
                    open_settings_dialog(launcher.settings, window, cx);
                }
            });
        });
    });
}

pub fn register_settings_launcher(owner: EntityId, settings: Entity<SettingsView>, cx: &mut App) {
    cx.set_global(SettingsLauncher { owner, settings });
}

fn keybinding_item(snapshot: KeybindingRowSnapshot, view: &Entity<SettingsView>) -> SettingItem {
    let definition = snapshot.definition;
    let item_view = view.clone();
    SettingItem::render(move |options, _, cx| {
        render_binding_row(&snapshot, options, &item_view, cx)
    })
    .keywords([
        definition.title,
        definition.description,
        definition.category,
    ])
}

fn editor_setting_item(snapshot: EditorRowSnapshot, view: &Entity<SettingsView>) -> SettingItem {
    let definition = snapshot.definition;
    let item_view = view.clone();
    SettingItem::render(move |options, _, cx| render_editor_row(&snapshot, options, &item_view, cx))
        .keywords([definition.title, definition.description, definition.group])
}

fn theme_setting_item(snapshot: ThemeRowSnapshot, view: &Entity<SettingsView>) -> SettingItem {
    let item_view = view.clone();
    SettingItem::render(move |options, _, cx| render_theme_row(&snapshot, options, &item_view, cx))
        .keywords(["theme", "appearance", "color", "syntax"])
}

fn cli_setting_item(
    enabled: bool,
    path: Option<std::path::PathBuf>,
    error: Option<String>,
    view: &Entity<SettingsView>,
) -> SettingItem {
    let item_view = view.clone();
    SettingItem::render(move |options, _, cx| {
        let description = path.as_ref().map_or_else(
            || "Install sp in a standard command directory. Run sp to open Scratchpad or sp <file> to copy a file into a new Block.".to_owned(),
            |path| format!("Installed at {}. Run sp to open Scratchpad or sp <file> to copy a file into a new Block.", path.display()),
        );
        v_flex()
            .w_full()
            .gap_2()
            .child(
                h_flex()
                    .w_full()
                    .items_center()
                    .justify_between()
                    .gap_4()
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(div().text_sm().child("sp command"))
                            .child(
                                div()
                                    .text_xs()
                                    .whitespace_normal()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(description),
                            ),
                    )
                    .child(
                        Switch::new("cli-sp")
                            .checked(enabled)
                            .with_size(options.size)
                            .disabled(options.disabled)
                            .on_click({
                                let view = item_view.clone();
                                move |enabled, _, cx| {
                                    view.update(cx, |this, cx| {
                                        this.set_cli_enabled(*enabled, cx);
                                    });
                                }
                            }),
                    ),
            )
            .when_some(error.clone(), |row, error| {
                row.child(div().text_xs().text_color(cx.theme().danger).child(error))
            })
            .into_any_element()
    })
    .keywords(["sp", "command", "CLI", "terminal", "import"])
}

fn render_theme_row(
    snapshot: &ThemeRowSnapshot,
    options: &RenderOptions,
    view: &Entity<SettingsView>,
    cx: &App,
) -> gpui::AnyElement {
    let selected = snapshot.selected.clone();
    let themes = snapshot.themes.clone();
    let selector = Button::new("appearance-theme")
        .outline()
        .with_size(options.size)
        .min_w(px(190.0))
        .label(selected.clone())
        .disabled(options.disabled)
        .dropdown_menu({
            let view = view.clone();
            move |menu, window, _| {
                themes.iter().fold(
                    menu.min_w(px(210.0)).max_h(px(360.0)).scrollable(true),
                    |menu, theme_name| {
                        let item_view = view.clone();
                        let theme_name = theme_name.clone();
                        menu.item(
                            PopupMenuItem::new(theme_name.clone())
                                .checked(theme_name == selected)
                                .on_click(window.listener_for(
                                    &item_view,
                                    move |this, _, _, cx| {
                                        this.select_theme(&theme_name, cx);
                                    },
                                )),
                        )
                    },
                )
            }
        });

    v_flex()
        .w_full()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().text_sm().child("Theme"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .child("Applied immediately and restored on the next launch."),
                        ),
                )
                .child(
                    h_flex()
                        .gap_2()
                        .child(selector)
                        .when(!snapshot.is_default, |row| {
                            row.child(
                                Button::new("reset-appearance-theme")
                                    .ghost()
                                    .with_size(options.size)
                                    .label("Reset")
                                    .disabled(options.disabled)
                                    .on_click({
                                        let view = view.clone();
                                        move |_, _, cx| {
                                            view.update(cx, |this, cx| this.reset_theme(cx));
                                        }
                                    }),
                            )
                        }),
                ),
        )
        .when_some(snapshot.error.clone(), |row, error| {
            row.child(div().text_xs().text_color(cx.theme().danger).child(error))
        })
        .into_any_element()
}

fn render_editor_row(
    snapshot: &EditorRowSnapshot,
    options: &RenderOptions,
    view: &Entity<SettingsView>,
    cx: &App,
) -> gpui::AnyElement {
    let definition = snapshot.definition;
    let id = definition.id;
    let control = match snapshot.value {
        EditorRowValue::Toggle(checked) => Switch::new(format!("editor-{}", id.storage_key()))
            .checked(checked)
            .with_size(options.size)
            .disabled(options.disabled)
            .on_click({
                let view = view.clone();
                move |checked, window, cx| {
                    view.update(cx, |this, cx| {
                        this.set_editor_bool(id, *checked, window, cx);
                    });
                }
            })
            .into_any_element(),
        EditorRowValue::Choice { selected, values } => {
            Button::new(format!("editor-{}", id.storage_key()))
                .outline()
                .with_size(options.size)
                .min_w(px(88.0))
                .label(selected.to_string())
                .disabled(options.disabled)
                .dropdown_menu({
                    let view = view.clone();
                    move |menu, window, _| {
                        values.iter().fold(menu, |menu, value| {
                            let item_view = view.clone();
                            let value = *value;
                            menu.item(
                                PopupMenuItem::new(value.to_string())
                                    .checked(value == selected)
                                    .on_click(window.listener_for(
                                        &item_view,
                                        move |this, _, window, cx| {
                                            this.set_editor_usize(id, value, window, cx);
                                        },
                                    )),
                            )
                        })
                    }
                })
                .into_any_element()
        }
    };

    v_flex()
        .w_full()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().text_sm().child(definition.title))
                        .child(
                            div()
                                .min_w_0()
                                .text_xs()
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(definition.description),
                        ),
                )
                .child(h_flex().flex_shrink_0().gap_2().child(control).when(
                    !snapshot.is_default,
                    |row| {
                        row.child(
                            Button::new(format!("reset-{}", id.storage_key()))
                                .ghost()
                                .with_size(options.size)
                                .label("Reset")
                                .disabled(options.disabled)
                                .on_click({
                                    let view = view.clone();
                                    move |_, window, cx| {
                                        view.update(cx, |this, cx| {
                                            this.reset_editor_preference(id, window, cx);
                                        });
                                    }
                                }),
                        )
                    },
                )),
        )
        .when_some(snapshot.error.clone(), |row, error| {
            row.child(div().text_xs().text_color(cx.theme().danger).child(error))
        })
        .into_any_element()
}

fn render_binding_row(
    snapshot: &KeybindingRowSnapshot,
    options: &RenderOptions,
    view: &Entity<SettingsView>,
    cx: &App,
) -> gpui::AnyElement {
    let definition = snapshot.definition;
    let id = definition.id;

    v_flex()
        .w_full()
        .gap_2()
        .child(
            h_flex()
                .w_full()
                .items_center()
                .justify_between()
                .gap_4()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_1()
                        .child(div().text_sm().child(definition.title))
                        .child(
                            div()
                                .min_w_0()
                                .text_xs()
                                .whitespace_normal()
                                .text_color(cx.theme().muted_foreground)
                                .child(definition.description),
                        ),
                )
                .child(
                    h_flex()
                        .flex_shrink_0()
                        .gap_2()
                        .child(
                            Button::new(format!("record-{}", id.storage_key()))
                                .outline()
                                .with_size(options.size)
                                .min_w(px(132.0))
                                .label(snapshot.label.clone())
                                .disabled(options.disabled)
                                .on_click({
                                    let view = view.clone();
                                    move |_, window, cx| {
                                        view.update(cx, |this, cx| {
                                            this.begin_recording(id, window, cx);
                                        });
                                    }
                                }),
                        )
                        .when(!snapshot.is_default, |row| {
                            row.child(
                                Button::new(format!("reset-{}", id.storage_key()))
                                    .ghost()
                                    .with_size(options.size)
                                    .label("Reset")
                                    .disabled(options.disabled)
                                    .on_click({
                                        let view = view.clone();
                                        move |_, _, cx| {
                                            view.update(cx, |this, cx| {
                                                this.reset_binding(id, cx);
                                            });
                                        }
                                    }),
                            )
                        }),
                ),
        )
        .when_some(snapshot.error.clone(), |row, error| {
            row.child(div().text_xs().text_color(cx.theme().danger).child(error))
        })
        .into_any_element()
}

fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "shift" | "control" | "ctrl" | "alt" | "cmd" | "super" | "win" | "fn"
    )
}
