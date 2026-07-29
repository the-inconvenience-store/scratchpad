use gpui::{
    App, Context, Entity, FocusHandle, Focusable, InteractiveElement as _, IntoElement,
    KeyDownEvent, ParentElement as _, Render, Styled as _, Window, div,
    prelude::FluentBuilder as _, px,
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
    editor_preferences::{EditorPreferenceId, EditorPreferences},
    keybinds::{
        self, BINDING_DEFINITIONS, BindingDefinition, BindingId, KeybindingConfig,
        definition_categories, display_binding,
    },
    store::Store,
};

#[derive(Clone, Copy)]
enum EditorControl {
    Toggle,
    Choice(&'static [usize]),
}

#[derive(Clone, Copy)]
struct EditorSettingDefinition {
    id: EditorPreferenceId,
    group: &'static str,
    title: &'static str,
    description: &'static str,
    control: EditorControl,
}

const TAB_WIDTHS: &[usize] = &[2, 4, 8];
const SCROLL_MARGINS: &[usize] = &[0, 2, 4, 8, 12];
const CURSOR_MARGINS: &[usize] = &[0, 1, 2, 4, 8];
const EDITOR_SETTINGS: &[EditorSettingDefinition] = &[
    EditorSettingDefinition {
        id: EditorPreferenceId::Replaceable,
        group: "Search",
        title: "Search and replace",
        description: "Show replacement controls in the Cmd/Ctrl+F search panel. Takes effect next launch.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::ShowWhitespaces,
        group: "Display",
        title: "Whitespace markers",
        description: "Show spaces and tabs as visible markers.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::SoftWrap,
        group: "Display",
        title: "Wrap long lines",
        description: "Visually wrap long lines without inserting newline characters.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::Folding,
        group: "Display",
        title: "Code folding",
        description: "Show fold controls for syntax-aware regions when the active syntax supports them.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::IndentGuides,
        group: "Display",
        title: "Indentation guides",
        description: "Draw vertical guides at indentation levels.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::TabWidth,
        group: "Indentation",
        title: "Tab width",
        description: "Number of columns represented by a tab. Takes effect next launch.",
        control: EditorControl::Choice(TAB_WIDTHS),
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::HardTabs,
        group: "Indentation",
        title: "Use hard tabs",
        description: "Insert tab characters instead of spaces. Takes effect next launch.",
        control: EditorControl::Toggle,
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::ScrollBeyondLastLine,
        group: "Scrolling",
        title: "Scroll beyond last line",
        description: "Number of empty rows available below the final line.",
        control: EditorControl::Choice(SCROLL_MARGINS),
    },
    EditorSettingDefinition {
        id: EditorPreferenceId::CursorSurroundingLines,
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
    editor: Entity<InputState>,
    recording: Option<BindingId>,
    error: Option<(BindingId, String)>,
    editor_error: Option<(EditorPreferenceId, String)>,
    focus_handle: FocusHandle,
}

impl SettingsView {
    pub fn new(
        store: Store,
        config: KeybindingConfig,
        editor_preferences: EditorPreferences,
        editor: Entity<InputState>,
        cx: &mut Context<Self>,
    ) -> Self {
        Self {
            store,
            config,
            editor_preferences,
            editor,
            recording: None,
            error: None,
            editor_error: None,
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
        if is_modifier_key(&event.keystroke.key) {
            return;
        }

        let binding = event.keystroke.unparse();
        match keybinds::replace(&self.store, &mut self.config, id, &binding, cx) {
            Ok(()) => {
                self.recording = None;
                self.error = None;
            }
            Err(error) => self.error = Some((id, error.to_string())),
        }
        cx.notify();
    }

    fn reset_binding(&mut self, id: BindingId, cx: &mut Context<Self>) {
        match keybinds::reset(&self.store, &mut self.config, id, cx) {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some((id, error.to_string())),
        }
        cx.notify();
    }

    fn setting_pages(&self, cx: &mut Context<Self>) -> Vec<SettingPage> {
        let view = cx.entity();
        let editor_groups = ["Search", "Display", "Indentation", "Scrolling"]
            .into_iter()
            .map(|group| {
                SettingGroup::new().title(group).items(
                    EDITOR_SETTINGS
                        .iter()
                        .filter(|definition| definition.group == group)
                        .map(|definition| editor_setting_item(*definition, &view)),
                )
            })
            .collect::<Vec<_>>();
        let keybinding_groups = definition_categories()
            .map(|category| {
                SettingGroup::new().title(category).items(
                    BINDING_DEFINITIONS
                        .iter()
                        .filter(|definition| definition.category == category)
                        .map(|definition| keybinding_item(*definition, &view)),
                )
            })
            .collect::<Vec<_>>();

        vec![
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
                    "Click a shortcut, then press the replacement. Press Escape to cancel.",
                )
                .default_open(false)
                .resettable(false)
                .groups(keybinding_groups),
        ]
    }

    fn set_editor_bool(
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
        match next.persist(&self.store, id) {
            Ok(()) => {
                self.editor_preferences = next;
                self.editor_error = None;
                let preferences = self.editor_preferences.clone();
                self.editor.update(cx, |state, cx| {
                    preferences.apply_live(state, window, cx);
                });
            }
            Err(error) => {
                self.editor_error = Some((id, format!("Could not save this setting: {error}")));
            }
        }
        cx.notify();
    }

    fn render_editor_row(
        &self,
        definition: EditorSettingDefinition,
        options: &RenderOptions,
        view: &Entity<Self>,
        cx: &App,
    ) -> gpui::AnyElement {
        let id = definition.id;
        let is_default = self.editor_preferences.is_default(id);
        let error = self
            .editor_error
            .as_ref()
            .filter(|(error_id, _)| *error_id == id)
            .map(|(_, message)| message.clone());
        let control = match definition.control {
            EditorControl::Toggle => {
                let checked = self.editor_preferences.bool_value(id).unwrap_or(false);
                Switch::new(format!("editor-{}", id.storage_key()))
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
                    .into_any_element()
            }
            EditorControl::Choice(values) => {
                let selected = self.editor_preferences.usize_value(id).unwrap_or_default();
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
                            .gap_1()
                            .child(div().text_sm().child(definition.title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(definition.description),
                            ),
                    )
                    .child(h_flex().gap_2().child(control).when(!is_default, |row| {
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
                    })),
            )
            .when_some(error, |row, error| {
                row.child(div().text_xs().text_color(cx.theme().danger).child(error))
            })
            .into_any_element()
    }

    fn render_binding_row(
        &self,
        definition: BindingDefinition,
        options: &RenderOptions,
        view: &Entity<Self>,
        cx: &App,
    ) -> gpui::AnyElement {
        let id = definition.id;
        let is_recording = self.recording == Some(id);
        let is_default = self.config.is_default(id);
        let label = if is_recording {
            "Press shortcut…".to_owned()
        } else {
            display_binding(self.config.binding(id))
        };
        let error = self
            .error
            .as_ref()
            .filter(|(error_id, _)| *error_id == id)
            .map(|(_, message)| message.clone());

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
                            .gap_1()
                            .child(div().text_sm().child(definition.title))
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(definition.description),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                Button::new(format!("record-{}", id.storage_key()))
                                    .outline()
                                    .with_size(options.size)
                                    .min_w(px(132.0))
                                    .label(label)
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
                            .when(!is_default, |row| {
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
            .when_some(error, |row, error| {
                row.child(div().text_xs().text_color(cx.theme().danger).child(error))
            })
            .into_any_element()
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
            .title("Settings")
            .child(settings.clone())
    });
}

fn keybinding_item(definition: BindingDefinition, view: &Entity<SettingsView>) -> SettingItem {
    let render_view = view.clone();
    SettingItem::render(move |options, _, cx| {
        render_view
            .read(cx)
            .render_binding_row(definition, options, &render_view, cx)
    })
    .keywords([
        definition.title,
        definition.description,
        definition.category,
    ])
}

fn editor_setting_item(
    definition: EditorSettingDefinition,
    view: &Entity<SettingsView>,
) -> SettingItem {
    let render_view = view.clone();
    SettingItem::render(move |options, _, cx| {
        render_view
            .read(cx)
            .render_editor_row(definition, options, &render_view, cx)
    })
    .keywords([definition.title, definition.description, definition.group])
}

fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "shift" | "control" | "ctrl" | "alt" | "cmd" | "super" | "win" | "fn"
    )
}
