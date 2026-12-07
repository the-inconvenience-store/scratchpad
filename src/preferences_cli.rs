use gpui::WeakEntity;
use serde::{Deserialize, Serialize};

use crate::{
    app::Scratchpad,
    editor_preferences::{EditorPreferenceId, EditorPreferences},
    settings::{EDITOR_SETTINGS, EditorControl, EditorSettingDefinition},
    store::{Store, StoreError},
    workspace::{DocumentResponse, DocumentResult},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum PreferenceRequest {
    ListPreferences,
    GetPreference { name: String },
    SetPreference { name: String, value: String },
    ResetPreference { name: String },
}

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(untagged)]
enum PreferenceValue {
    Toggle(bool),
    Choice(usize),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PreferenceReport {
    name: String,
    description: String,
    value: PreferenceValue,
    default: PreferenceValue,
    #[serde(skip_serializing_if = "Option::is_none")]
    choices: Option<Vec<usize>>,
    restart_required: bool,
}

impl PreferenceReport {
    fn new(
        definition: &EditorSettingDefinition,
        current: &EditorPreferences,
        defaults: &EditorPreferences,
    ) -> Self {
        let id = definition.id;
        let read = |preferences: &EditorPreferences| match definition.control {
            EditorControl::Toggle => {
                PreferenceValue::Toggle(preferences.bool_value(id).unwrap_or_default())
            }
            EditorControl::Choice(_) => {
                PreferenceValue::Choice(preferences.usize_value(id).unwrap_or_default())
            }
        };
        Self {
            name: definition.cli_name.to_owned(),
            description: definition.description.to_owned(),
            value: read(current),
            default: read(defaults),
            choices: match definition.control {
                EditorControl::Choice(values) => Some(values.to_vec()),
                EditorControl::Toggle => None,
            },
            restart_required: definition.restart_required,
        }
    }
}

enum PreferenceOperation {
    List,
    Get(&'static EditorSettingDefinition),
    Change(&'static EditorSettingDefinition, Option<PreferenceValue>),
}

impl PreferenceRequest {
    fn operation(&self) -> Result<PreferenceOperation, String> {
        let (name, change) = match self {
            Self::ListPreferences => return Ok(PreferenceOperation::List),
            Self::GetPreference { name } => (name, None),
            Self::ResetPreference { name } => (name, Some(None)),
            Self::SetPreference { name, value } => (name, Some(Some(value.as_str()))),
        };
        let definition = EDITOR_SETTINGS
            .iter()
            .find(|definition| definition.cli_name == name)
            .ok_or_else(|| "unknown preference; see sp prefs list".to_owned())?;
        let Some(input) = change else {
            return Ok(PreferenceOperation::Get(definition));
        };
        let value = match (definition.control, input) {
            (_, None) => None,
            (EditorControl::Toggle, Some("true")) => Some(PreferenceValue::Toggle(true)),
            (EditorControl::Toggle, Some("false")) => Some(PreferenceValue::Toggle(false)),
            (EditorControl::Toggle, Some(_)) => {
                return Err(format!("{name} expects true or false"));
            }
            (EditorControl::Choice(choices), Some(input)) => Some(
                input
                    .parse::<usize>()
                    .ok()
                    .filter(|value| choices.contains(value))
                    .map(PreferenceValue::Choice)
                    .ok_or_else(|| format!("{name} must be one of {choices:?}"))?,
            ),
        };
        Ok(PreferenceOperation::Change(definition, value))
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        self.operation().map(|_| ())
    }

    pub(crate) fn execute_stored(self, store: &Store) -> Result<DocumentResponse, StoreError> {
        self.execute(&EditorPreferences::load(store)?, |id, next| {
            next.persist(store, id)
        })
    }

    pub(crate) fn execute(
        self,
        current: &EditorPreferences,
        save: impl FnOnce(EditorPreferenceId, EditorPreferences) -> Result<(), StoreError>,
    ) -> Result<DocumentResponse, StoreError> {
        let operation = match self.operation() {
            Ok(operation) => operation,
            Err(message) => return Ok(DocumentResponse::error("invalid_input", message)),
        };
        let defaults = EditorPreferences::default();
        let preference = match operation {
            PreferenceOperation::List => {
                let preferences = EDITOR_SETTINGS
                    .iter()
                    .map(|definition| PreferenceReport::new(definition, current, &defaults))
                    .collect();
                return Ok(DocumentResponse::new(DocumentResult::Preferences {
                    preferences,
                }));
            }
            PreferenceOperation::Get(definition) => {
                PreferenceReport::new(definition, current, &defaults)
            }
            PreferenceOperation::Change(definition, value) => {
                let mut next = current.clone();
                let id = definition.id;
                match value {
                    None => next.reset(id),
                    Some(PreferenceValue::Toggle(value)) => next.set_bool(id, value),
                    Some(PreferenceValue::Choice(value)) => next.set_usize(id, value),
                }
                let preference = PreferenceReport::new(definition, &next, &defaults);
                save(id, next)?;
                preference
            }
        };
        Ok(DocumentResponse::new(DocumentResult::Preference {
            preference,
        }))
    }
}

pub(crate) fn dispatch_preference(
    command: PreferenceRequest,
    app: &WeakEntity<Scratchpad>,
    cx: &mut gpui::AsyncWindowContext,
) -> DocumentResponse {
    match app.update_in(cx, |this, window, cx| {
        this.settings.update(cx, |settings, cx| {
            settings.execute_preference(command, window, cx)
        })
    }) {
        Ok(Ok(response)) => response,
        Ok(Err(error)) => DocumentResponse::error("workspace_error", format!("{error:#}")),
        Err(_) => DocumentResponse::error(
            "busy",
            "reopen the Scratchpad window or quit to manage preferences headlessly",
        ),
    }
}
