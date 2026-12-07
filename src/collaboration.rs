use std::{
    fmt::Write as _,
    time::{Duration, Instant},
};

use chrono::{DateTime, Utc};
use gpui::{
    AsyncWindowContext, Context, InteractiveElement as _, IntoElement as _, ParentElement as _,
    Styled as _, Task, WeakEntity, Window, div,
};
use gpui_component::{ActiveTheme as _, Sizable as _, button::Button, h_flex, v_flex};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    app::Scratchpad,
    store::Store,
    whiteboard_cli::{WhiteboardRequest, valid_region},
    whiteboard_watch::JournalSession,
    whiteboard_watch::WatchRequest,
    workspace::{DocumentResponse, DocumentResult, parse_id},
};

pub(crate) mod assignments;
mod edits;
pub(crate) use edits::EditPermission;
mod suggestions;
pub(crate) use suggestions::SuggestionReceipt;

const MAX_SESSIONS: usize = 8;
const PENDING_LIFETIME: Duration = Duration::from_secs(120);

#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum SessionMode {
    Observe,
    Suggest,
    Edit,
}

impl SessionMode {
    pub(crate) fn parse(value: &str) -> Option<Self> {
        match value {
            "observe" => Some(Self::Observe),
            "suggest" => Some(Self::Suggest),
            "edit" => Some(Self::Edit),
            _ => None,
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::Observe => "Observe",
            Self::Suggest => "Suggest",
            Self::Edit => "Edit",
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Region(pub(crate) [f32; 4]);

impl Region {
    pub(crate) fn contains(self, bounds: [f32; 4]) -> bool {
        let [x, y, width, height] = bounds;
        self.contains_edges((x, y, x + width, y + height))
    }

    pub(crate) fn contains_edges(self, (left, top, right, bottom): (f32, f32, f32, f32)) -> bool {
        let [x, y, width, height] = self.0;
        left >= x
            && top >= y
            && right <= x + width
            && bottom <= y + height
            && right >= left
            && bottom >= top
    }
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum SessionRequest {
    RequestWhiteboardSession {
        document: String,
        board: String,
        bounds: [f32; 4],
        mode: SessionMode,
        minutes: u32,
        agent: String,
        #[serde(default)]
        edit: Option<EditPermission>,
    },
    StatusWhiteboardSession {
        token: String,
    },
    AuthorizedWhiteboardRead {
        token: String,
        read: ScopedRead,
    },
    SubmitWhiteboardSuggestion {
        token: String,
        title: String,
        request: crate::whiteboard_apply::ApplyRequest,
    },
    ApplyWhiteboardEdit {
        token: String,
        epoch: u64,
        request: crate::whiteboard_apply::ApplyRequest,
    },
    WhiteboardAssignment {
        token: String,
        assignment: String,
        reply: Option<assignments::AssignmentReply>,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum ScopedRead {
    Inspect(WhiteboardRequest),
    Watch(WatchRequest),
}

impl ScopedRead {
    fn target(&self) -> Option<(&str, &str, Option<[f32; 4]>)> {
        match self {
            Self::Inspect(request) => request.scope_target(),
            Self::Watch(WatchRequest::WhiteboardWatchPoll {
                document, board, ..
            }) => Some((document, board, None)),
        }
    }

    fn execute(self, store: &Store, permit: &Permit) -> anyhow::Result<DocumentResponse> {
        match self {
            Self::Inspect(request) => request.execute_scoped(store, Some(permit.region)),
            Self::Watch(request) => request
                .execute_scoped(
                    store,
                    Some((permit.region, &permit.baseline, &permit.session)),
                )
                .map_err(Into::into),
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum State {
    Pending,
    Active,
    Paused,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct SessionReport {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    token: Option<String>,
    state: State,
    agent: String,
    document: String,
    board: String,
    bounds: [f32; 4],
    mode: SessionMode,
    expires_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    edit: Option<EditPermission>,
}

struct Grant {
    serial: u64,
    token: String,
    agent: String,
    document_title: String,
    document: i64,
    board: i64,
    board_row: i64,
    region: Region,
    mode: SessionMode,
    minutes: u32,
    state: State,
    expires: DateTime<Utc>,
    deadline: Instant,
    expiration: Task<()>,
    epoch: u64,
    baseline: String,
    suggestions: Vec<suggestions::Suggestion>,
    edit: Option<EditPermission>,
}

impl Grant {
    fn journal_session(&self) -> JournalSession {
        let digest = Sha256::digest(self.token.as_bytes());
        JournalSession {
            id: format!(
                "session_{:032x}",
                u128::from_be_bytes(std::array::from_fn(|index| digest[index]))
            ),
            author: self.agent.clone(),
        }
    }

    fn authorize_active(&self) -> Result<(), AccessError> {
        match self.state {
            State::Pending => Err(AccessError::Pending),
            State::Paused => Err(AccessError::Paused),
            State::Active => Ok(()),
        }
    }

    fn response(&self, include_token: bool) -> DocumentResponse {
        DocumentResponse::new(DocumentResult::Session {
            session: SessionReport {
                id: self.journal_session().id,
                token: include_token.then(|| self.token.clone()),
                state: self.state,
                agent: self.agent.clone(),
                document: format!("doc_{}", self.document),
                board: format!("blk_{}", self.board),
                bounds: self.region.0,
                mode: self.mode,
                expires_at: self.expires.to_rfc3339(),
                edit: self.edit.clone(),
            },
        })
    }
}

#[derive(Default)]
pub(crate) struct Collaboration {
    grants: Vec<Grant>,
    next_serial: u64,
    error: Option<String>,
    draft: Option<assignments::Draft>,
}

struct Permit {
    serial: u64,
    epoch: u64,
    board_row: i64,
    region: Region,
    baseline: String,
    session: String,
}

#[derive(Clone, Copy)]
enum AccessError {
    Invalid,
    Pending,
    Paused,
    Scope,
    Reset,
}

impl AccessError {
    fn response(self) -> DocumentResponse {
        let (code, message) = match self {
            Self::Invalid => (
                "session_invalid",
                "the collaboration session is missing, expired, or ended",
            ),
            Self::Pending => (
                "session_pending",
                "wait for the human to approve this session in Scratchpad",
            ),
            Self::Paused => (
                "session_paused",
                "wait for the human to resume this session in Scratchpad",
            ),
            Self::Scope => (
                "scope_denied",
                "the requested Whiteboard or region is outside this session",
            ),
            Self::Reset => (
                "session_reset_required",
                "restart the watch without --since for a new baseline",
            ),
        };
        DocumentResponse::error(code, message)
    }
}

pub(crate) async fn dispatch_session_request(
    command: SessionRequest,
    view: &WeakEntity<Scratchpad>,
    cx: &mut AsyncWindowContext,
) -> DocumentResponse {
    let unavailable = || {
        DocumentResponse::error(
            "session_unavailable",
            "collaboration requires a running Scratchpad window",
        )
    };
    let failed =
        |error: anyhow::Error| DocumentResponse::error("workspace_error", format!("{error:#}"));
    match command {
        SessionRequest::AuthorizedWhiteboardRead { token, read } => {
            let (permit, store, pending_before) = match view.update(cx, |this, cx| {
                this.collaboration.permit(&token, &read).map(|permit| {
                    let pending = this.defer_whiteboard_digest(permit.board_row, cx);
                    (permit, this.store.clone(), pending)
                })
            }) {
                Ok(Ok(authorized)) => authorized,
                Ok(Err(error)) => return error.response(),
                Err(_) => return unavailable(),
            };
            if let ScopedRead::Inspect(inspection) = &read {
                match view.update_in(cx, |this, window, cx| {
                    this.settle_content_read(|active| inspection.reads_document(active), window, cx)
                }) {
                    Ok(Some(error)) => return error,
                    Ok(None) => {}
                    Err(_) => return unavailable(),
                }
            }
            let (permit, result) = cx
                .background_executor()
                .spawn(async move {
                    let result = read.execute(&store, &permit);
                    (permit, result)
                })
                .await;
            match view.update(cx, |this, cx| {
                this.collaboration
                    .revalidate(&permit)
                    .map(|()| this.defer_whiteboard_digest(permit.board_row, cx))
            }) {
                Ok(Ok(defer)) => {
                    let mut response = result.unwrap_or_else(failed);
                    if let DocumentResult::Watch { watch } = &mut response.result {
                        watch.defer_digest = pending_before || defer;
                        watch.session_epoch = Some(permit.epoch);
                    }
                    if let DocumentResult::Whiteboard { whiteboard } = &mut response.result {
                        whiteboard.session_epoch = Some(permit.epoch);
                    }
                    response
                }
                Ok(Err(error)) => error.response(),
                Err(_) => unavailable(),
            }
        }
        SessionRequest::SubmitWhiteboardSuggestion {
            token,
            title,
            request,
        } => view
            .update_in(cx, |this, window, cx| {
                this.submit_whiteboard_suggestion(&token, &title, request, window, cx)
            })
            .unwrap_or_else(|_| unavailable()),
        SessionRequest::ApplyWhiteboardEdit {
            token,
            epoch,
            request,
        } => edits::dispatch(&token, epoch, request, view, cx).await,
        SessionRequest::WhiteboardAssignment {
            token,
            assignment,
            reply,
        } => view
            .update(cx, |this, cx| {
                this.execute_assignment(&token, &assignment, reply, cx)
            })
            .map_or_else(|_| unavailable(), |result| result.unwrap_or_else(failed)),
        command => match view.update(cx, |this, cx| this.session_control(command, cx)) {
            Ok(result) => result.unwrap_or_else(failed),
            Err(_) => unavailable(),
        },
    }
}

impl Collaboration {
    pub(crate) fn retire_board(&mut self, row: i64) {
        self.grants.retain(|grant| grant.board_row != row);
    }

    fn grant(&self, token: &str) -> Option<&Grant> {
        (token.len() == 64).then_some(())?;
        let now = Instant::now();
        self.grants
            .iter()
            .find(|grant| grant.token == token && now < grant.deadline)
    }

    fn permit(&self, token: &str, read: &ScopedRead) -> Result<Permit, AccessError> {
        let grant = self.grant(token).ok_or(AccessError::Invalid)?;
        grant.authorize_active()?;
        let in_scope = read.target().is_some_and(|(document, board, bounds)| {
            parse_id(document, "doc_") == Some(grant.document)
                && parse_id(board, "blk_") == Some(grant.board)
                && bounds.is_none_or(|bounds| valid_region(bounds) && grant.region.contains(bounds))
        });
        if !in_scope {
            return Err(AccessError::Scope);
        }
        Ok(Permit {
            serial: grant.serial,
            epoch: grant.epoch,
            board_row: grant.board_row,
            region: grant.region,
            baseline: grant.baseline.clone(),
            session: grant.journal_session().id,
        })
    }

    fn revalidate(&self, permit: &Permit) -> Result<(), AccessError> {
        let now = Instant::now();
        let grant = self
            .grants
            .iter()
            .find(|grant| grant.serial == permit.serial && now < grant.deadline)
            .ok_or(AccessError::Invalid)?;
        if grant.state == State::Paused {
            return Err(AccessError::Paused);
        }
        if grant.state != State::Active || grant.epoch != permit.epoch {
            return Err(AccessError::Reset);
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Control {
    Approve,
    Pause,
    Resume,
    End,
}

impl Scratchpad {
    fn session_control(
        &mut self,
        request: SessionRequest,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<DocumentResponse> {
        let SessionRequest::RequestWhiteboardSession {
            document,
            board,
            bounds,
            mode,
            minutes,
            agent,
            mut edit,
        } = request
        else {
            return Ok(match request {
                SessionRequest::StatusWhiteboardSession { token } => {
                    self.collaboration.grant(&token).map_or_else(
                        || AccessError::Invalid.response(),
                        |grant| grant.response(false),
                    )
                }
                _ => DocumentResponse::error(
                    "unsupported_request",
                    "scoped reads must pass through the workspace owner",
                ),
            });
        };
        let (Some(document), Some(board)) = (parse_id(&document, "doc_"), parse_id(&board, "blk_"))
        else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a document ID and Whiteboard Block ID",
            ));
        };
        let agent = agent.trim();
        if !valid_region(bounds)
            || !(1..=120).contains(&minutes)
            || agent.is_empty()
            || agent.len() > 128
            || agent.chars().any(char::is_control)
        {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide finite positive bounds, 1–120 minutes, and an agent label up to 128 bytes",
            ));
        }
        if match (mode, &mut edit) {
            (SessionMode::Edit, Some(permission)) => !permission.validate(Region(bounds)),
            (SessionMode::Edit, None) | (_, Some(_)) => true,
            (_, None) => false,
        } {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "Edit requires --write-bounds inside the read bounds and 1–8 unique --allow-text element IDs",
            ));
        }
        let Some(document_model) = self
            .documents
            .iter()
            .find(|item| item.public_id == document)
        else {
            return Ok(DocumentResponse::error("not_found", "document not found"));
        };
        let Ok(board_state) = self.store.read_whiteboard_changes(document, board, None)? else {
            return Ok(DocumentResponse::error(
                "not_found",
                "Whiteboard not found in this document",
            ));
        };
        let now = Instant::now();
        self.collaboration
            .grants
            .retain(|grant| grant.deadline > now);
        if self.collaboration.grants.len() == MAX_SESSIONS {
            return Ok(DocumentResponse::error(
                "busy",
                "end a collaboration session before requesting another",
            ));
        }
        let mut entropy = [0u8; 32];
        getrandom::fill(&mut entropy).map_err(|error| {
            anyhow::anyhow!("could not generate a collaboration credential: {error}")
        })?;
        let mut token = String::with_capacity(64);
        for byte in entropy {
            write!(&mut token, "{byte:02x}")?;
        }
        self.collaboration.next_serial += 1;
        let expires = Utc::now() + PENDING_LIFETIME;
        let grant = Grant {
            serial: self.collaboration.next_serial,
            token,
            agent: agent.to_owned(),
            document_title: document_model.title.clone(),
            document,
            board,
            board_row: board_state.board_row,
            region: Region(bounds),
            mode,
            minutes,
            state: State::Pending,
            expires,
            deadline: now + PENDING_LIFETIME,
            epoch: 0,
            baseline: String::new(),
            suggestions: Vec::new(),
            edit,
            expiration: Self::schedule_session_expiry(PENDING_LIFETIME, cx),
        };
        let response = grant.response(true);
        self.collaboration.grants.push(grant);
        cx.notify();
        Ok(response)
    }

    fn schedule_session_expiry(duration: Duration, cx: &mut Context<Self>) -> Task<()> {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            let _ = this.update(cx, |this, cx| {
                let now = Instant::now();
                this.collaboration
                    .grants
                    .retain(|grant| grant.deadline > now);
                cx.notify();
            });
        })
    }

    fn control_session(
        &mut self,
        serial: u64,
        control: Control,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> anyhow::Result<()> {
        let now = Instant::now();
        let Some(index) = self
            .collaboration
            .grants
            .iter()
            .position(|grant| grant.serial == serial && now < grant.deadline)
        else {
            return Ok(());
        };
        let document = self.collaboration.grants[index].document;
        let state = self.collaboration.grants[index].state;
        if matches!(
            (control, state),
            (Control::Approve, State::Pending) | (Control::Resume, State::Paused)
        ) && let Some(response) =
            self.settle_content_read(|active| active == document, window, cx)
            && let DocumentResult::Error(failure) = response.result
        {
            return Err(failure.error.into());
        }
        let pending = &self.collaboration.grants[index];
        if matches!((control, state), (Control::Approve, State::Pending))
            && let Some(edit) = &pending.edit
        {
            let font = self.suggestion_font(pending.board_row, cx);
            let valid = self
                .store
                .get_whiteboard(pending.document, pending.board)?
                .is_some_and(|board| {
                    edit.text_elements.iter().all(|id| {
                        crate::whiteboard_apply::text_replacement_fits(
                            &board.scene,
                            id,
                            Region(edit.bounds),
                            &font,
                        )
                    })
                });
            anyhow::ensure!(
                valid,
                "Edit permission requires existing, unstyled text without connectors inside the approved write region."
            );
        }
        let grant = &mut self.collaboration.grants[index];
        match (control, grant.state) {
            (Control::End, _) => {
                self.collaboration.grants.remove(index);
            }
            (Control::Pause, State::Active) => {
                grant.state = State::Paused;
                grant.epoch += 1;
            }
            (Control::Approve, State::Pending) | (Control::Resume, State::Paused) => {
                let Ok(baseline) =
                    self.store
                        .read_whiteboard_changes(grant.document, grant.board, None)?
                else {
                    self.collaboration.grants.remove(index);
                    return Ok(());
                };
                grant.baseline = baseline.cursor;
                grant.state = State::Active;
                grant.epoch += 1;
                if matches!(control, Control::Approve) {
                    let time = Duration::from_secs(u64::from(grant.minutes) * 60);
                    grant.expires = Utc::now() + time;
                    grant.deadline = now + time;
                    grant.expiration = Self::schedule_session_expiry(time, cx);
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn render_collaboration(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        if self.collaboration.grants.is_empty() && self.collaboration.error.is_none() {
            return None;
        }
        let mut panel = v_flex().px_3().py_1().gap_1().bg(cx.theme().muted);
        let now = Instant::now();
        for grant in self
            .collaboration
            .grants
            .iter()
            .filter(|grant| grant.deadline > now)
        {
            let serial = grant.serial;
            let button = |label: &'static str, control: Control, cx: &mut Context<Self>| {
                div()
                    .debug_selector(|| format!("session-{label}-{serial}"))
                    .child(
                        Button::new((label, serial))
                            .small()
                            .outline()
                            .label(label)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.collaboration.error = this
                                    .control_session(serial, control, window, cx)
                                    .err()
                                    .map(|error| error.to_string());
                                cx.notify();
                            })),
                    )
            };
            let [x, y, w, h] = grant.region.0;
            let (status, action, control, end) = match grant.state {
                State::Pending => ("Request", "Approve", Control::Approve, "Deny"),
                State::Active => ("Active", "Pause", Control::Pause, "End"),
                State::Paused => ("Paused", "Resume", Control::Resume, "End"),
            };
            let expiry = if grant.state == State::Pending {
                format!("{} min after approval", grant.minutes)
            } else {
                format!(
                    "until {}",
                    grant
                        .expires
                        .with_timezone(&chrono::Local)
                        .format("%H:%M:%S %Z")
                )
            };
            panel = panel.child(
                h_flex()
                    .gap_2()
                    .justify_between()
                    .child(
                        v_flex()
                            .min_w_0()
                            .child(div().truncate().child(format!(
                                "{status} ({}): {}",
                                grant.mode.label(),
                                grant.agent,
                            )))
                            .child(
                                div()
                                    .text_xs()
                                    .truncate()
                                    .child(grant.document_title.clone()),
                            )
                            .child(div().text_xs().child(format!(
                                "blk_{} [{x}, {y}, {w}, {h}] {expiry}",
                                grant.board
                            )))
                            .children((grant.state == State::Pending).then(|| {
                                div()
                                    .text_xs()
                                    .child("The agent may send this area to its model provider.")
                            }))
                            .children(grant.edit.as_ref().map(|edit| {
                                let [x, y, w, h] = edit.bounds;
                                div().text_xs().child(format!(
                                    "Can replace text in {} within [{x}, {y}, {w}, {h}]",
                                    edit.text_elements.join(", ")
                                ))
                            })),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .child(button(action, control, cx))
                            .children(self.show_assignment_button(grant).then(|| {
                                div()
                                    .debug_selector(|| format!("session-Assign-{serial}"))
                                    .child(
                                        Button::new(("assign-whiteboard-work", serial))
                                            .small()
                                            .label("Assign")
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.collaboration.error = this
                                                    .begin_assignment(serial, window, cx)
                                                    .err()
                                                    .map(|error| error.to_string());
                                                cx.notify();
                                            })),
                                    )
                            }))
                            .child(button(end, Control::End, cx)),
                    ),
            );
            panel = panel.children(Self::render_suggestions(grant, cx));
        }
        panel = panel.children(self.assignment_form(cx));
        if let Some(error) = &self.collaboration.error {
            panel = panel.child(div().text_color(cx.theme().danger).child(error.clone()));
        }
        Some(panel.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_paused_or_replaced_epoch_cannot_deliver_an_in_flight_read() -> anyhow::Result<()> {
        let token = "a".repeat(64);
        let mut owner = Collaboration {
            grants: vec![Grant {
                serial: 1,
                token: token.clone(),
                agent: "proof".to_owned(),
                document_title: "Proof".to_owned(),
                document: 2,
                board: 3,
                region: Region([0., 0., 100., 100.]),
                board_row: 3,
                mode: SessionMode::Observe,
                minutes: 1,
                state: State::Active,
                expires: Utc::now() + Duration::from_secs(60),
                deadline: Instant::now() + Duration::from_secs(60),
                expiration: Task::ready(()),
                epoch: 1,
                baseline: "watch_3_4".to_owned(),
                suggestions: Vec::new(),
                edit: None,
            }],
            ..Default::default()
        };
        let read = |region| {
            ScopedRead::Inspect(WhiteboardRequest::WhiteboardInspectRegion {
                document: "doc_2".to_owned(),
                board: "blk_3".to_owned(),
                region,
                limit: 25,
                cursor: None,
            })
        };
        assert!(owner.permit(&token, &read([99., 99., 2., 2.])).is_err());
        let permit = owner
            .permit(&token, &read([1., 1., 2., 2.]))
            .map_err(|_| anyhow::anyhow!("expected an in-scope permit"))?;
        owner.grants[0].state = State::Paused;
        assert!(owner.revalidate(&permit).is_err());
        owner.grants[0].state = State::Active;
        owner.grants[0].epoch += 1;
        assert!(owner.revalidate(&permit).is_err());
        owner.grants[0].deadline = Instant::now();
        assert!(owner.permit(&token, &read([1., 1., 2., 2.])).is_err());
        Ok(())
    }
}
