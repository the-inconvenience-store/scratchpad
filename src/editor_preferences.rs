use std::collections::BTreeMap;

use gpui::{Context, Window};
use gpui_component::input::{InputState, TabSize};

use crate::store::{Store, StoreError};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EditorPreferenceId {
    Calculations,
    CaptureSelectedText,
    Spellcheck,
    Replaceable,
    ShowWhitespaces,
    SoftWrap,
    Folding,
    IndentGuides,
    TabWidth,
    HardTabs,
    ScrollBeyondLastLine,
    CursorSurroundingLines,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EditorPreferences {
    pub calculations: bool,
    pub capture_selected_text: bool,
    pub spellcheck: bool,
    pub replaceable: bool,
    pub show_whitespaces: bool,
    pub soft_wrap: bool,
    pub folding: bool,
    pub indent_guides: bool,
    pub tab_width: usize,
    pub hard_tabs: bool,
    pub scroll_beyond_last_line: usize,
    pub cursor_surrounding_lines: usize,
}

impl Default for EditorPreferences {
    fn default() -> Self {
        Self {
            calculations: true,
            capture_selected_text: true,
            spellcheck: true,
            replaceable: true,
            show_whitespaces: false,
            soft_wrap: true,
            folding: true,
            indent_guides: true,
            tab_width: 4,
            hard_tabs: false,
            scroll_beyond_last_line: 4,
            cursor_surrounding_lines: 1,
        }
    }
}

impl EditorPreferences {
    pub fn load(store: &Store) -> Result<Self, StoreError> {
        Ok(Self::from_values(store.load_preferences()?))
    }

    fn from_values(values: BTreeMap<String, String>) -> Self {
        let defaults = Self::default();
        Self {
            calculations: parse_bool(&values, EditorPreferenceId::Calculations)
                .unwrap_or(defaults.calculations),
            capture_selected_text: parse_bool(&values, EditorPreferenceId::CaptureSelectedText)
                .unwrap_or(defaults.capture_selected_text),
            spellcheck: parse_bool(&values, EditorPreferenceId::Spellcheck)
                .unwrap_or(defaults.spellcheck),
            replaceable: parse_bool(&values, EditorPreferenceId::Replaceable)
                .unwrap_or(defaults.replaceable),
            show_whitespaces: parse_bool(&values, EditorPreferenceId::ShowWhitespaces)
                .unwrap_or(defaults.show_whitespaces),
            soft_wrap: parse_bool(&values, EditorPreferenceId::SoftWrap)
                .unwrap_or(defaults.soft_wrap),
            folding: parse_bool(&values, EditorPreferenceId::Folding).unwrap_or(defaults.folding),
            indent_guides: parse_bool(&values, EditorPreferenceId::IndentGuides)
                .unwrap_or(defaults.indent_guides),
            tab_width: parse_usize(&values, EditorPreferenceId::TabWidth, 1..=16)
                .unwrap_or(defaults.tab_width),
            hard_tabs: parse_bool(&values, EditorPreferenceId::HardTabs)
                .unwrap_or(defaults.hard_tabs),
            scroll_beyond_last_line: parse_usize(
                &values,
                EditorPreferenceId::ScrollBeyondLastLine,
                0..=100,
            )
            .unwrap_or(defaults.scroll_beyond_last_line),
            cursor_surrounding_lines: parse_usize(
                &values,
                EditorPreferenceId::CursorSurroundingLines,
                0..=20,
            )
            .unwrap_or(defaults.cursor_surrounding_lines),
        }
    }

    pub fn bool_value(&self, id: EditorPreferenceId) -> Option<bool> {
        match id {
            EditorPreferenceId::Calculations => Some(self.calculations),
            EditorPreferenceId::CaptureSelectedText => Some(self.capture_selected_text),
            EditorPreferenceId::Spellcheck => Some(self.spellcheck),
            EditorPreferenceId::Replaceable => Some(self.replaceable),
            EditorPreferenceId::ShowWhitespaces => Some(self.show_whitespaces),
            EditorPreferenceId::SoftWrap => Some(self.soft_wrap),
            EditorPreferenceId::Folding => Some(self.folding),
            EditorPreferenceId::IndentGuides => Some(self.indent_guides),
            EditorPreferenceId::HardTabs => Some(self.hard_tabs),
            EditorPreferenceId::TabWidth
            | EditorPreferenceId::ScrollBeyondLastLine
            | EditorPreferenceId::CursorSurroundingLines => None,
        }
    }

    pub fn usize_value(&self, id: EditorPreferenceId) -> Option<usize> {
        match id {
            EditorPreferenceId::TabWidth => Some(self.tab_width),
            EditorPreferenceId::ScrollBeyondLastLine => Some(self.scroll_beyond_last_line),
            EditorPreferenceId::CursorSurroundingLines => Some(self.cursor_surrounding_lines),
            EditorPreferenceId::Replaceable
            | EditorPreferenceId::Calculations
            | EditorPreferenceId::CaptureSelectedText
            | EditorPreferenceId::Spellcheck
            | EditorPreferenceId::ShowWhitespaces
            | EditorPreferenceId::SoftWrap
            | EditorPreferenceId::Folding
            | EditorPreferenceId::IndentGuides
            | EditorPreferenceId::HardTabs => None,
        }
    }

    pub fn set_bool(&mut self, id: EditorPreferenceId, value: bool) {
        match id {
            EditorPreferenceId::Calculations => self.calculations = value,
            EditorPreferenceId::CaptureSelectedText => self.capture_selected_text = value,
            EditorPreferenceId::Spellcheck => self.spellcheck = value,
            EditorPreferenceId::Replaceable => self.replaceable = value,
            EditorPreferenceId::ShowWhitespaces => self.show_whitespaces = value,
            EditorPreferenceId::SoftWrap => self.soft_wrap = value,
            EditorPreferenceId::Folding => self.folding = value,
            EditorPreferenceId::IndentGuides => self.indent_guides = value,
            EditorPreferenceId::HardTabs => self.hard_tabs = value,
            EditorPreferenceId::TabWidth
            | EditorPreferenceId::ScrollBeyondLastLine
            | EditorPreferenceId::CursorSurroundingLines => {}
        }
    }

    pub fn set_usize(&mut self, id: EditorPreferenceId, value: usize) {
        match id {
            EditorPreferenceId::TabWidth => self.tab_width = value.clamp(1, 16),
            EditorPreferenceId::ScrollBeyondLastLine => {
                self.scroll_beyond_last_line = value.min(100);
            }
            EditorPreferenceId::CursorSurroundingLines => {
                self.cursor_surrounding_lines = value.min(20);
            }
            EditorPreferenceId::Replaceable
            | EditorPreferenceId::Calculations
            | EditorPreferenceId::CaptureSelectedText
            | EditorPreferenceId::Spellcheck
            | EditorPreferenceId::ShowWhitespaces
            | EditorPreferenceId::SoftWrap
            | EditorPreferenceId::Folding
            | EditorPreferenceId::IndentGuides
            | EditorPreferenceId::HardTabs => {}
        }
    }

    pub fn is_default(&self, id: EditorPreferenceId) -> bool {
        let defaults = Self::default();
        self.bool_value(id)
            .zip(defaults.bool_value(id))
            .is_some_and(|(value, default)| value == default)
            || self
                .usize_value(id)
                .zip(defaults.usize_value(id))
                .is_some_and(|(value, default)| value == default)
    }

    pub fn reset(&mut self, id: EditorPreferenceId) {
        let defaults = Self::default();
        if let Some(value) = defaults.bool_value(id) {
            self.set_bool(id, value);
        } else if let Some(value) = defaults.usize_value(id) {
            self.set_usize(id, value);
        }
    }

    pub fn persist(&self, store: &Store, id: EditorPreferenceId) -> Result<(), StoreError> {
        if self.is_default(id) {
            return store.set_preference(id.storage_key(), None);
        }
        let value = self
            .bool_value(id)
            .map(|value| value.to_string())
            .or_else(|| self.usize_value(id).map(|value| value.to_string()));
        store.set_preference(id.storage_key(), value.as_deref())
    }

    pub fn configure(&self, state: InputState) -> InputState {
        state
            .searchable(true)
            .replaceable(self.replaceable)
            .show_whitespaces(self.show_whitespaces)
            .soft_wrap(self.soft_wrap)
            .folding(self.folding)
            .indent_guides(self.indent_guides)
            .tab_size(TabSize {
                tab_size: self.tab_width,
                hard_tabs: self.hard_tabs,
            })
            .scroll_beyond_last_line(Some(self.scroll_beyond_last_line))
            .cursor_surrounding_lines(Some(self.cursor_surrounding_lines))
    }

    pub fn apply_live(
        &self,
        state: &mut InputState,
        window: &mut Window,
        cx: &mut Context<InputState>,
    ) {
        state.set_show_whitespaces(self.show_whitespaces, window, cx);
        state.set_soft_wrap(self.soft_wrap, window, cx);
        state.set_folding(self.folding, window, cx);
        state.set_indent_guides(self.indent_guides, window, cx);
        state.set_scroll_beyond_last_line(Some(self.scroll_beyond_last_line), window, cx);
        state.set_cursor_surrounding_lines(Some(self.cursor_surrounding_lines), window, cx);
    }
}

impl EditorPreferenceId {
    pub fn storage_key(self) -> &'static str {
        match self {
            Self::Calculations => "editor.calculations",
            Self::CaptureSelectedText => "capture.selected_text",
            Self::Spellcheck => "editor.spellcheck",
            Self::Replaceable => "editor.replaceable",
            Self::ShowWhitespaces => "editor.show_whitespaces",
            Self::SoftWrap => "editor.soft_wrap",
            Self::Folding => "editor.folding",
            Self::IndentGuides => "editor.indent_guides",
            Self::TabWidth => "editor.tab_width",
            Self::HardTabs => "editor.hard_tabs",
            Self::ScrollBeyondLastLine => "editor.scroll_beyond_last_line",
            Self::CursorSurroundingLines => "editor.cursor_surrounding_lines",
        }
    }
}

fn parse_bool(values: &BTreeMap<String, String>, id: EditorPreferenceId) -> Option<bool> {
    values.get(id.storage_key())?.parse().ok()
}

fn parse_usize(
    values: &BTreeMap<String, String>,
    id: EditorPreferenceId,
    range: std::ops::RangeInclusive<usize>,
) -> Option<usize> {
    values
        .get(id.storage_key())?
        .parse()
        .ok()
        .filter(|value| range.contains(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_values_should_fall_back_to_defaults() {
        let values = BTreeMap::from([
            ("editor.soft_wrap".to_owned(), "sometimes".to_owned()),
            ("editor.tab_width".to_owned(), "0".to_owned()),
        ]);

        assert_eq!(
            EditorPreferences::from_values(values),
            EditorPreferences::default()
        );
    }

    #[test]
    fn valid_values_should_override_defaults() {
        let values = BTreeMap::from([
            ("editor.calculations".to_owned(), "false".to_owned()),
            ("capture.selected_text".to_owned(), "false".to_owned()),
            ("editor.spellcheck".to_owned(), "false".to_owned()),
            ("editor.show_whitespaces".to_owned(), "true".to_owned()),
            ("editor.tab_width".to_owned(), "8".to_owned()),
        ]);
        let preferences = EditorPreferences::from_values(values);

        assert!(!preferences.calculations);
        assert!(!preferences.capture_selected_text);
        assert!(!preferences.spellcheck);
        assert!(preferences.show_whitespaces);
        assert_eq!(preferences.tab_width, 8);
    }
}
