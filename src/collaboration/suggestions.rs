use std::time::Instant;

use anyhow::Context as _;
use gpui::{
    Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Window, div, px,
};
use gpui_component::{Sizable as _, button::Button, h_flex, v_flex};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use super::{AccessError, Grant, SessionMode, State};
use crate::{
    app::Scratchpad,
    whiteboard_apply::{ApplyRequest, ScopeFence},
    workspace::{DocumentResponse, DocumentResult},
};

const MAX_SUGGESTIONS: usize = 64;
const MAX_PENDING: usize = 4;

#[derive(Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Decision {
    Pending,
    Accepted,
    Dismissed,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct SuggestionReceipt {
    suggestion: SuggestionSummary,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct SuggestionSummary {
    id: String,
    state: Decision,
    title: String,
    agent: String,
    document: String,
    board: String,
    revision: String,
    affected_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    change_id: Option<String>,
}

pub(super) struct Suggestion {
    number: usize,
    epoch: u64,
    key: String,
    fingerprint: [u8; 32],
    title: String,
    affected_count: usize,
    revision: String,
    status: SuggestionState,
    reviewing: bool,
}

enum SuggestionState {
    Pending(ApplyRequest),
    Accepted { change_id: String },
    Dismissed,
}

impl Suggestion {
    fn receipt(&self, grant: &Grant) -> DocumentResponse {
        let (state, change_id) = match &self.status {
            SuggestionState::Pending(_) => (Decision::Pending, None),
            SuggestionState::Accepted { change_id } => {
                (Decision::Accepted, Some(change_id.clone()))
            }
            SuggestionState::Dismissed => (Decision::Dismissed, None),
        };
        DocumentResponse::new(DocumentResult::Suggestion(SuggestionReceipt {
            suggestion: SuggestionSummary {
                id: format!("suggestion_{}_{}", grant.serial, self.number),
                state,
                title: self.title.clone(),
                agent: grant.agent.clone(),
                document: format!("doc_{}", grant.document),
                board: format!("blk_{}", grant.board),
                revision: self.revision.clone(),
                affected_count: self.affected_count,
                change_id,
            },
        }))
    }
}

impl Scratchpad {
    pub(super) fn submit_whiteboard_suggestion(
        &mut self,
        token: &str,
        title: &str,
        mut command: ApplyRequest,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> DocumentResponse {
        let title = title.trim();
        if title.is_empty() || title.len() > 120 || title.chars().any(char::is_control) {
            return DocumentResponse::error(
                "invalid_input",
                "provide a suggestion title of 1–120 bytes without control characters",
            );
        }
        let request = match command.prepare() {
            Ok(request) => request,
            Err(message) => return DocumentResponse::error("invalid_input", message),
        };
        let Some(grant) = self.collaboration.grant(token) else {
            return AccessError::Invalid.response();
        };
        if let Err(error) = grant.authorize_active() {
            return error.response();
        }
        if !matches!(grant.mode, SessionMode::Suggest | SessionMode::Edit)
            || request.document != grant.document
            || request.board != grant.board
        {
            return AccessError::Scope.response();
        }
        let Some(key) = request.key else {
            return DocumentResponse::error(
                "invalid_input",
                "suggestions require an idempotency key",
            );
        };
        let fingerprint = match serde_json::to_vec(&(title, &command)) {
            Ok(bytes) => Sha256::digest(bytes).into(),
            Err(error) => {
                return DocumentResponse::error(
                    "invalid_input",
                    format!("could not normalize proposal: {error}"),
                );
            }
        };
        if let Some(prior) = grant.suggestions.iter().find(|item| item.key == key) {
            if prior.fingerprint != fingerprint {
                return DocumentResponse::error(
                    "idempotency_mismatch",
                    "this key belongs to a different suggestion",
                );
            }
            if prior.epoch != grant.epoch && matches!(prior.status, SuggestionState::Pending(_)) {
                return AccessError::Reset.response();
            }
            return prior.receipt(grant);
        }
        if grant.suggestions.len() >= MAX_SUGGESTIONS
            || grant
                .suggestions
                .iter()
                .filter(|item| {
                    item.epoch == grant.epoch && matches!(item.status, SuggestionState::Pending(_))
                })
                .count()
                >= MAX_PENDING
        {
            return DocumentResponse::error(
                "busy",
                "wait for the pending suggestions to be reviewed, or start a new session after its review limit is reached",
            );
        }
        let serial = grant.serial;
        let epoch = grant.epoch;
        let number = grant.suggestions.len() + 1;
        let scope = ScopeFence {
            region: grant.region,
            deadline: grant.deadline,
            font: self.suggestion_font(grant.board_row, cx),
            text_only: false,
            attribution: None,
        };
        let digest = Sha256::digest(grant.token.as_bytes());
        let mut stamp = [0; 16];
        stamp.copy_from_slice(&digest[..16]);
        let mutation_key = format!("suggestion-{:032x}-{number}", u128::from_be_bytes(stamp));
        let Some(key) = command.key.take() else {
            return DocumentResponse::error(
                "invalid_input",
                "suggestions require an idempotency key",
            );
        };
        let preview =
            self.execute_scoped_whiteboard_apply(command.clone(), Some(scope), window, cx);
        let DocumentResult::AppliedWhiteboard(preview) = preview.result else {
            return preview;
        };
        let affected_count = preview.apply.affected.len();
        if affected_count == 0 {
            return DocumentResponse::error(
                "invalid_input",
                "this suggestion would not change the Whiteboard",
            );
        }
        command.key = Some(mutation_key);
        let revision = command.revision.clone();
        let Some(grant) = self
            .collaboration
            .grants
            .iter_mut()
            .find(|grant| grant.serial == serial)
        else {
            return AccessError::Invalid.response();
        };
        let suggestion = Suggestion {
            number,
            epoch,
            key,
            fingerprint,
            title: title.to_owned(),
            affected_count,
            revision,
            status: SuggestionState::Pending(command),
            reviewing: false,
        };
        let response = suggestion.receipt(grant);
        grant.suggestions.push(suggestion);
        cx.notify();
        response
    }

    fn review_suggestion(
        &mut self,
        serial: u64,
        number: usize,
        accept: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let (region, deadline, board_row, command, attribution) = {
            let Some(grant) = self.collaboration.grants.iter_mut().find(|grant| {
                grant.serial == serial
                    && Instant::now() < grant.deadline
                    && grant.state == State::Active
            }) else {
                return Ok(());
            };
            let Some(suggestion) = grant
                .suggestions
                .get_mut(number - 1)
                .filter(|item| item.epoch == grant.epoch)
            else {
                return Ok(());
            };
            let SuggestionState::Pending(command) = &suggestion.status else {
                return Ok(());
            };
            if !accept {
                suggestion.status = SuggestionState::Dismissed;
                return Ok(());
            }
            anyhow::ensure!(
                suggestion.reviewing,
                "open the proposal details before accepting"
            );
            (
                grant.region,
                grant.deadline,
                grant.board_row,
                command.clone(),
                grant.journal_session(),
            )
        };
        let scope = ScopeFence {
            region,
            deadline,
            font: self.suggestion_font(board_row, cx),
            attribution: Some(attribution),
            text_only: false,
        };
        let response = self.execute_scoped_whiteboard_apply(command, Some(scope), window, cx);
        match response.result {
            DocumentResult::AppliedWhiteboard(reply) => {
                let change_id = reply
                    .apply
                    .change_id
                    .context("the suggestion committed no Whiteboard change")?;
                if let Some(suggestion) = self
                    .collaboration
                    .grants
                    .iter_mut()
                    .find(|grant| grant.serial == serial)
                    .and_then(|grant| grant.suggestions.get_mut(number - 1))
                {
                    suggestion.status = SuggestionState::Accepted { change_id };
                    suggestion.revision = reply.apply.revision;
                }
                Ok(())
            }
            DocumentResult::Error(failure) => Err(failure.error.into()),
            _ => anyhow::bail!("workspace returned an unexpected suggestion result"),
        }
    }
    pub(super) fn suggestion_font(&self, row: i64, cx: &gpui::App) -> gpui_whiteboard::Font {
        self.blocks
            .iter()
            .position(|block| block.id == Some(row))
            .and_then(|index| self.whiteboards[index].as_ref())
            .map(|board| board.read(cx).text_font())
            .unwrap_or_default()
    }

    pub(super) fn render_suggestions(
        grant: &Grant,
        cx: &mut Context<Self>,
    ) -> Vec<gpui::AnyElement> {
        if grant.state != State::Active {
            return Vec::new();
        }
        grant
            .suggestions
            .iter()
            .filter(|suggestion| suggestion.epoch == grant.epoch)
            .filter_map(|suggestion| {
                let SuggestionState::Pending(command) = &suggestion.status else {
                    return None;
                };
                let serial = grant.serial;
                let number = suggestion.number;
                let control = |label: &'static str, accept: bool, cx: &mut Context<Self>| {
                    Button::new((label, (serial << 16) | number as u64))
                        .small()
                        .outline()
                        .label(label)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.collaboration.error = this
                                .review_suggestion(serial, number, accept, window, cx)
                                .err()
                                .map(|error| error.to_string());
                            cx.notify();
                        }))
                };
                let display = Button::new(("review-suggestion", (serial << 16) | number as u64))
                    .small()
                    .outline()
                    .label(if suggestion.reviewing {
                        "Hide details"
                    } else {
                        "Review"
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(item) = this
                            .collaboration
                            .grants
                            .iter_mut()
                            .find(|grant| grant.serial == serial)
                            .and_then(|grant| grant.suggestions.get_mut(number - 1))
                        {
                            item.reviewing = !item.reviewing;
                        }
                        cx.notify();
                    }));
                Some(
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .justify_between()
                                .child(
                                    v_flex()
                                        .min_w_0()
                                        .child(div().truncate().child(suggestion.title.clone()))
                                        .child(
                                            div()
                                                .text_xs()
                                                .truncate()
                                                .child(command.patch.summary()),
                                        ),
                                )
                                .child(
                                    h_flex()
                                        .gap_1()
                                        .child(display)
                                        .children(
                                            suggestion
                                                .reviewing
                                                .then(|| control("Accept", true, cx)),
                                        )
                                        .child(control("Dismiss", false, cx)),
                                ),
                        )
                        .children(suggestion.reviewing.then(|| {
                            div()
                                .id(("suggestion-details", (serial << 16) | number as u64))
                                .max_h(px(160.))
                                .overflow_y_scroll()
                                .text_xs()
                                .child(command.patch.review_details())
                        }))
                        .into_any_element(),
                )
            })
            .collect()
    }
}
