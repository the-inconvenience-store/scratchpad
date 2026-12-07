use anyhow::{Context as _, Result};
use gpui::{App, BorrowAppContext as _};
use gpui_component::{Theme, ThemeRegistry};
use serde::{Deserialize, Serialize};

use crate::{
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult},
};

pub const DEFAULT_THEME_NAME: &str = "Default Light";
const BUILTIN_THEME_NAMES: &[&str] = &[DEFAULT_THEME_NAME, "Default Dark"];
const THEME_PREFERENCE_KEY: &str = "appearance.theme";

const BUNDLED_THEMES: &[(&str, &str)] = &[
    ("adventure.json", include_str!("../themes/adventure.json")),
    ("alduin.json", include_str!("../themes/alduin.json")),
    ("asciinema.json", include_str!("../themes/asciinema.json")),
    ("aurora.json", include_str!("../themes/aurora.json")),
    ("ayu.json", include_str!("../themes/ayu.json")),
    ("catppuccin.json", include_str!("../themes/catppuccin.json")),
    ("everforest.json", include_str!("../themes/everforest.json")),
    ("fahrenheit.json", include_str!("../themes/fahrenheit.json")),
    ("flexoki.json", include_str!("../themes/flexoki.json")),
    ("gruvbox.json", include_str!("../themes/gruvbox.json")),
    ("harper.json", include_str!("../themes/harper.json")),
    ("hybrid.json", include_str!("../themes/hybrid.json")),
    ("jellybeans.json", include_str!("../themes/jellybeans.json")),
    ("kibble.json", include_str!("../themes/kibble.json")),
    (
        "macos-classic.json",
        include_str!("../themes/macos-classic.json"),
    ),
    ("matrix.json", include_str!("../themes/matrix.json")),
    (
        "mellifluous.json",
        include_str!("../themes/mellifluous.json"),
    ),
    ("molokai.json", include_str!("../themes/molokai.json")),
    ("solarized.json", include_str!("../themes/solarized.json")),
    ("spaceduck.json", include_str!("../themes/spaceduck.json")),
    ("tokyonight.json", include_str!("../themes/tokyonight.json")),
    ("twilight.json", include_str!("../themes/twilight.json")),
];

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct ThemePreference {
    theme_name: String,
}

impl Default for ThemePreference {
    fn default() -> Self {
        Self {
            theme_name: DEFAULT_THEME_NAME.to_owned(),
        }
    }
}

impl ThemePreference {
    pub fn load(store: &Store) -> Result<Self, StoreError> {
        let values = store.load_preferences()?;
        Ok(Self {
            theme_name: values
                .get(THEME_PREFERENCE_KEY)
                .cloned()
                .unwrap_or_else(|| DEFAULT_THEME_NAME.to_owned()),
        })
    }

    pub fn theme_name(&self) -> &str {
        &self.theme_name
    }

    pub fn is_default(&self) -> bool {
        self.theme_name == DEFAULT_THEME_NAME
    }

    pub fn validate(&mut self, cx: &App) {
        if !ThemeRegistry::global(cx)
            .themes()
            .contains_key(self.theme_name.as_str())
        {
            self.theme_name = DEFAULT_THEME_NAME.to_owned();
        }
    }

    pub fn apply(&self, cx: &mut App) {
        apply_theme(&self.theme_name, cx);
    }

    pub fn select(
        &mut self,
        theme_name: &str,
        store: &Store,
        cx: &mut App,
    ) -> Result<(), StoreError> {
        if !ThemeRegistry::global(cx).themes().contains_key(theme_name) {
            return Ok(());
        }

        self.persist(theme_name, store)?;
        self.apply(cx);
        Ok(())
    }

    fn persist(&mut self, theme_name: &str, store: &Store) -> Result<(), StoreError> {
        let persisted = (theme_name != DEFAULT_THEME_NAME).then_some(theme_name);
        store.set_preference(THEME_PREFERENCE_KEY, persisted)?;
        self.theme_name = theme_name.to_owned();
        Ok(())
    }
}

pub fn install_bundled_themes(cx: &mut App) -> Result<()> {
    load_bundled_themes(ThemeRegistry::global_mut(cx))
}

fn load_bundled_themes(registry: &mut ThemeRegistry) -> Result<()> {
    for (name, content) in BUNDLED_THEMES {
        registry
            .load_themes_from_str(content)
            .with_context(|| format!("failed to load bundled theme set {name}"))?;
    }
    Ok(())
}

pub fn available_theme_names(cx: &App) -> Vec<String> {
    ThemeRegistry::global(cx)
        .sorted_themes()
        .into_iter()
        .map(|theme| theme.name.to_string())
        .collect()
}

fn apply_theme(theme_name: &str, cx: &mut App) {
    let Some(config) = ThemeRegistry::global(cx).themes().get(theme_name).cloned() else {
        return;
    };

    cx.update_global::<Theme, _>(|theme, _| theme.apply_config(&config));
    cx.refresh_windows();
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum ThemeRequest {
    ListThemes,
    GetTheme,
    SetTheme { name: String },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ThemeReport {
    pub selected: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available: Option<Vec<String>>,
}

impl ThemeRequest {
    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
        // Register the exact bundled definitions without starting AppKit's GUI lifecycle.
        let mut registry = ThemeRegistry::default();
        load_bundled_themes(&mut registry)?;
        let contains = |name: &str| {
            BUILTIN_THEME_NAMES.contains(&name) || registry.themes().contains_key(name)
        };
        let mut preference = ThemePreference::load(store)?;
        if !contains(preference.theme_name()) {
            preference = ThemePreference::default();
        }
        let available = match self {
            Self::ListThemes => {
                let mut names = BUILTIN_THEME_NAMES
                    .iter()
                    .copied()
                    .chain(registry.themes().keys().map(|name| name.as_ref()))
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                names.sort_unstable();
                names.dedup();
                Some(names)
            }
            Self::GetTheme => None,
            Self::SetTheme { name } => {
                if !contains(&name) {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "unknown theme; see sp theme list for registered names",
                    ));
                }
                preference.persist(&name, store)?;
                None
            }
        };
        Ok(DocumentResponse::new(DocumentResult::Theme {
            theme: ThemeReport {
                selected: preference.theme_name,
                available,
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_should_use_default_light_theme() {
        assert_eq!(ThemePreference::default().theme_name(), DEFAULT_THEME_NAME);
    }
}
