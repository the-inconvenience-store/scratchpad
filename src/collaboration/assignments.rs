use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use gpui::InteractiveElement as _;
use gpui::{
    AppContext as _, Context, Entity, IntoElement as _, ParentElement as _, Styled as _, Window,
    div,
};
use gpui_component::{
    Sizable as _,
    button::Button,
    h_flex,
    input::{Input, InputState},
    v_flex,
};
use gpui_whiteboard::{BoardAnnotation, Element, Scene};
use rusqlite::{Connection, TransactionBehavior, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::{AccessError, Grant, Region, State};
use crate::{
    app::Scratchpad,
    store::StoreError,
    whiteboard_watch,
    workspace::{DocumentResponse, DocumentResult, parse_id},
};

pub(crate) const MESSAGE_LIMIT: usize = 4096;
pub(crate) const SCHEMA:&str="
    CREATE TABLE IF NOT EXISTS whiteboard_assignments (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        board_row INTEGER NOT NULL REFERENCES blocks(id) ON DELETE CASCADE,
        session TEXT NOT NULL,
        agent TEXT NOT NULL,
        element TEXT,
        bounds TEXT NOT NULL,
        approved_bounds TEXT NOT NULL,
        notice_sequence INTEGER UNIQUE,
        instructions TEXT NOT NULL,
        reply TEXT,
        reply_key TEXT
    );
    CREATE INDEX IF NOT EXISTS whiteboard_assignments_by_board ON whiteboard_assignments(board_row,id);
";

#[derive(Clone, Serialize, Deserialize, JsonSchema)]
pub(crate) struct AssignmentAnchor {
    pub(crate) bounds: [f32; 4],
    #[serde(skip_serializing_if = "Option::is_none")]
    element: Option<String>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct AssignmentNotice {
    pub(crate) id: String,
    pub(crate) anchor: AssignmentAnchor,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AssignmentRoute {
    pub(crate) session: String,
    pub(crate) notice: AssignmentNotice,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct AssignmentEvent {
    version: u32,
    #[serde(rename = "type")]
    kind: &'static str,
    cursor: String,
    document: String,
    board: String,
    assignment: AssignmentNotice,
}

impl AssignmentEvent {
    pub(crate) fn new(
        cursor: String,
        document: String,
        board: String,
        assignment: AssignmentNotice,
    ) -> Self {
        Self {
            version: crate::workspace::VERSION,
            kind: "assignment",
            cursor,
            document,
            board,
            assignment,
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct AssignmentReport {
    pub assignment: Assignment,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct Assignment {
    id: String,
    agent: String,
    anchor: AssignmentAnchor,
    instructions: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reply: Option<String>,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct AssignmentReply {
    pub(crate) body: String,
    pub(crate) key: String,
}

pub(super) struct Draft {
    serial: u64,
    anchor: AssignmentAnchor,
    instructions: Entity<InputState>,
}

fn bounds_of(element: &Element) -> [f32; 4] {
    let (l, t, r, b) = element.world_bounds();
    [l, t, r - l, b - t]
}

fn read(row: &rusqlite::Row<'_>) -> Result<Assignment, StoreError> {
    let id: i64 = row.get(0)?;
    Ok(Assignment {
        id: format!("assignment_{id}"),
        agent: row.get(1)?,
        anchor: AssignmentAnchor {
            element: row.get(2)?,
            bounds: serde_json::from_str(&row.get::<_, String>(3)?)?,
        },
        instructions: row.get(4)?,
        reply: row.get(5)?,
    })
}

pub(crate) fn for_board(
    connection: &Connection,
    board: i64,
) -> Result<Vec<BoardAnnotation>, StoreError> {
    let mut query=connection.prepare("SELECT id,agent,element,bounds,instructions,reply FROM whiteboard_assignments WHERE board_row=?1 ORDER BY id")?;
    let mut rows = query.query([board])?;
    let mut annotations = Vec::new();
    while let Some(row) = rows.next()? {
        let assignment = read(row)?;
        annotations.push(BoardAnnotation {
            id: row.get(0)?,
            bounds: assignment.anchor.bounds,
            element: assignment
                .anchor
                .element
                .as_deref()
                .and_then(|id| id.strip_prefix("el_"))
                .and_then(|id| id.parse().ok()),
            title: format!("Assignment to {}", assignment.agent),
            instructions: assignment.instructions,
            reply: assignment.reply,
        });
    }
    Ok(annotations)
}

pub(crate) fn create(
    connection: &mut Connection,
    board: i64,
    session: String,
    agent: &str,
    anchor: AssignmentAnchor,
    instructions: &str,
) -> Result<()> {
    let tx = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let count: u32 = tx.query_row(
        "SELECT count(*) FROM whiteboard_assignments WHERE board_row=?1",
        [board],
        |row| row.get(0),
    )?;
    ensure!(
        count < 128,
        "This Whiteboard has reached its assignment limit."
    );
    let bounds = serde_json::to_string(&anchor.bounds)?;
    tx.execute("INSERT INTO whiteboard_assignments(board_row,session,agent,element,bounds,approved_bounds,instructions) VALUES (?1,?2,?3,?4,?5,?5,?6)",
        params![board,session,agent,anchor.element,bounds,instructions])?;
    let id = tx.last_insert_rowid();
    let sequence = whiteboard_watch::record_assignment(
        &tx,
        board,
        AssignmentRoute {
            session,
            notice: AssignmentNotice {
                id: format!("assignment_{id}"),
                anchor,
            },
        },
    )?;
    tx.execute(
        "UPDATE whiteboard_assignments SET notice_sequence=?2 WHERE id=?1",
        params![id, sequence],
    )?;
    tx.commit()?;
    Ok(())
}
/// Recover unanswered handoffs independently of the human-edit snapshot.
pub(crate) fn pending_notices(
    connection: &Connection,
    board: i64,
    session: &str,
    after: i64,
    through: i64,
) -> Result<Vec<(i64, AssignmentNotice)>, StoreError> {
    let mut query=connection.prepare("SELECT notice_sequence,id,element,approved_bounds FROM whiteboard_assignments
        WHERE board_row=?1 AND session=?2 AND reply IS NULL AND notice_sequence>?3 AND notice_sequence<=?4 ORDER BY notice_sequence")?;
    let mut rows = query.query(params![board, session, after, through])?;
    let mut notices = Vec::new();
    while let Some(row) = rows.next()? {
        let id: i64 = row.get(1)?;
        notices.push((
            row.get(0)?,
            AssignmentNotice {
                id: format!("assignment_{id}"),
                anchor: AssignmentAnchor {
                    element: row.get(2)?,
                    bounds: serde_json::from_str(&row.get::<_, String>(3)?)?,
                },
            },
        ));
    }
    Ok(notices)
}

#[derive(Clone)]
pub(crate) struct Fallback {
    pub(crate) board: i64,
    pub(crate) id: u64,
    pub(crate) bounds: [f32; 4],
}

pub(crate) fn persist_fallbacks(
    connection: &Connection,
    document: i64,
    fallbacks: &[Fallback],
) -> Result<(), StoreError> {
    if fallbacks.is_empty() {
        return Ok(());
    }
    let mut update=connection.prepare("UPDATE whiteboard_assignments SET bounds=?4 WHERE id=?1 AND board_row=?2
        AND EXISTS(SELECT 1 FROM blocks WHERE id=?2 AND document_id=?3)
        AND NOT EXISTS(SELECT 1 FROM whiteboard_elements WHERE block_id=?2 AND 'el_'||element_id=whiteboard_assignments.element)")?;
    for fallback in fallbacks {
        update.execute(params![
            fallback.id,
            fallback.board,
            document,
            serde_json::to_string(&fallback.bounds)?
        ])?;
    }
    Ok(())
}

pub(crate) struct AssignmentTarget<'a> {
    pub(crate) board: i64,
    pub(crate) document: i64,
    pub(crate) session: &'a str,
    pub(crate) id: i64,
    pub(crate) region: Region,
}

pub(crate) fn access(
    connection: &mut Connection,
    target: AssignmentTarget<'_>,
    reply: Option<AssignmentReply>,
) -> Result<(DocumentResponse, bool), StoreError> {
    let tx = connection.transaction_with_behavior(if reply.is_some() {
        TransactionBehavior::Immediate
    } else {
        TransactionBehavior::Deferred
    })?;
    let mut query = tx.prepare(
        "SELECT a.id,a.agent,a.element,a.approved_bounds,a.instructions,a.reply,a.reply_key
        FROM whiteboard_assignments a
        JOIN blocks b ON b.id=a.board_row AND b.kind='whiteboard'
        JOIN document_identities d ON d.document_id=b.document_id
        WHERE a.id=?1 AND a.board_row=?2 AND a.session=?3 AND d.id=?4",
    )?;
    let mut rows = query.query(params![
        target.id,
        target.board,
        target.session,
        target.document
    ])?;
    let Some(row) = rows.next()? else {
        return Ok((
            DocumentResponse::error(
                "scope_denied",
                "this assignment does not belong to the approved session",
            ),
            false,
        ));
    };
    let mut assignment = read(row)?;
    if !target.region.contains(assignment.anchor.bounds) {
        return Ok((AccessError::Scope.response(), false));
    }
    let previous_key: Option<String> = row.get(6)?;
    drop(rows);
    drop(query);
    let mut changed = false;
    if let Some(reply) = reply {
        if let Some(previous) = previous_key {
            if previous != reply.key || assignment.reply.as_deref() != Some(reply.body.as_str()) {
                return Ok((
                    DocumentResponse::error("conflict", "this assignment already has a reply"),
                    false,
                ));
            }
        } else {
            tx.execute(
                "UPDATE whiteboard_assignments SET reply=?2,reply_key=?3 WHERE id=?1",
                params![target.id, reply.body, reply.key],
            )?;
            assignment.reply = Some(reply.body);
            changed = true;
        }
    }
    tx.commit()?;
    Ok((
        DocumentResponse::new(DocumentResult::Assignment(AssignmentReport { assignment })),
        changed,
    ))
}

pub(crate) fn refresh_anchors(
    connection: &Connection,
    board: i64,
    scene: &Scene,
) -> Result<(), StoreError> {
    let mut query = connection.prepare(
        "SELECT id,element FROM whiteboard_assignments WHERE board_row=?1 AND element IS NOT NULL",
    )?;
    let mut rows = query.query([board])?;
    while let Some(row) = rows.next()? {
        let reference: String = row.get(1)?;
        let Some(id) = reference
            .strip_prefix("el_")
            .and_then(|id| id.parse::<u64>().ok())
        else {
            continue;
        };
        if let Some(element) = scene.elements.iter().find(|element| element.id == id) {
            connection.execute(
                "UPDATE whiteboard_assignments SET bounds=?2 WHERE id=?1 AND bounds!=?2",
                params![
                    row.get::<_, i64>(0)?,
                    serde_json::to_string(&bounds_of(element))?
                ],
            )?;
        }
    }
    Ok(())
}

impl Scratchpad {
    fn active_assignment_board(&self) -> Option<i64> {
        let selected = self.active_whiteboard()?.entity_id();
        self.whiteboards
            .iter()
            .zip(&self.blocks)
            .find_map(|(board, block)| {
                board
                    .as_ref()
                    .filter(|board| board.entity_id() == selected)
                    .and(block.id)
            })
    }

    pub(super) fn show_assignment_button(&self, grant: &Grant) -> bool {
        grant.state == State::Active
            && self.documents.iter().any(|document| {
                document.id == self.active_document_id && document.public_id == grant.document
            })
            && self.active_assignment_board() == Some(grant.board_row)
    }

    pub(super) fn begin_assignment(
        &mut self,
        serial: u64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let grant = self
            .collaboration
            .grants
            .iter()
            .find(|grant| {
                grant.serial == serial
                    && grant.deadline > Instant::now()
                    && self.show_assignment_button(grant)
            })
            .context("Open the approved Whiteboard first.")?;
        let view = self
            .active_whiteboard()
            .context("Open the approved Whiteboard first.")?;
        let view = view.read(cx);
        let element = view.selected_annotation_element().and_then(|id| {
            view.scene()
                .elements
                .iter()
                .find(|element| element.id == id)
        });
        let anchor = if let Some(element) = element {
            let bounds = bounds_of(element);
            ensure!(
                grant.region.contains_edges(element.world_bounds()),
                "The selected element is outside this session's region."
            );
            AssignmentAnchor {
                element: Some(format!("el_{}", element.id)),
                bounds,
            }
        } else {
            AssignmentAnchor {
                element: None,
                bounds: grant.region.0,
            }
        };
        let instructions =
            cx.new(|cx| InputState::new(window, cx).default_value("Review this area."));
        self.collaboration.draft = Some(Draft {
            serial,
            anchor,
            instructions,
        });
        Ok(())
    }

    fn send_assignment(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Result<()> {
        let draft = self
            .collaboration
            .draft
            .as_ref()
            .context("No assignment to send.")?;
        let grant = self
            .collaboration
            .grants
            .iter()
            .find(|grant| {
                grant.serial == draft.serial
                    && grant.deadline > Instant::now()
                    && self.show_assignment_button(grant)
            })
            .context("This collaboration session is no longer active.")?;
        let (document, board_row, session, agent, region) = (
            grant.document,
            grant.board_row,
            grant.journal_session().id,
            grant.agent.clone(),
            grant.region,
        );
        let instructions = draft.instructions.read(cx).value().trim().to_owned();
        ensure!(
            !instructions.is_empty() && instructions.len() <= MESSAGE_LIMIT,
            "Enter an assignment of 1–4096 bytes."
        );
        let mut anchor = draft.anchor.clone();
        if let Some(response) = self.settle_content_read(|active| active == document, window, cx)
            && let DocumentResult::Error(error) = response.result
        {
            anyhow::bail!("{}", error.error.message);
        }
        if let Some(reference) = &anchor.element {
            let element_id: u64 = reference[3..].parse()?;
            let view = self
                .active_whiteboard()
                .context("Open the approved Whiteboard first.")?;
            let element = view
                .read(cx)
                .scene()
                .elements
                .iter()
                .find(|element| element.id == element_id)
                .context("The assigned element was removed.")?;
            ensure!(
                region.contains_edges(element.world_bounds()),
                "The assignment anchor is outside the approved region."
            );
            anchor.bounds = bounds_of(element);
        }
        self.store
            .create_assignment(board_row, session, &agent, anchor, &instructions)?;
        self.collaboration.draft = None;
        self.refresh_assignment_markers(board_row, cx);
        Ok(())
    }

    pub(super) fn assignment_form(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let draft = self.collaboration.draft.as_ref()?;
        let grant = self
            .collaboration
            .grants
            .iter()
            .find(|grant| grant.serial == draft.serial && self.show_assignment_button(grant))?;
        Some(
            v_flex()
                .gap_1()
                .child(div().text_sm().child(format!(
                    "Assign {} to {}",
                    draft.anchor.element.as_deref().unwrap_or("this region"),
                    grant.agent
                )))
                .child(Input::new(&draft.instructions))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            div()
                                .debug_selector(|| "send-whiteboard-assignment".to_owned())
                                .child(
                                    Button::new("send-whiteboard-assignment")
                                        .small()
                                        .label("Send assignment")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.collaboration.error = this
                                                .send_assignment(window, cx)
                                                .err()
                                                .map(|error| error.to_string());
                                            cx.notify();
                                        })),
                                ),
                        )
                        .child(
                            Button::new("cancel-whiteboard-assignment")
                                .small()
                                .label("Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.collaboration.draft = None;
                                    cx.notify();
                                })),
                        ),
                )
                .into_any_element(),
        )
    }

    pub(super) fn execute_assignment(
        &mut self,
        token: &str,
        id: &str,
        reply: Option<AssignmentReply>,
        cx: &mut Context<Self>,
    ) -> Result<DocumentResponse> {
        let Some(grant) = self.collaboration.grant(token) else {
            return Ok(AccessError::Invalid.response());
        };
        if let Err(error) = grant.authorize_active() {
            return Ok(error.response());
        }
        let Some(id) = parse_id(id, "assignment_") else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "use an assignment ID from the scoped watch",
            ));
        };
        if reply.as_ref().is_some_and(|reply| {
            reply.body.trim().is_empty()
                || reply.body.len() > MESSAGE_LIMIT
                || reply.key.trim().is_empty()
                || reply.key.len() > 128
        }) {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a reply of 1–4096 bytes and a key of 1–128 bytes",
            ));
        }
        let board = grant.board_row;
        let (response, changed) = match self.store.access_assignment(
            AssignmentTarget {
                board,
                document: grant.document,
                session: &grant.journal_session().id,
                id,
                region: grant.region,
            },
            reply,
        ) {
            Ok(result) => result,
            Err(error) if error.is_writer_busy() => {
                return Ok(DocumentResponse::error(
                    "busy",
                    "the workspace writer is busy; retry the same reply with its original key",
                ));
            }
            Err(error) => return Err(error.into()),
        };
        if changed {
            self.refresh_assignment_markers(board, cx);
        }
        Ok(response)
    }

    pub(crate) fn refresh_assignment_markers(&self, board: i64, cx: &mut Context<Self>) {
        let Some(view) = self
            .blocks
            .iter()
            .zip(&self.whiteboards)
            .find_map(|(block, view)| view.as_ref().filter(|_| block.id == Some(board)))
        else {
            return;
        };
        match self.store.assignment_markers(board) {
            Ok(markers) => view.update(cx, |view, cx| view.set_annotations(markers, cx)),
            Err(error) => eprintln!("Could not read Whiteboard assignments: {error:#}"),
        }
    }
}
