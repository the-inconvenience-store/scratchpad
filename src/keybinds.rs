use std::collections::{BTreeMap, HashSet};

use gpui::{
    Action, App, KeyBinding, KeybindingKeystroke, Keystroke, Menu, MenuItem, OsAction,
    SystemMenuType, Unbind, actions,
};
use gpui_component::input::{
    Copy, Cut, MoveToEnd, MoveToStart, Paste, Redo, Search, SelectAll, Undo,
};
use serde::Deserialize;
use thiserror::Error;

use crate::store::{Store, StoreError};

pub const SCRATCHPAD_CONTEXT: &str = "Scratchpad";
pub const WHITEBOARD_PREVIEW_SELECTED_KEY_CONTEXT: &str = "Scratchpad whiteboard_preview_selected";
const INPUT_CONTEXT: &str = "Input";
pub const WHITEBOARD_CONTEXT: &str = "Whiteboard";
pub const WHITEBOARD_TEXT_EDITING_CONTEXT: &str = "Whiteboard whiteboard_text_editing";
const WHITEBOARD_TOOL_CONTEXT: &str = "Whiteboard && !whiteboard_text_editing";
const WHITEBOARD_TEXT_COMMAND_CONTEXT: &str = "Whiteboard && whiteboard_text_editing";
const WHITEBOARD_PREVIEW_SELECTED_CONTEXT: &str = "Input && whiteboard_preview_selected";
const WHITEBOARD_OR_PREVIEW_SELECTED_CONTEXT: &str =
    "Whiteboard || (Input && whiteboard_preview_selected)";

actions!(
    scratchpad,
    [
        CreateDocument,
        OpenDocument,
        CloseDocument,
        RenameDocument,
        DeleteDocument,
        CreateBlockAfter,
        CreateBlockBefore,
        CreateBlockAtEnd,
        CreateBlockAtStart,
        CreateWhiteboardBlock,
        OpenSelectedWhiteboard,
        SplitBlock,
        ChangeSyntax,
        CaptureSelectedText,
        MoveToBlockStart,
        MoveToBlockEnd,
        OpenSettings,
        QuitScratchpad
    ]
);

#[derive(Action, Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[action(namespace = scratchpad, no_json)]
pub struct WhiteboardAction(pub WhiteboardBinding);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum WhiteboardBinding {
    Pan,
    Select,
    Pen,
    Rectangle,
    Ellipse,
    Diamond,
    Triangle,
    RoundedRectangle,
    Star,
    Hexagon,
    Line,
    Arrow,
    DashedArrow,
    Text,
    MindMap,
    Flowchart,
    Image,
    AcceptInlineCompletion,
    DeleteSelection,
    DeleteBlock,
    BringForward,
    BringToFront,
    SendBackward,
    SendToBack,
    Bold,
    Italic,
    Underline,
    Strikethrough,
    Highlight,
}

#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub enum BindingId {
    CreateDocument,
    OpenDocument,
    CloseDocument,
    RenameDocument,
    DeleteDocument,
    CreateBlockAfter,
    CreateBlockBefore,
    CreateBlockAtEnd,
    CreateBlockAtStart,
    CreateWhiteboardBlock,
    OpenSelectedWhiteboard,
    SplitBlock,
    ChangeSyntax,
    CaptureSelectedText,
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
    Whiteboard(WhiteboardBinding),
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
    FileOpen,
    FileManage,
    FileNewBlock,
    FileBlocks,
    EditHistory,
    EditClipboard,
    EditSelection,
    EditNavigation,
    EditSearch,
    Whiteboard,
    Hidden,
}

macro_rules! whiteboard_definition {
    ($binding:ident, $title:literal, $description:literal) => {
        BindingDefinition {
            id: BindingId::Whiteboard(WhiteboardBinding::$binding),
            category: "Whiteboard",
            title: $title,
            description: $description,
            native_menu_section: NativeMenuSection::Whiteboard,
        }
    };
}

pub const BINDING_DEFINITIONS: &[BindingDefinition] = &[
    BindingDefinition {
        id: BindingId::CreateDocument,
        category: "Documents",
        title: "New Document",
        description: "Create and open a new document.",
        native_menu_section: NativeMenuSection::FileOpen,
    },
    BindingDefinition {
        id: BindingId::OpenDocument,
        category: "Documents",
        title: "Open Document",
        description: "Choose an existing document to open.",
        native_menu_section: NativeMenuSection::FileOpen,
    },
    BindingDefinition {
        id: BindingId::CloseDocument,
        category: "Documents",
        title: "Close Document",
        description: "Close the active document without deleting it.",
        native_menu_section: NativeMenuSection::FileManage,
    },
    BindingDefinition {
        id: BindingId::RenameDocument,
        category: "Documents",
        title: "Rename Document",
        description: "Rename the active document.",
        native_menu_section: NativeMenuSection::FileManage,
    },
    BindingDefinition {
        id: BindingId::DeleteDocument,
        category: "Documents",
        title: "Delete Document",
        description: "Permanently delete the active document and all of its blocks.",
        native_menu_section: NativeMenuSection::FileManage,
    },
    BindingDefinition {
        id: BindingId::CreateBlockAfter,
        category: "Blocks",
        title: "New Block After Current",
        description: "Create a block below the active block and move the cursor to it.",
        native_menu_section: NativeMenuSection::FileNewBlock,
    },
    BindingDefinition {
        id: BindingId::CreateBlockBefore,
        category: "Blocks",
        title: "New Block Before Current",
        description: "Create a block above the active block and move the cursor to it.",
        native_menu_section: NativeMenuSection::FileNewBlock,
    },
    BindingDefinition {
        id: BindingId::CreateBlockAtEnd,
        category: "Blocks",
        title: "New Block at End",
        description: "Append a block to the scratchpad and move the cursor to it.",
        native_menu_section: NativeMenuSection::FileNewBlock,
    },
    BindingDefinition {
        id: BindingId::CreateBlockAtStart,
        category: "Blocks",
        title: "New Block at Start",
        description: "Prepend a block to the scratchpad and move the cursor to it.",
        native_menu_section: NativeMenuSection::FileNewBlock,
    },
    BindingDefinition {
        id: BindingId::CreateWhiteboardBlock,
        category: "Blocks",
        title: "New Whiteboard Block",
        description: "Create a Whiteboard Block below the active Block.",
        native_menu_section: NativeMenuSection::FileNewBlock,
    },
    BindingDefinition {
        id: BindingId::OpenSelectedWhiteboard,
        category: "Blocks",
        title: "Open Selected Whiteboard Block",
        description: "Open the selected Whiteboard Block in edit mode.",
        native_menu_section: NativeMenuSection::FileBlocks,
    },
    BindingDefinition {
        id: BindingId::SplitBlock,
        category: "Blocks",
        title: "Split Block at Cursor",
        description: "Move the text after the cursor into a new block.",
        native_menu_section: NativeMenuSection::FileBlocks,
    },
    BindingDefinition {
        id: BindingId::ChangeSyntax,
        category: "Editor",
        title: "Change Language/Syntax",
        description: "Open the language and syntax selector for the active block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::CaptureSelectedText,
        category: "Global Capture",
        title: "Capture Selected Text",
        description: "Double-tap this modifier in any app to append the selected text as a new Block.",
        native_menu_section: NativeMenuSection::Hidden,
    },
    BindingDefinition {
        id: BindingId::OpenSettings,
        category: "Application",
        title: "Settings",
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
        title: "Start of Block / Scratchpad",
        description: "Move to the start of the active block; press again to move to the first block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::MoveToBlockEnd,
        category: "Editor",
        title: "End of Block / Scratchpad",
        description: "Move to the end of the active block; press again to move to the final block.",
        native_menu_section: NativeMenuSection::EditNavigation,
    },
    BindingDefinition {
        id: BindingId::SelectAll,
        category: "Editor",
        title: "Select Block / Select All",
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
    whiteboard_definition!(
        Pan,
        "Whiteboard: Temporary Pan Tool",
        "Hold this shortcut to pan, then release it to restore the previous tool."
    ),
    whiteboard_definition!(
        Select,
        "Whiteboard: Select Tool",
        "Select Whiteboard elements."
    ),
    whiteboard_definition!(Pen, "Whiteboard: Pen Tool", "Draw freehand strokes."),
    whiteboard_definition!(Rectangle, "Whiteboard: Rectangle Tool", "Draw rectangles."),
    whiteboard_definition!(Ellipse, "Whiteboard: Ellipse Tool", "Draw ellipses."),
    whiteboard_definition!(Diamond, "Whiteboard: Diamond Tool", "Draw diamonds."),
    whiteboard_definition!(Triangle, "Whiteboard: Triangle Tool", "Draw triangles."),
    whiteboard_definition!(
        RoundedRectangle,
        "Whiteboard: Rounded Rectangle Tool",
        "Draw rounded rectangles."
    ),
    whiteboard_definition!(Star, "Whiteboard: Star Tool", "Draw stars."),
    whiteboard_definition!(Hexagon, "Whiteboard: Hexagon Tool", "Draw hexagons."),
    whiteboard_definition!(Line, "Whiteboard: Line Tool", "Draw straight lines."),
    whiteboard_definition!(Arrow, "Whiteboard: Arrow Tool", "Draw arrows."),
    whiteboard_definition!(
        DashedArrow,
        "Whiteboard: Dashed Arrow Tool",
        "Draw dashed arrows."
    ),
    whiteboard_definition!(Text, "Whiteboard: Text Tool", "Add rich text."),
    whiteboard_definition!(MindMap, "Whiteboard: Mind Map Tool", "Add a mind map."),
    whiteboard_definition!(Flowchart, "Whiteboard: Flowchart Tool", "Add a flowchart."),
    whiteboard_definition!(Image, "Whiteboard: Image Tool", "Place an image."),
    whiteboard_definition!(
        AcceptInlineCompletion,
        "Whiteboard: Accept Inline Completion",
        "Accept an inline calculation or insert a tab while editing Whiteboard text."
    ),
    whiteboard_definition!(
        DeleteSelection,
        "Whiteboard: Delete Selection",
        "Delete selected Whiteboard elements or a selected Whiteboard Block."
    ),
    whiteboard_definition!(
        DeleteBlock,
        "Whiteboard: Delete Selected Block",
        "Delete the selected Whiteboard Block using the forward-delete key."
    ),
    whiteboard_definition!(
        BringForward,
        "Whiteboard: Bring Forward",
        "Move selected elements forward one layer."
    ),
    whiteboard_definition!(
        BringToFront,
        "Whiteboard: Bring to Front",
        "Move selected elements to the front."
    ),
    whiteboard_definition!(
        SendBackward,
        "Whiteboard: Send Backward",
        "Move selected elements backward one layer."
    ),
    whiteboard_definition!(
        SendToBack,
        "Whiteboard: Send to Back",
        "Move selected elements to the back."
    ),
    whiteboard_definition!(Bold, "Whiteboard: Bold", "Toggle bold text formatting."),
    whiteboard_definition!(
        Italic,
        "Whiteboard: Italic",
        "Toggle italic text formatting."
    ),
    whiteboard_definition!(
        Underline,
        "Whiteboard: Underline",
        "Toggle underline text formatting."
    ),
    whiteboard_definition!(
        Strikethrough,
        "Whiteboard: Strikethrough",
        "Toggle strikethrough text formatting."
    ),
    whiteboard_definition!(
        Highlight,
        "Whiteboard: Highlight",
        "Toggle text highlighting."
    ),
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
                .filter(|binding| validate_bound_action(definition.id, binding, false).is_ok())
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
            (*other_id != id
                && (other_binding == binding
                    || (id != BindingId::CaptureSelectedText
                        && *other_id != BindingId::CaptureSelectedText
                        && conflicting_shortcut(other_binding, binding))))
            .then_some(*other_id)
        })
    }
}

// GPUI may dispatch a complete shortcut instead of waiting for a longer
// sequence with the same prefix. Registration order must not determine which
// configured action works, either immediately or after reopening.
fn conflicting_shortcut(left: &str, right: &str) -> bool {
    left.split_whitespace()
        .zip(right.split_whitespace())
        .all(|(left, right)| {
            Keystroke::parse(left)
                .ok()
                .zip(Keystroke::parse(right).ok())
                .is_some_and(|(left, right)| {
                    left.modifiers == right.modifiers && left.key == right.key
                })
        })
}

#[derive(Debug, Error)]
pub enum KeybindingError {
    #[error("Invalid shortcut: {0}")]
    Invalid(String),
    #[error("The shortcut conflicts with {}.", .0.title())]
    Conflict(BindingId),
    #[error("Could not save the shortcut")]
    Store(#[source] StoreError),
}

impl BindingId {
    pub fn storage_key(self) -> &'static str {
        match self {
            Self::CreateDocument => "create_document",
            Self::OpenDocument => "open_document",
            Self::CloseDocument => "close_document",
            Self::RenameDocument => "rename_document",
            Self::DeleteDocument => "delete_document",
            Self::CreateBlockAfter => "create_block_after",
            Self::CreateBlockBefore => "create_block_before",
            Self::CreateBlockAtEnd => "create_block_at_end",
            Self::CreateBlockAtStart => "create_block_at_start",
            Self::CreateWhiteboardBlock => "create_whiteboard_block",
            Self::OpenSelectedWhiteboard => "open_selected_whiteboard",
            Self::SplitBlock => "split_block",
            Self::ChangeSyntax => "change_syntax",
            Self::CaptureSelectedText => "capture_selected_text",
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
            Self::Whiteboard(binding) => binding.storage_key(),
        }
    }

    pub fn title(self) -> &'static str {
        definition(self).title
    }
}

impl WhiteboardBinding {
    fn is_tool(self) -> bool {
        matches!(
            self,
            Self::Pan
                | Self::Select
                | Self::Pen
                | Self::Rectangle
                | Self::Ellipse
                | Self::Diamond
                | Self::Triangle
                | Self::RoundedRectangle
                | Self::Star
                | Self::Hexagon
                | Self::Line
                | Self::Arrow
                | Self::DashedArrow
                | Self::Text
                | Self::MindMap
                | Self::Flowchart
                | Self::Image
        )
    }

    fn storage_key(self) -> &'static str {
        match self {
            Self::Pan => "whiteboard_pan",
            Self::Select => "whiteboard_select",
            Self::Pen => "whiteboard_pen",
            Self::Rectangle => "whiteboard_rectangle",
            Self::Ellipse => "whiteboard_ellipse",
            Self::Diamond => "whiteboard_diamond",
            Self::Triangle => "whiteboard_triangle",
            Self::RoundedRectangle => "whiteboard_rounded_rectangle",
            Self::Star => "whiteboard_star",
            Self::Hexagon => "whiteboard_hexagon",
            Self::Line => "whiteboard_line",
            Self::Arrow => "whiteboard_arrow",
            Self::DashedArrow => "whiteboard_dashed_arrow",
            Self::Text => "whiteboard_text",
            Self::MindMap => "whiteboard_mind_map",
            Self::Flowchart => "whiteboard_flowchart",
            Self::Image => "whiteboard_image",
            Self::AcceptInlineCompletion => "whiteboard_accept_inline_completion",
            Self::DeleteSelection => "whiteboard_delete_selection",
            Self::DeleteBlock => "whiteboard_delete_block",
            Self::BringForward => "whiteboard_bring_forward",
            Self::BringToFront => "whiteboard_bring_to_front",
            Self::SendBackward => "whiteboard_send_backward",
            Self::SendToBack => "whiteboard_send_to_back",
            Self::Bold => "whiteboard_bold",
            Self::Italic => "whiteboard_italic",
            Self::Underline => "whiteboard_underline",
            Self::Strikethrough => "whiteboard_strikethrough",
            Self::Highlight => "whiteboard_highlight",
        }
    }

    fn default_binding(self) -> &'static str {
        match self {
            Self::Pan => "space",
            Self::Select => "v",
            Self::Pen => "p",
            Self::Rectangle => "r",
            Self::Ellipse => "o",
            Self::Diamond => "d",
            Self::Triangle => "g",
            Self::RoundedRectangle => "u",
            Self::Star => "s",
            Self::Hexagon => "x",
            Self::Line => "l",
            Self::Arrow => "a",
            Self::DashedArrow => "k",
            Self::Text => "t",
            Self::MindMap => "m",
            Self::Flowchart => "f",
            Self::Image => "i",
            Self::AcceptInlineCompletion => "tab",
            Self::DeleteSelection => "backspace",
            Self::DeleteBlock => "delete",
            Self::BringForward => "secondary-]",
            Self::BringToFront => "secondary-shift-]",
            Self::SendBackward => "secondary-[",
            Self::SendToBack => "secondary-shift-[",
            Self::Bold => "secondary-b",
            Self::Italic => "secondary-i",
            Self::Underline => "secondary-u",
            Self::Strikethrough => "secondary-shift-x",
            Self::Highlight => "secondary-shift-h",
        }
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
        if uses_gpui_key_binding(definition.id) {
            cx.bind_keys([key_binding(definition.id, config.binding(definition.id))]);
        }
        if let Some(binding) =
            whiteboard_standard_key_binding(definition.id, config.binding(definition.id))
        {
            cx.bind_keys([binding]);
        }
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
    let previous = persist_binding(store, config, id, binding)?;
    if uses_gpui_key_binding(id) {
        bind_replacement(
            cx,
            id,
            previous.as_deref().unwrap_or_else(|| default_binding(id)),
            binding,
        );
    }
    install_native_menus(cx);
    Ok(())
}

pub(crate) fn persist_binding(
    store: &Store,
    config: &mut KeybindingConfig,
    id: BindingId,
    binding: &str,
) -> Result<Option<String>, KeybindingError> {
    validate_binding_for(id, binding)?;
    if let Some(conflict) = config.conflict(id, binding) {
        return Err(KeybindingError::Conflict(conflict));
    }
    let persisted = (binding != default_binding(id)).then_some(binding);
    store
        .set_keybinding(id.storage_key(), persisted)
        .map_err(KeybindingError::Store)?;
    Ok(config.bindings.insert(id, binding.to_owned()))
}

pub fn display_binding(binding: &str) -> String {
    if let Some(display) = crate::global_capture::display_capture_binding(binding) {
        return display.to_owned();
    }
    binding
        .split_whitespace()
        .filter_map(|part| Keystroke::parse(part).ok())
        .map(|stroke| gpui_component::kbd::Kbd::format(&stroke))
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn validate_binding_for(id: BindingId, binding: &str) -> Result<(), KeybindingError> {
    validate_bound_action(id, binding, true)
}

fn validate_bound_action(
    id: BindingId,
    binding: &str,
    portable: bool,
) -> Result<(), KeybindingError> {
    if id == BindingId::CaptureSelectedText {
        return crate::global_capture::is_capture_binding(binding)
            .then_some(())
            .ok_or_else(|| {
                KeybindingError::Invalid(
                    "choose a double-tap of Shift, Control, Option, or Command".to_owned(),
                )
            });
    }
    if portable && binding.len() > 256 {
        return Err(KeybindingError::Invalid(
            "a shortcut may be at most 256 bytes".to_owned(),
        ));
    }
    let mut strokes = binding.split_whitespace().peekable();
    if strokes.peek().is_none() {
        return Err(KeybindingError::Invalid(
            "a shortcut cannot be empty".to_owned(),
        ));
    }
    for (index, part) in strokes.enumerate() {
        if index > 0 && !uses_gpui_key_binding(id) {
            return Err(KeybindingError::Invalid(
                "this action requires a single keystroke".to_owned(),
            ));
        }
        let stroke =
            Keystroke::parse(part).map_err(|error| KeybindingError::Invalid(error.to_string()))?;
        if portable && (stroke.key_char.is_some() || !portable_key(&stroke.key)) {
            return Err(KeybindingError::Invalid(
                "use an ASCII key or a GPUI key name such as enter, escape, left, or f5".to_owned(),
            ));
        }
    }
    Ok(())
}

fn portable_key(key: &str) -> bool {
    key.as_bytes()
        .first()
        .is_some_and(|byte| key.len() == 1 && byte.is_ascii_graphic())
        || matches!(
            key,
            "enter"
                | "escape"
                | "left"
                | "right"
                | "up"
                | "down"
                | "space"
                | "tab"
                | "backspace"
                | "delete"
                | "home"
                | "end"
                | "pageup"
                | "pagedown"
                | "insert"
        )
        || key.strip_prefix('f').is_some_and(|number| {
            !number.starts_with('0')
                && number
                    .parse::<u8>()
                    .is_ok_and(|number| (1..=35).contains(&number))
        })
}

fn definition(id: BindingId) -> &'static BindingDefinition {
    BINDING_DEFINITIONS
        .iter()
        .find(|definition| definition.id == id)
        .unwrap_or(&BINDING_DEFINITIONS[0])
}

pub(crate) fn default_binding(id: BindingId) -> &'static str {
    match id {
        BindingId::CreateDocument => "secondary-n",
        BindingId::OpenDocument => "secondary-o",
        BindingId::CloseDocument => "secondary-w",
        BindingId::RenameDocument => "secondary-shift-r",
        BindingId::DeleteDocument => "secondary-shift-backspace",
        BindingId::CreateBlockAfter => "secondary-enter",
        BindingId::CreateBlockBefore => "alt-enter",
        BindingId::CreateBlockAtEnd => "secondary-shift-enter",
        BindingId::CreateBlockAtStart => "alt-shift-enter",
        BindingId::CreateWhiteboardBlock => "secondary-shift-w",
        BindingId::OpenSelectedWhiteboard => "enter",
        BindingId::SplitBlock => "secondary-alt-enter",
        BindingId::ChangeSyntax => "secondary-l",
        BindingId::CaptureSelectedText => "double-shift",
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
        BindingId::Whiteboard(binding) => binding.default_binding(),
    }
}

fn uses_gpui_key_binding(id: BindingId) -> bool {
    !matches!(
        id,
        BindingId::CaptureSelectedText
            | BindingId::OpenSelectedWhiteboard
            | BindingId::Whiteboard(WhiteboardBinding::Pan | WhiteboardBinding::DeleteBlock)
    )
}

pub(crate) fn binding_matches_keystroke(binding: &str, keystroke: &Keystroke) -> bool {
    Keystroke::parse(binding).is_ok_and(|configured| {
        keystroke.should_match(&KeybindingKeystroke::from_keystroke(configured))
    })
}

fn action_name(id: BindingId) -> &'static str {
    boxed_action(id).name()
}

fn boxed_action(id: BindingId) -> Box<dyn Action> {
    match id {
        BindingId::CreateDocument => Box::new(CreateDocument),
        BindingId::OpenDocument => Box::new(OpenDocument),
        BindingId::CloseDocument => Box::new(CloseDocument),
        BindingId::RenameDocument => Box::new(RenameDocument),
        BindingId::DeleteDocument => Box::new(DeleteDocument),
        BindingId::CreateBlockAfter => Box::new(CreateBlockAfter),
        BindingId::CreateBlockBefore => Box::new(CreateBlockBefore),
        BindingId::CreateBlockAtEnd => Box::new(CreateBlockAtEnd),
        BindingId::CreateBlockAtStart => Box::new(CreateBlockAtStart),
        BindingId::CreateWhiteboardBlock => Box::new(CreateWhiteboardBlock),
        BindingId::OpenSelectedWhiteboard => Box::new(OpenSelectedWhiteboard),
        BindingId::SplitBlock => Box::new(SplitBlock),
        BindingId::ChangeSyntax => Box::new(ChangeSyntax),
        BindingId::CaptureSelectedText => Box::new(CaptureSelectedText),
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
        BindingId::Whiteboard(binding) => Box::new(WhiteboardAction(binding)),
    }
}

fn context(id: BindingId) -> Option<&'static str> {
    match id {
        BindingId::CreateDocument
        | BindingId::OpenDocument
        | BindingId::CloseDocument
        | BindingId::RenameDocument
        | BindingId::DeleteDocument
        | BindingId::CreateBlockAfter
        | BindingId::CreateBlockBefore
        | BindingId::CreateBlockAtEnd
        | BindingId::CreateBlockAtStart
        | BindingId::CreateWhiteboardBlock
        | BindingId::SplitBlock
        | BindingId::ChangeSyntax
        | BindingId::CaptureSelectedText
        | BindingId::OpenSettings
        | BindingId::QuitScratchpad => None,
        BindingId::OpenSelectedWhiteboard => Some(WHITEBOARD_PREVIEW_SELECTED_CONTEXT),
        BindingId::MoveToBlockStart
        | BindingId::MoveToBlockEnd
        | BindingId::SelectAll
        | BindingId::Search
        | BindingId::Undo
        | BindingId::Redo
        | BindingId::Cut
        | BindingId::Copy
        | BindingId::Paste => Some(INPUT_CONTEXT),
        BindingId::Whiteboard(WhiteboardBinding::AcceptInlineCompletion) => {
            Some(WHITEBOARD_TEXT_COMMAND_CONTEXT)
        }
        BindingId::Whiteboard(WhiteboardBinding::DeleteSelection) => {
            Some(WHITEBOARD_OR_PREVIEW_SELECTED_CONTEXT)
        }
        BindingId::Whiteboard(WhiteboardBinding::DeleteBlock) => {
            Some(WHITEBOARD_PREVIEW_SELECTED_CONTEXT)
        }
        BindingId::Whiteboard(binding) if binding.is_tool() => Some(WHITEBOARD_TOOL_CONTEXT),
        BindingId::Whiteboard(_) => Some(WHITEBOARD_CONTEXT),
    }
}

fn bind_replacement(cx: &mut App, id: BindingId, previous: &str, replacement: &str) {
    if previous == replacement {
        return;
    }

    let unbind = KeyBinding::new(previous, Unbind(action_name(id).into()), context(id));
    cx.bind_keys([unbind, key_binding(id, replacement)]);
    if is_whiteboard_standard_action(id) {
        cx.bind_keys([KeyBinding::new(
            previous,
            Unbind(action_name(id).into()),
            Some(WHITEBOARD_CONTEXT),
        )]);
        if let Some(binding) = whiteboard_standard_key_binding(id, replacement) {
            cx.bind_keys([binding]);
        }
    }
}

fn is_whiteboard_standard_action(id: BindingId) -> bool {
    matches!(
        id,
        BindingId::SelectAll
            | BindingId::Undo
            | BindingId::Redo
            | BindingId::Cut
            | BindingId::Copy
            | BindingId::Paste
    )
}

fn whiteboard_standard_key_binding(id: BindingId, binding: &str) -> Option<KeyBinding> {
    let context = Some(WHITEBOARD_CONTEXT);
    Some(match id {
        BindingId::SelectAll => KeyBinding::new(binding, SelectAll, context),
        BindingId::Undo => KeyBinding::new(binding, Undo, context),
        BindingId::Redo => KeyBinding::new(binding, Redo, context),
        BindingId::Cut => KeyBinding::new(binding, Cut, context),
        BindingId::Copy => KeyBinding::new(binding, Copy, context),
        BindingId::Paste => KeyBinding::new(binding, Paste, context),
        _ => return None,
    })
}

fn key_binding(id: BindingId, binding: &str) -> KeyBinding {
    match id {
        BindingId::CreateDocument => KeyBinding::new(binding, CreateDocument, context(id)),
        BindingId::OpenDocument => KeyBinding::new(binding, OpenDocument, context(id)),
        BindingId::CloseDocument => KeyBinding::new(binding, CloseDocument, context(id)),
        BindingId::RenameDocument => KeyBinding::new(binding, RenameDocument, context(id)),
        BindingId::DeleteDocument => KeyBinding::new(binding, DeleteDocument, context(id)),
        BindingId::CreateBlockAfter => KeyBinding::new(binding, CreateBlockAfter, context(id)),
        BindingId::CreateBlockBefore => KeyBinding::new(binding, CreateBlockBefore, context(id)),
        BindingId::CreateBlockAtEnd => KeyBinding::new(binding, CreateBlockAtEnd, context(id)),
        BindingId::CreateBlockAtStart => KeyBinding::new(binding, CreateBlockAtStart, context(id)),
        BindingId::CreateWhiteboardBlock => {
            KeyBinding::new(binding, CreateWhiteboardBlock, context(id))
        }
        BindingId::OpenSelectedWhiteboard => {
            KeyBinding::new(binding, OpenSelectedWhiteboard, context(id))
        }
        BindingId::SplitBlock => KeyBinding::new(binding, SplitBlock, context(id)),
        BindingId::ChangeSyntax => KeyBinding::new(binding, ChangeSyntax, context(id)),
        BindingId::CaptureSelectedText => {
            KeyBinding::new(binding, CaptureSelectedText, context(id))
        }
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
        BindingId::Whiteboard(action) => {
            KeyBinding::new(binding, WhiteboardAction(action), context(id))
        }
    }
}

pub fn install_native_menus(cx: &mut App) {
    cx.set_menus(native_menus());
    #[cfg(target_os = "macos")]
    native_menu_icons::apply(NATIVE_MENU_ICONS);
}

#[cfg(target_os = "macos")]
const NATIVE_MENU_ICONS: &[native_menu_icons::MenuIcon] = &[
    native_menu_icons::MenuIcon {
        title: "Settings",
        symbol: "gearshape",
    },
    native_menu_icons::MenuIcon {
        title: "New Document",
        symbol: "doc.badge.plus",
    },
    native_menu_icons::MenuIcon {
        title: "Open Document",
        symbol: "folder",
    },
    native_menu_icons::MenuIcon {
        title: "Close Document",
        symbol: "xmark",
    },
    native_menu_icons::MenuIcon {
        title: "Rename Document",
        symbol: "pencil",
    },
    native_menu_icons::MenuIcon {
        title: "Delete Document",
        symbol: "trash",
    },
    native_menu_icons::MenuIcon {
        title: "New Block",
        symbol: "plus.square",
    },
    native_menu_icons::MenuIcon {
        title: "Whiteboard",
        symbol: "scribble.variable",
    },
    native_menu_icons::MenuIcon {
        title: "After Current",
        symbol: "arrow.down",
    },
    native_menu_icons::MenuIcon {
        title: "Before Current",
        symbol: "arrow.up",
    },
    native_menu_icons::MenuIcon {
        title: "At End",
        symbol: "arrow.down.to.line",
    },
    native_menu_icons::MenuIcon {
        title: "At Start",
        symbol: "arrow.up.to.line",
    },
    native_menu_icons::MenuIcon {
        title: "Split Block at Cursor",
        symbol: "square.split.2x1",
    },
    native_menu_icons::MenuIcon {
        title: "Undo",
        symbol: "arrow.uturn.backward",
    },
    native_menu_icons::MenuIcon {
        title: "Redo",
        symbol: "arrow.uturn.forward",
    },
    native_menu_icons::MenuIcon {
        title: "Cut",
        symbol: "scissors",
    },
    native_menu_icons::MenuIcon {
        title: "Copy",
        symbol: "doc.on.doc",
    },
    native_menu_icons::MenuIcon {
        title: "Paste",
        symbol: "doc.on.clipboard",
    },
    native_menu_icons::MenuIcon {
        title: "Select Block / Select All",
        symbol: "rectangle.dashed",
    },
    native_menu_icons::MenuIcon {
        title: "Start of Block / Scratchpad",
        symbol: "arrow.up.to.line",
    },
    native_menu_icons::MenuIcon {
        title: "End of Block / Scratchpad",
        symbol: "arrow.down.to.line",
    },
    native_menu_icons::MenuIcon {
        title: "Change Language/Syntax",
        symbol: "chevron.left.forwardslash.chevron.right",
    },
    native_menu_icons::MenuIcon {
        title: "Find",
        symbol: "magnifyingglass",
    },
];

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

    let mut file_items = Vec::new();
    for section in [NativeMenuSection::FileOpen, NativeMenuSection::FileManage] {
        append_menu_section(&mut file_items, section);
    }
    let new_block_items = BINDING_DEFINITIONS
        .iter()
        .filter(|definition| definition.native_menu_section == NativeMenuSection::FileNewBlock)
        .map(|definition| native_menu_item_named(definition, new_block_menu_title(definition.id)))
        .collect::<Vec<_>>();
    if !new_block_items.is_empty() {
        file_items.push(MenuItem::separator());
        file_items.push(MenuItem::submenu(
            Menu::new("New Block").items(new_block_items),
        ));
    }
    file_items.extend(menu_section_items(NativeMenuSection::FileBlocks));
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
    let whiteboard_items = menu_section_items(NativeMenuSection::Whiteboard);
    if !whiteboard_items.is_empty() {
        edit_items.push(MenuItem::separator());
        edit_items.push(MenuItem::submenu(
            Menu::new("Whiteboard").items(whiteboard_items),
        ));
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
    native_menu_item_named(definition, definition.title)
}

fn native_menu_item_named(definition: &BindingDefinition, name: &'static str) -> MenuItem {
    let os_action = match definition.id {
        BindingId::Cut => Some(OsAction::Cut),
        BindingId::Copy => Some(OsAction::Copy),
        BindingId::Paste => Some(OsAction::Paste),
        _ => None,
    };
    MenuItem::Action {
        name: name.into(),
        action: boxed_action(definition.id),
        os_action,
        checked: false,
        disabled: false,
    }
}

fn new_block_menu_title(id: BindingId) -> &'static str {
    match id {
        BindingId::CreateBlockAfter => "After Current",
        BindingId::CreateBlockBefore => "Before Current",
        BindingId::CreateBlockAtEnd => "At End",
        BindingId::CreateBlockAtStart => "At Start",
        BindingId::CreateWhiteboardBlock => "Whiteboard",
        _ => definition(id).title,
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
    fn global_capture_config_should_validate_its_double_modifier_binding() {
        let valid = KeybindingConfig::from_overrides(BTreeMap::from([(
            BindingId::CaptureSelectedText.storage_key().to_owned(),
            "double-option".to_owned(),
        )]));
        let invalid = KeybindingConfig::from_overrides(BTreeMap::from([(
            BindingId::CaptureSelectedText.storage_key().to_owned(),
            "secondary-space".to_owned(),
        )]));

        assert_eq!(
            (
                valid.binding(BindingId::CaptureSelectedText),
                invalid.binding(BindingId::CaptureSelectedText),
            ),
            ("double-option", "double-shift")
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
    fn selected_whiteboard_enter_should_match_the_capture_handler() {
        let shortcut = default_binding(BindingId::OpenSelectedWhiteboard);
        let Ok(mut keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid open Whiteboard shortcut");
        };
        keystroke.key_char = Some("\n".to_owned());

        assert!(binding_matches_keystroke(shortcut, &keystroke));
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
            .filter(|definition| {
                validate_binding_for(definition.id, default_binding(definition.id)).is_err()
            })
            .map(|definition| definition.id)
            .collect::<Vec<_>>();

        assert!(invalid.is_empty(), "invalid default shortcuts: {invalid:?}");
    }

    #[test]
    fn temporary_pan_should_be_configurable_without_a_sticky_gpui_binding() {
        let id = BindingId::Whiteboard(WhiteboardBinding::Pan);
        let definition = BINDING_DEFINITIONS
            .iter()
            .find(|definition| definition.id == id);

        assert_eq!(
            (
                definition.map(|definition| definition.category),
                default_binding(id),
                uses_gpui_key_binding(id),
            ),
            (Some("Whiteboard"), "space", false)
        );
    }

    #[test]
    fn native_menus_should_include_every_menu_eligible_action_once() {
        fn collect_action_names(items: Vec<MenuItem>, names: &mut Vec<&'static str>) {
            for item in items {
                match item {
                    MenuItem::Action { action, .. } => names.push(action.name()),
                    MenuItem::Submenu(menu) => collect_action_names(menu.items, names),
                    MenuItem::Separator | MenuItem::SystemMenu(_) => {}
                }
            }
        }

        let mut actual = Vec::new();
        for menu in native_menus() {
            collect_action_names(menu.items, &mut actual);
        }
        actual.sort_unstable();
        let mut expected = BINDING_DEFINITIONS
            .iter()
            .filter(|definition| definition.native_menu_section != NativeMenuSection::Hidden)
            .map(|definition| action_name(definition.id))
            .collect::<Vec<_>>();
        expected.sort_unstable();

        assert_eq!(actual, expected);
    }

    #[test]
    fn global_capture_should_be_configurable_without_an_in_app_menu_action() {
        let id = BindingId::CaptureSelectedText;
        let definition = BINDING_DEFINITIONS
            .iter()
            .find(|definition| definition.id == id);

        assert_eq!(
            (
                definition.map(|definition| definition.category),
                definition.map(|definition| definition.native_menu_section),
                default_binding(id),
                uses_gpui_key_binding(id),
            ),
            (
                Some("Global Capture"),
                Some(NativeMenuSection::Hidden),
                "double-shift",
                false,
            )
        );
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
    fn file_menu_should_separate_document_and_block_actions() {
        let file_menu = native_menus()
            .into_iter()
            .find(|menu| menu.name == "File")
            .unwrap_or_else(|| panic!("File menu should exist"));
        let separators = file_menu
            .items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| matches!(item, MenuItem::Separator).then_some(index))
            .collect::<Vec<_>>();

        assert_eq!(separators, [2, 6]);
    }

    #[test]
    fn file_menu_should_group_new_block_actions_in_a_submenu() {
        let file_menu = native_menus()
            .into_iter()
            .find(|menu| menu.name == "File")
            .unwrap_or_else(|| panic!("File menu should exist"));
        let submenu = file_menu
            .items
            .into_iter()
            .find_map(|item| match item {
                MenuItem::Submenu(menu) if menu.name == "New Block" => Some(menu),
                _ => None,
            })
            .unwrap_or_else(|| panic!("New Block submenu should exist"));
        let titles = submenu
            .items
            .into_iter()
            .filter_map(|item| match item {
                MenuItem::Action { name, .. } => Some(name),
                _ => None,
            })
            .collect::<Vec<_>>();

        assert_eq!(
            titles,
            [
                "After Current",
                "Before Current",
                "At End",
                "At Start",
                "Whiteboard"
            ]
        );
    }

    #[test]
    fn native_menu_titles_should_match_binding_titles_without_ellipses() {
        fn collect_titles(items: Vec<MenuItem>, titles: &mut Vec<gpui::SharedString>) {
            for item in items {
                match item {
                    MenuItem::Action { name, .. } => titles.push(name),
                    MenuItem::Submenu(menu) => {
                        titles.push(menu.name.clone());
                        collect_titles(menu.items, titles);
                    }
                    MenuItem::Separator | MenuItem::SystemMenu(_) => {}
                }
            }
        }

        let mut titles = Vec::new();
        for menu in native_menus() {
            collect_titles(menu.items, &mut titles);
        }

        assert!(titles.iter().all(|title| !title.contains('…')));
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

    #[test]
    fn whiteboard_tool_shortcut_should_not_match_while_editing_text() {
        use gpui::{KeyContext, Keymap};

        let binding = BindingId::Whiteboard(WhiteboardBinding::Select);
        let shortcut = default_binding(binding);
        let keymap = Keymap::new(vec![key_binding(binding, shortcut)]);
        let Ok(context) = KeyContext::parse(WHITEBOARD_TEXT_EDITING_CONTEXT) else {
            panic!("invalid whiteboard text-editing key context");
        };
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid whiteboard tool shortcut");
        };
        let (matches, _) = keymap.bindings_for_input(&[keystroke], &[context]);

        assert!(matches.is_empty());
    }

    #[test]
    fn whiteboard_delete_shortcut_should_match_while_editing_text() {
        use gpui::{KeyContext, Keymap};

        let binding = BindingId::Whiteboard(WhiteboardBinding::DeleteSelection);
        let shortcut = default_binding(binding);
        let keymap = Keymap::new(vec![key_binding(binding, shortcut)]);
        let Ok(context) = KeyContext::parse(WHITEBOARD_TEXT_EDITING_CONTEXT) else {
            panic!("invalid whiteboard text-editing key context");
        };
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid whiteboard delete shortcut");
        };
        let (matches, _) = keymap.bindings_for_input(&[keystroke], &[context]);

        assert!(matches.first().is_some_and(|binding| {
            binding
                .action()
                .partial_eq(&WhiteboardAction(WhiteboardBinding::DeleteSelection))
        }));
    }

    #[test]
    fn whiteboard_backspace_should_match_the_selected_preview_capture_handler() {
        let binding = BindingId::Whiteboard(WhiteboardBinding::DeleteSelection);
        let shortcut = default_binding(binding);
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid Whiteboard delete shortcut");
        };

        assert!(binding_matches_keystroke(shortcut, &keystroke));
    }

    #[test]
    fn forward_delete_should_match_the_selected_preview_capture_handler() {
        let binding = BindingId::Whiteboard(WhiteboardBinding::DeleteBlock);
        let shortcut = default_binding(binding);
        let Ok(keystroke) = Keystroke::parse(shortcut) else {
            panic!("invalid forward-delete shortcut");
        };

        assert!(binding_matches_keystroke(shortcut, &keystroke));
    }

    #[test]
    fn whiteboard_completion_should_override_root_tab_navigation() {
        use gpui::{KeyContext, Keymap};

        let binding = BindingId::Whiteboard(WhiteboardBinding::AcceptInlineCompletion);
        let keymap = Keymap::new(vec![
            KeyBinding::new("tab", CreateDocument, Some("Root")),
            key_binding(binding, default_binding(binding)),
        ]);
        let Ok(root_context) = KeyContext::parse("Root") else {
            panic!("invalid root key context");
        };
        let Ok(whiteboard_context) = KeyContext::parse(WHITEBOARD_TEXT_EDITING_CONTEXT) else {
            panic!("invalid whiteboard text-editing key context");
        };
        let Ok(keystroke) = Keystroke::parse("tab") else {
            panic!("invalid tab shortcut");
        };
        let (matches, _) =
            keymap.bindings_for_input(&[keystroke], &[root_context, whiteboard_context]);

        assert!(matches.first().is_some_and(|binding| {
            binding
                .action()
                .partial_eq(&WhiteboardAction(WhiteboardBinding::AcceptInlineCompletion))
        }));
    }
}
