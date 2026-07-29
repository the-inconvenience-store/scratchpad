use std::collections::{BTreeMap, HashSet};

use gpui::{
    Action, App, KeyBinding, Keystroke, Menu, MenuItem, OsAction, SystemMenuType, Unbind, actions,
};
use gpui_component::input::{
    Copy, Cut, MoveToEnd, MoveToStart, Paste, Redo, Search, SelectAll, Undo,
};
use thiserror::Error;

use crate::store::{Store, StoreError};

pub const SCRATCHPAD_CONTEXT: &str = "Scratchpad";
const INPUT_CONTEXT: &str = "Input";

actions!(
    scratchpad,
    [
        CreateBlockAfter,
        CreateBlockBefore,
        CreateBlockAtEnd,
        CreateBlockAtStart,
        SplitBlock,
        ChangeSyntax,
        MoveToBlockStart,
        MoveToBlockEnd,
        OpenSettings,
        QuitScratchpad
    ]
);

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BindingId {
    CreateBlockAfter,
    CreateBlockBefore,
    CreateBlockAtEnd,
    CreateBlockAtStart,
    SplitBlock,
    ChangeSyntax,
    OpenSettings,
    QuitScratchpad,
    MoveToBlockStart,
    MoveToBlockEnd,
    SelectAll,
    Search,
    Undo,
    Redo,
    Cut,
    Copy,
    Paste,
}

#[derive(Clone, Copy)]
pub struct BindingDefinition {
    pub id: BindingId,
    pub category: &'static str,
    pub title: &'static str,
    pub description: &'static str,
    native_menu_section: NativeMenuSection,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum NativeMenuSection {
    Application,
    File,
    EditHistory,
    EditClipboard,
    EditSelection,
    EditNavigation,
    EditSearch,
}

pub const BINDING_DEFINITIONS: &[BindingDefinition] = &[
    BindingDefinition {
        id: BindingId::CreateBlockAfter,
        category: "Document",
        title: "New block after current",
        description: "Create a block below the active block and move the cursor to it.",
        native_menu_section: NativeMenuSection::File,
    },
    BindingDefinition {
        id: BindingId::CreateBlockBefore,
        category: "Document",
        title: "New block before current",
        description: "Create a block above the active block and move the cursor to it.",
        native_menu_section: NativeMenuSection::File,
    },
    BindingDefinition {
        id: BindingId::CreateBlockAtEnd,
        category: "Document",
        title: "New block at end",
        description: "Append a block to the scratchpad and move the cursor to it.",
        native_menu_section: NativeMenuSection::File,
    },
    BindingDefinition {
        id: BindingId::CreateBlockAtStart,
        category: "Document",
        title: "New block at start",
        description: "Prepend a block to the scratchpad and move the cursor to it.",
        native_menu_section: NativeMenuSection::File,
    },
    BindingDefinition {
        id: BindingId::SplitBlock,
        category: "Document",
        title: "Split block at cursor",
        description: "Move the text after the cursor into a new block.",
        native_menu_section: NativeMenuSection::File,
    },
    BindingDefinition {
        id: BindingId::ChangeSyntax,
        category: "Editor",
        title: "Change language/syntax",
        description: "Open the language and syntax selector for the active block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::OpenSettings,
        category: "Application",
        title: "Open Settings",
        description: "Open Scratchpad settings.",
        native_menu_section: NativeMenuSection::Application,
    },
    BindingDefinition {
        id: BindingId::QuitScratchpad,
        category: "Application",
        title: "Quit Scratchpad",
        description: "Save pending changes and quit the application.",
        native_menu_section: NativeMenuSection::Application,
    },
    BindingDefinition {
        id: BindingId::MoveToBlockStart,
        category: "Editor",
        title: "Start of block / scratchpad",
        description: "Move to the start of the active block; press again to move to the first block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::MoveToBlockEnd,
        category: "Editor",
        title: "End of block / scratchpad",
        description: "Move to the end of the active block; press again to move to the final block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::SelectAll,
        category: "Editor",
        title: "Select block / select all",
        description: "Select the active block; press again to select every block.",
        native_menu_section: NativeMenuSection::EditSelection,
    },
    BindingDefinition {
        id: BindingId::Search,
        category: "Editor",
        title: "Find",
        description: "Search across the complete scratchpad.",
        native_menu_section: NativeMenuSection::EditSearch,
    },
    BindingDefinition {
        id: BindingId::Undo,
        category: "Editing",
        title: "Undo",
        description: "Undo the last edit.",
        native_menu_section: NativeMenuSection::EditHistory,
    },
    BindingDefinition {
        id: BindingId::Redo,
        category: "Editing",
        title: "Redo",
        description: "Redo the last undone edit.",
        native_menu_section: NativeMenuSection::EditHistory,
    },
    BindingDefinition {
        id: BindingId::Cut,
        category: "Editing",
        title: "Cut",
        description: "Cut the current selection.",
        native_menu_section: NativeMenuSection::EditClipboard,
    },
    BindingDefinition {
        id: BindingId::Copy,
        category: "Editing",
        title: "Copy",
        description: "Copy the current selection.",
        native_menu_section: NativeMenuSection::EditClipboard,
    },
    BindingDefinition {
        id: BindingId::Paste,
        category: "Editing",
        title: "Paste",
        description: "Paste clipboard contents.",
        native_menu_section: NativeMenuSection::EditClipboard,
    },
];

#[derive(Clone)]
pub struct KeybindingConfig {
    bindings: BTreeMap<BindingId, String>,
}

impl KeybindingConfig {
    pub fn load(store: &Store) -> Result<Self, StoreError> {
        Ok(Self::from_overrides(store.load_keybindings()?))
    }

    fn from_overrides(overrides: BTreeMap<String, String>) -> Self {
        let mut bindings = BTreeMap::new();

        for definition in BINDING_DEFINITIONS {
            let default = default_binding(definition.id);
            let binding = overrides
                .get(definition.id.storage_key())
                .filter(|binding| validate_binding(binding).is_ok())
                .cloned()
                .unwrap_or_else(|| default.to_owned());
            bindings.insert(definition.id, binding);
        }

        Self { bindings }
    }

    pub fn binding(&self, id: BindingId) -> &str {
        self.bindings
            .get(&id)
            .map_or_else(|| default_binding(id), String::as_str)
    }

    pub fn is_default(&self, id: BindingId) -> bool {
        self.binding(id) == default_binding(id)
    }

    pub fn conflict(&self, id: BindingId, binding: &str) -> Option<BindingId> {
        self.bindings.iter().find_map(|(other_id, other_binding)| {
            (*other_id != id && other_binding == binding).then_some(*other_id)
        })
    }

    pub fn set(&mut self, id: BindingId, binding: String) {
        self.bindings.insert(id, binding);
    }
}

#[derive(Debug, Error)]
pub enum KeybindingError {
    #[error("Invalid shortcut: {0}")]
    Invalid(String),
    #[error("That shortcut is already assigned to {0}.")]
    Conflict(&'static str),
    #[error("Could not save the shortcut")]
    Store(#[source] StoreError),
}

impl BindingId {
    pub fn storage_key(self) -> &'static str {
        match self {
            Self::CreateBlockAfter => "create_block_after",
            Self::CreateBlockBefore => "create_block_before",
            Self::CreateBlockAtEnd => "create_block_at_end",
            Self::CreateBlockAtStart => "create_block_at_start",
            Self::SplitBlock => "split_block",
            Self::ChangeSyntax => "change_syntax",
            Self::OpenSettings => "open_settings",
            Self::QuitScratchpad => "quit_scratchpad",
            Self::MoveToBlockStart => "move_to_block_start",
            Self::MoveToBlockEnd => "move_to_block_end",
            Self::SelectAll => "select_all",
            Self::Search => "search",
            Self::Undo => "undo",
            Self::Redo => "redo",
            Self::Cut => "cut",
            Self::Copy => "copy",
            Self::Paste => "paste",
        }
    }

    pub fn title(self) -> &'static str {
        definition(self).title
    }
}

pub fn install(config: &KeybindingConfig, cx: &mut App) {
    #[cfg(target_os = "macos")]
    cx.bind_keys([
        KeyBinding::new(
            "cmd-up",
            Unbind(MoveToStart.name().into()),
            Some(INPUT_CONTEXT),
        ),
        KeyBinding::new(
            "cmd-down",
            Unbind(MoveToEnd.name().into()),
            Some(INPUT_CONTEXT),
        ),
    ]);
    for definition in BINDING_DEFINITIONS {
        cx.bind_keys([key_binding(definition.id, config.binding(definition.id))]);
    }
    install_native_menus(cx);
}

pub fn replace(
    store: &Store,
    config: &mut KeybindingConfig,
    id: BindingId,
    binding: &str,
    cx: &mut App,
) -> Result<(), KeybindingError> {
    validate_binding(binding)?;
    if let Some(conflict) = config.conflict(id, binding) {
        return Err(KeybindingError::Conflict(conflict.title()));
    }

    let previous = config.binding(id).to_owned();
    let persisted = (binding != default_binding(id)).then_some(binding);
    store
        .set_keybinding(id.storage_key(), persisted)
        .map_err(KeybindingError::Store)?;
    bind_replacement(cx, id, &previous, binding);
    config.set(id, binding.to_owned());
    install_native_menus(cx);
    Ok(())
}

pub fn reset(
    store: &Store,
    config: &mut KeybindingConfig,
    id: BindingId,
    cx: &mut App,
) -> Result<(), KeybindingError> {
    let default = default_binding(id);
    replace(store, config, id, default, cx)
}

pub fn display_binding(binding: &str) -> String {
    binding
        .split_whitespace()
        .filter_map(|part| Keystroke::parse(part).ok())
        .map(|stroke| gpui_component::kbd::Kbd::format(&stroke))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn validate_binding(binding: &str) -> Result<(), KeybindingError> {
    if binding.trim().is_empty() {
        return Err(KeybindingError::Invalid(
            "a shortcut cannot be empty".to_owned(),
        ));
    }
    for part in binding.split_whitespace() {
        Keystroke::parse(part).map_err(|error| KeybindingError::Invalid(error.to_string()))?;
    }
    Ok(())
}

fn definition(id: BindingId) -> &'static BindingDefinition {
    BINDING_DEFINITIONS
        .iter()
        .find(|definition| definition.id == id)
        .unwrap_or(&BINDING_DEFINITIONS[0])
}

fn default_binding(id: BindingId) -> &'static str {
    match id {
        BindingId::CreateBlockAfter => "secondary-enter",
        BindingId::CreateBlockBefore => "alt-enter",
        BindingId::CreateBlockAtEnd => "secondary-shift-enter",
        BindingId::CreateBlockAtStart => "alt-shift-enter",
        BindingId::SplitBlock => "secondary-alt-enter",
        BindingId::ChangeSyntax => "secondary-l",
        BindingId::OpenSettings => "secondary-,",
        BindingId::QuitScratchpad => "secondary-q",
        BindingId::MoveToBlockStart => "secondary-up",
        BindingId::MoveToBlockEnd => "secondary-down",
        BindingId::SelectAll => "secondary-a",
        BindingId::Search => "secondary-f",
        BindingId::Undo => "secondary-z",
        #[cfg(target_os = "macos")]
        BindingId::Redo => "secondary-shift-z",
        #[cfg(not(target_os = "macos"))]
        BindingId::Redo => "ctrl-y",
        BindingId::Cut => "secondary-x",
        BindingId::Copy => "secondary-c",
        BindingId::Paste => "secondary-v",
    }
}

fn action_name(id: BindingId) -> &'static str {
    boxed_action(id).name()
}

fn boxed_action(id: BindingId) -> Box<dyn Action> {
    match id {
        BindingId::CreateBlockAfter => Box::new(CreateBlockAfter),
        BindingId::CreateBlockBefore => Box::new(CreateBlockBefore),
        BindingId::CreateBlockAtEnd => Box::new(CreateBlockAtEnd),
        BindingId::CreateBlockAtStart => Box::new(CreateBlockAtStart),
        BindingId::SplitBlock => Box::new(SplitBlock),
        BindingId::ChangeSyntax => Box::new(ChangeSyntax),
        BindingId::OpenSettings => Box::new(OpenSettings),
        BindingId::QuitScratchpad => Box::new(QuitScratchpad),
        BindingId::MoveToBlockStart => Box::new(MoveToBlockStart),
        BindingId::MoveToBlockEnd => Box::new(MoveToBlockEnd),
        BindingId::SelectAll => Box::new(SelectAll),
        BindingId::Search => Box::new(Search),
        BindingId::Undo => Box::new(Undo),
        BindingId::Redo => Box::new(Redo),
        BindingId::Cut => Box::new(Cut),
        BindingId::Copy => Box::new(Copy),
        BindingId::Paste => Box::new(Paste),
    }
}

fn context(id: BindingId) -> Option<&'static str> {
    match id {
        BindingId::CreateBlockAfter
        | BindingId::CreateBlockBefore
        | BindingId::CreateBlockAtEnd
        | BindingId::CreateBlockAtStart
        | BindingId::SplitBlock
        | BindingId::ChangeSyntax
        | BindingId::OpenSettings
        | BindingId::QuitScratchpad => None,
        BindingId::MoveToBlockStart
        | BindingId::MoveToBlockEnd
        | BindingId::SelectAll
        | BindingId::Search
        | BindingId::Undo
        | BindingId::Redo
        | BindingId::Cut
        | BindingId::Copy
        | BindingId::Paste => Some(INPUT_CONTEXT),
    }
}

fn bind_replacement(cx: &mut App, id: BindingId, previous: &str, replacement: &str) {
    if previous == replacement {
        return;
    }

    let unbind = KeyBinding::new(previous, Unbind(action_name(id).into()), context(id));
    cx.bind_keys([unbind, key_binding(id, replacement)]);
}

fn key_binding(id: BindingId, binding: &str) -> KeyBinding {
    match id {
        BindingId::CreateBlockAfter => KeyBinding::new(binding, CreateBlockAfter, context(id)),
        BindingId::CreateBlockBefore => KeyBinding::new(binding, CreateBlockBefore, context(id)),
        BindingId::CreateBlockAtEnd => KeyBinding::new(binding, CreateBlockAtEnd, context(id)),
        BindingId::CreateBlockAtStart => KeyBinding::new(binding, CreateBlockAtStart, context(id)),
        BindingId::SplitBlock => KeyBinding::new(binding, SplitBlock, context(id)),
        BindingId::ChangeSyntax => KeyBinding::new(binding, ChangeSyntax, context(id)),
        BindingId::OpenSettings => KeyBinding::new(binding, OpenSettings, context(id)),
        BindingId::QuitScratchpad => KeyBinding::new(binding, QuitScratchpad, context(id)),
        BindingId::MoveToBlockStart => KeyBinding::new(binding, MoveToBlockStart, context(id)),
        BindingId::MoveToBlockEnd => KeyBinding::new(binding, MoveToBlockEnd, context(id)),
        BindingId::SelectAll => KeyBinding::new(binding, SelectAll, context(id)),
        BindingId::Search => KeyBinding::new(binding, Search, context(id)),
        BindingId::Undo => KeyBinding::new(binding, Undo, context(id)),
        BindingId::Redo => KeyBinding::new(binding, Redo, context(id)),
        BindingId::Cut => KeyBinding::new(binding, Cut, context(id)),
        BindingId::Copy => KeyBinding::new(binding, Copy, context(id)),
        BindingId::Paste => KeyBinding::new(binding, Paste, context(id)),
    }
}

pub fn install_native_menus(cx: &mut App) {
    cx.set_menus(native_menus());
}

fn native_menus() -> Vec<Menu> {
    let mut application_items = BINDING_DEFINITIONS
        .iter()
        .filter(|definition| {
            definition.native_menu_section == NativeMenuSection::Application
                && definition.id != BindingId::QuitScratchpad
        })
        .map(native_menu_item)
        .collect::<Vec<_>>();
    application_items.extend([
        MenuItem::separator(),
        MenuItem::os_submenu("Services", SystemMenuType::Services),
        MenuItem::separator(),
    ]);
    application_items.extend(
        BINDING_DEFINITIONS
            .iter()
            .filter(|definition| definition.id == BindingId::QuitScratchpad)
            .map(native_menu_item),
    );

    let file_items = menu_section_items(NativeMenuSection::File);
    let mut edit_items = Vec::new();
    for section in [
        NativeMenuSection::EditHistory,
        NativeMenuSection::EditClipboard,
        NativeMenuSection::EditSelection,
        NativeMenuSection::EditNavigation,
        NativeMenuSection::EditSearch,
    ] {
        append_menu_section(&mut edit_items, section);
    }

    vec![
        Menu::new("Scratchpad").items(application_items),
        Menu::new("File").items(file_items),
        Menu::new("Edit").items(edit_items),
    ]
}

fn append_menu_section(items: &mut Vec<MenuItem>, section: NativeMenuSection) {
    let section_items = menu_section_items(section);
    if section_items.is_empty() {
        return;
    }
    if !items.is_empty() {
        items.push(MenuItem::separator());
    }
    items.extend(section_items);
}

fn menu_section_items(section: NativeMenuSection) -> Vec<MenuItem> {
    BINDING_DEFINITIONS
        .iter()
        .filter(|definition| definition.native_menu_section == section)
        .map(native_menu_item)
        .collect()
}

fn native_menu_item(definition: &BindingDefinition) -> MenuItem {
    let os_action = match definition.id {
        BindingId::Cut => Some(OsAction::Cut),
        BindingId::Copy => Some(OsAction::Copy),
        BindingId::Paste => Some(OsAction::Paste),
        _ => None,
    };
    MenuItem::Action {
        name: native_menu_title(definition).into(),
        action: boxed_action(definition.id),
        os_action,
        checked: false,
        disabled: false,
    }
}

fn native_menu_title(definition: &BindingDefinition) -> &'static str {
    match definition.id {
        BindingId::OpenSettings => "Settings…",
        BindingId::ChangeSyntax => "Change Language/Syntax…",
        BindingId::Search => "Find…",
        _ => definition.title,
    }
}

pub fn definition_categories() -> impl Iterator<Item = &'static str> {
    let mut seen = HashSet::new();
    BINDING_DEFINITIONS.iter().filter_map(move |definition| {
        seen.insert(definition.category)
            .then_some(definition.category)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_should_fall_back_to_defaults_for_invalid_persisted_binding() {
        let overrides = BTreeMap::from([(
            BindingId::CreateBlockAfter.storage_key().to_owned(),
            "not-a-valid--binding".to_owned(),
        )]);
        let config = KeybindingConfig::from_overrides(overrides);

        assert_eq!(
            config.binding(BindingId::CreateBlockAfter),
            default_binding(BindingId::CreateBlockAfter)
        );
    }

    #[test]
    fn config_should_use_valid_persisted_binding() {
        let overrides = BTreeMap::from([(
            BindingId::CreateBlockAfter.storage_key().to_owned(),
            "secondary-shift-n".to_owned(),
        )]);
        let config = KeybindingConfig::from_overrides(overrides);

        assert_eq!(
            config.binding(BindingId::CreateBlockAfter),
            "secondary-shift-n"
        );
    }

    #[test]
    fn config_should_detect_conflicting_shortcuts() {
        let config = KeybindingConfig {
            bindings: BINDING_DEFINITIONS
                .iter()
                .map(|definition| (definition.id, default_binding(definition.id).to_owned()))
                .collect(),
        };

        assert_eq!(
            config.conflict(BindingId::CreateBlockAfter, "secondary-,"),
            Some(BindingId::OpenSettings)
        );
    }

    #[test]
    fn create_block_after_should_override_the_focused_editor_context() {
        use gpui::{KeyContext, Keymap};
        use gpui_component::input::Enter;

        let shortcut = default_binding(BindingId::CreateBlockAfter);
        let keymap = Keymap::new(vec![
            KeyBinding::new(
                shortcut,
                Enter {
                    secondary: true,
                    shift: false,
                },
                Some(INPUT_CONTEXT),
            ),
            key_binding(BindingId::CreateBlockAfter, shortcut),
        ]);
        let Ok(app_context) = KeyContext::parse(SCRATCHPAD_CONTEXT) else {
            panic!("invalid app key context");
        };
        let Ok(input_context) = KeyContext::parse(INPUT_CONTEXT) else {
            panic!("invalid editor key context");
        };
        let contexts = [app_context, input_context];
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid default shortcut");
        };
        let (matches, pending) = keymap.bindings_for_input(&[keystroke], &contexts);

        assert!(!pending);
        assert!(
            matches
                .first()
                .is_some_and(|binding| binding.action().partial_eq(&CreateBlockAfter))
        );
    }

    #[test]
    fn default_shortcuts_should_not_conflict() {
        let shortcuts = BINDING_DEFINITIONS
            .iter()
            .map(|definition| default_binding(definition.id))
            .collect::<HashSet<_>>();

        assert_eq!(shortcuts.len(), BINDING_DEFINITIONS.len());
    }

    #[test]
    fn default_shortcuts_should_all_be_valid() {
        let invalid = BINDING_DEFINITIONS
            .iter()
            .filter(|definition| validate_binding(default_binding(definition.id)).is_err())
            .map(|definition| definition.id)
            .collect::<Vec<_>>();

        assert!(invalid.is_empty(), "invalid default shortcuts: {invalid:?}");
    }

    #[test]
    fn native_menus_should_include_every_configurable_action_once() {
        let mut actual = native_menus()
            .into_iter()
            .flat_map(|menu| menu.items)
            .filter_map(|item| match item {
                MenuItem::Action { action, .. } => Some(action.name()),
                _ => None,
            })
            .collect::<Vec<_>>();
        actual.sort_unstable();
        let mut expected = BINDING_DEFINITIONS
            .iter()
            .map(|definition| action_name(definition.id))
            .collect::<Vec<_>>();
        expected.sort_unstable();

        assert_eq!(actual, expected);
    }

    #[test]
    fn native_menus_should_use_standard_macos_menu_order() {
        let names = native_menus()
            .into_iter()
            .map(|menu| menu.name.to_string())
            .collect::<Vec<_>>();

        assert_eq!(names, ["Scratchpad", "File", "Edit"]);
    }

    #[test]
    fn block_start_should_override_the_editors_document_start_action() {
        use gpui::{KeyContext, Keymap};

        let shortcut = default_binding(BindingId::MoveToBlockStart);
        let keymap = Keymap::new(vec![
            KeyBinding::new(shortcut, MoveToStart, Some(INPUT_CONTEXT)),
            key_binding(BindingId::MoveToBlockStart, shortcut),
        ]);
        let Ok(input_context) = KeyContext::parse(INPUT_CONTEXT) else {
            panic!("invalid editor key context");
        };
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid default shortcut");
        };
        let (matches, pending) = keymap.bindings_for_input(&[keystroke], &[input_context]);

        assert!(!pending);
        assert!(
            matches
                .first()
                .is_some_and(|binding| binding.action().partial_eq(&MoveToBlockStart))
        );
    }
}
