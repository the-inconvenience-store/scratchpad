use gpui::WeakEntity;
use serde::{Deserialize, Serialize};

use crate::{
    app::Scratchpad,
    keybinds::{
        self, BINDING_DEFINITIONS, BindingDefinition, BindingId, KeybindingConfig, KeybindingError,
    },
    store::Store,
    workspace::{DocumentResponse, DocumentResult},
};

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum KeybindingRequest {
    ListKeybindings,
    GetKeybinding { action: String },
    SetKeybinding { action: String, binding: String },
    ResetKeybinding { action: String },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct KeybindingReport {
    action: String,
    title: String,
    binding: String,
    default: String,
    display: String,
    category: String,
}

impl KeybindingReport {
    fn new(definition: &BindingDefinition, config: &KeybindingConfig) -> Self {
        let id = definition.id;
        let binding = config.binding(id);
        Self {
            action: id.storage_key().replace('_', "-"),
            title: definition.title.to_owned(),
            binding: binding.to_owned(),
            default: keybinds::default_binding(id).to_owned(),
            display: keybinds::display_binding(binding),
            category: definition.category.to_owned(),
        }
    }
}

enum Operation<'a> {
    List,
    Get(&'static BindingDefinition),
    Change(&'static BindingDefinition, &'a str),
}

impl KeybindingRequest {
    fn operation(&self) -> Result<Operation<'_>, KeybindingError> {
        let action = match self {
            Self::ListKeybindings => return Ok(Operation::List),
            Self::GetKeybinding { action }
            | Self::SetKeybinding { action, .. }
            | Self::ResetKeybinding { action } => action,
        };
        let definition = BINDING_DEFINITIONS
            .iter()
            .find(|entry| {
                entry
                    .id
                    .storage_key()
                    .bytes()
                    .map(|byte| if byte == b'_' { b'-' } else { byte })
                    .eq(action.bytes())
            })
            .ok_or_else(|| {
                KeybindingError::Invalid("unknown action; see sp keybind list".to_owned())
            })?;
        match self {
            Self::GetKeybinding { .. } => Ok(Operation::Get(definition)),
            Self::SetKeybinding { binding, .. } => {
                let binding = binding.trim();
                keybinds::validate_binding_for(definition.id, binding)?;
                Ok(Operation::Change(definition, binding))
            }
            Self::ResetKeybinding { .. } => Ok(Operation::Change(
                definition,
                keybinds::default_binding(definition.id),
            )),
            Self::ListKeybindings => Ok(Operation::List),
        }
    }

    pub(crate) fn validate(&self) -> Result<(), KeybindingError> {
        self.operation().map(|_| ())
    }

    pub(crate) fn execute_stored(self, store: &Store) -> DocumentResponse {
        let mut config = match KeybindingConfig::load(store) {
            Ok(config) => config,
            Err(error) => return binding_error(KeybindingError::Store(error)),
        };
        self.execute(&mut config, |config, id, binding| {
            keybinds::persist_binding(store, config, id, binding).map(|_| ())
        })
    }

    pub(crate) fn execute(
        self,
        config: &mut KeybindingConfig,
        change: impl FnOnce(&mut KeybindingConfig, BindingId, &str) -> Result<(), KeybindingError>,
    ) -> DocumentResponse {
        let definition = match self.operation() {
            Err(error) => return binding_error(error),
            Ok(Operation::List) => {
                let keybindings = BINDING_DEFINITIONS
                    .iter()
                    .map(|definition| KeybindingReport::new(definition, config))
                    .collect();
                return DocumentResponse::new(DocumentResult::Keybindings { keybindings });
            }
            Ok(Operation::Get(definition)) => definition,
            Ok(Operation::Change(definition, binding)) => {
                if let Err(error) = change(config, definition.id, binding) {
                    return binding_error(error);
                }
                definition
            }
        };
        DocumentResponse::new(DocumentResult::Keybinding {
            keybinding: KeybindingReport::new(definition, config),
        })
    }
}

pub(crate) fn binding_error(error: KeybindingError) -> DocumentResponse {
    match error {
        KeybindingError::Conflict(id) => DocumentResponse::error(
            "conflict",
            format!(
                "{error} Inspect it with sp keybind get {}.",
                id.storage_key().replace('_', "-")
            ),
        ),
        KeybindingError::Invalid(_) => DocumentResponse::error("invalid_input", error.to_string()),
        KeybindingError::Store(error) => {
            DocumentResponse::error("workspace_error", error.to_string())
        }
    }
}

pub(crate) fn dispatch_keybinding(
    command: KeybindingRequest,
    app: &WeakEntity<Scratchpad>,
    cx: &mut gpui::AsyncWindowContext,
) -> DocumentResponse {
    app.update_in(cx, |this, _, cx| {
        this.settings
            .update(cx, |settings, cx| settings.execute_keybinding(command, cx))
    })
    .unwrap_or_else(|_| {
        DocumentResponse::error(
            "busy",
            "reopen the Scratchpad window or quit to manage keybindings headlessly",
        )
    })
}
