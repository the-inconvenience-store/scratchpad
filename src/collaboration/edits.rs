use std::time::{Duration, Instant};

use gpui::{AsyncWindowContext, WeakEntity};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{AccessError, Region};
use crate::{
    app::Scratchpad,
    whiteboard_apply::{ApplyRequest, GuardedApply, ScopeFence},
    workspace::DocumentResponse,
};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct EditPermission {
    pub(crate) bounds: [f32; 4],
    pub(crate) text_elements: Vec<String>,
}

impl EditPermission {
    pub(super) fn validate(&mut self, read: Region) -> bool {
        self.text_elements.sort_unstable();
        crate::whiteboard_cli::valid_region(self.bounds)
            && read.contains(self.bounds)
            && (1..=8).contains(&self.text_elements.len())
            && self.text_elements.windows(2).all(|ids| ids[0] != ids[1])
            && self.text_elements.iter().all(|id| {
                id.strip_prefix("el_")
                    .and_then(|raw| raw.parse::<u64>().ok())
                    .is_some_and(|row| format!("el_{row}") == *id)
            })
    }
}

pub(super) async fn dispatch(
    token: &str,
    command: ApplyRequest,
    view: &WeakEntity<Scratchpad>,
    cx: &mut AsyncWindowContext,
) -> DocumentResponse {
    const RETRY_WINDOW: Duration = Duration::from_millis(1600);
    const RETRY_INTERVAL: Duration = Duration::from_millis(25);
    let unavailable = || {
        DocumentResponse::error(
            "session_unavailable",
            "collaboration requires a running Scratchpad window",
        )
    };
    let mut guarded = match command.prepare() {
        Ok(prepared) => prepared,
        Err(message) => return DocumentResponse::error("invalid_input", message),
    };
    let Some(key) = guarded.key else {
        return DocumentResponse::error(
            "invalid_input",
            "automatic edits require an idempotency key",
        );
    };
    let mut hash = Sha256::new();
    hash.update(token.as_bytes());
    hash.update([0]);
    hash.update(key.as_bytes());
    let digest = hash.finalize();
    let key = format!(
        "session-edit-{:032x}",
        u128::from_be_bytes(std::array::from_fn(|index| digest[index]))
    );
    guarded.key = Some(&key);
    let stop = Instant::now() + RETRY_WINDOW;
    let mut epoch = None;
    loop {
        // Try to acquire the ordered writer without blocking the UI. Only the owner turn
        // that validates this epoch can commit and publish; no async gap after it wins.
        let attempt = view.update_in(cx, |this, window, cx| {
            let Some(grant) = this.collaboration.grant(token) else {
                return Some(AccessError::Invalid.response());
            };
            if let Err(error) = grant.authorize_active() {
                return Some(error.response());
            }
            if *epoch.get_or_insert(grant.epoch) != grant.epoch {
                return Some(DocumentResponse::error("session_reset_required","the session changed while the edit was pending; read its current state before planning another edit"));
            }
            let Some(permission) = grant.edit.as_ref() else {
                return Some(DocumentResponse::error("scope_denied","this session has no automatic text-edit grant"));
            };
            if guarded.document != grant.document
                || guarded.board != grant.board
                || !guarded.patch.is_authorized_text_replacement(&permission.text_elements)
            {
                return Some(DocumentResponse::error("scope_denied","only explicitly approved text replacements are allowed in this session"));
            }
            let request = GuardedApply {
                scope: Some(ScopeFence {
                    region: Region(permission.bounds),
                    deadline: grant.deadline,
                    font: this.suggestion_font(grant.board_row,cx),
                    attribution: Some(grant.journal_session()),
                    text_only: true,
                }),
                ..guarded
            };
            this.try_session_whiteboard_apply(request,window,cx)
        });
        match attempt {
            Ok(Some(response)) => return response,
            Err(_) => return unavailable(),
            Ok(None) if Instant::now() >= stop => {
                return DocumentResponse::error(
                    "busy",
                    "the workspace writer is busy; retry the same edit with its original key",
                );
            }
            Ok(None) => cx.background_executor().timer(RETRY_INTERVAL).await,
        }
    }
}
