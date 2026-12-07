use gpui_whiteboard::{Element, Scene, duplicate_elements};
use rusqlite::{Connection, OptionalExtension as _, params};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::{
    store::StoreError,
    whiteboard_apply::{AppliedPatch, BoardPlan, GuardedApply},
    workspace::{DocumentResponse, DocumentResult, parse_id, parse_revision},
};

const PAGE: usize = 50;
const MAX_TEMPLATE_BYTES: usize = 1024 * 1024;
const MAX_TEMPLATE_ELEMENTS: usize = 512;

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct TemplateSummary {
    id: Option<String>,
    name: String,
    element_count: Option<usize>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct TemplateCatalog {
    pub templates: Vec<TemplateSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_before: Option<i64>,
}

pub(crate) fn list(
    connection: &Connection,
    before: Option<i64>,
) -> Result<DocumentResponse, StoreError> {
    let mut statement = connection.prepare(
        "SELECT id, name,
                CASE WHEN length(CAST(elements_json AS BLOB)) <= ?2 THEN elements_json END
         FROM whiteboard_templates WHERE id < ?1 ORDER BY id DESC LIMIT ?3",
    )?;
    let mut rows = statement.query(params![
        before.unwrap_or(i64::MAX),
        MAX_TEMPLATE_BYTES,
        PAGE + 1
    ])?;
    let mut templates = Vec::new();
    let mut last = None;
    let mut next_before = None;
    while let Some(row) = rows.next()? {
        if templates.len() == PAGE {
            next_before = last;
            break;
        }
        let id: i64 = row.get(0)?;
        let name: String = row.get(1)?;
        let elements: Option<String> = row.get(2)?;
        let element_count = elements
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Vec<serde::de::IgnoredAny>>(raw).ok())
            .map(|elems| elems.len());
        let template = elements
            .as_deref()
            .zip(element_count)
            .filter(|(_, count)| (1..=MAX_TEMPLATE_ELEMENTS).contains(count))
            .map(|(elements, _)| format!("tpl_{id}_{:016x}", fingerprint(&name, elements)));
        templates.push(TemplateSummary {
            id: template,
            name,
            element_count,
        });
        last = Some(id);
    }
    Ok(DocumentResponse::new(DocumentResult::WhiteboardTemplates(
        TemplateCatalog {
            templates,
            next_before,
        },
    )))
}

fn fingerprint(name: &str, elements: &str) -> u64 {
    let mut hash = Sha256::new();
    hash.update(name.len().to_le_bytes());
    hash.update(name.as_bytes());
    hash.update(elements.as_bytes());
    let hash = hash.finalize();
    u64::from_be_bytes(std::array::from_fn(|index| hash[index]))
}

#[derive(Serialize, Deserialize)]
pub(crate) struct PlaceTemplate {
    pub(crate) template: String,
    pub(crate) document: String,
    pub(crate) board: String,
    pub(crate) revision: String,
    pub(crate) at: [f32; 2],
    pub(crate) key: String,
}

#[derive(Clone, Copy)]
pub(crate) struct TemplatePlan {
    template: i64,
    expected: u64,
    at: [f32; 2],
}

impl PlaceTemplate {
    pub(crate) fn prepare(&self) -> Result<GuardedApply<'_>, &'static str> {
        let document = parse_id(&self.document, "doc_").ok_or("provide a valid document ID")?;
        let board = parse_id(&self.board, "blk_").ok_or("provide the Whiteboard Block ID")?;
        let revision = parse_revision(&self.revision, document)
            .ok_or("use the revision from Whiteboard overview")?;
        let (row, stamp) = self
            .template
            .rsplit_once('_')
            .ok_or("use a template ID from sp whiteboard template list")?;
        let template =
            parse_id(row, "tpl_").ok_or("use a template ID from sp whiteboard template list")?;
        let expected = u64::from_str_radix(stamp, 16)
            .map_err(|_| "use a template ID from sp whiteboard template list")?;
        if !self.at.into_iter().all(valid_position)
            || self.key.trim().is_empty()
            || self.key.len() > 128
        {
            return Err("provide bounded coordinates and an idempotency key of 1–128 bytes");
        }
        let digest = Sha256::digest(
            serde_json::to_vec(&("place_template", template, expected, self.at))
                .map_err(|_| "could not normalize placement")?,
        )
        .into();
        Ok(GuardedApply {
            document,
            board,
            revision,
            plan: BoardPlan::Template(TemplatePlan {
                template,
                expected,
                at: self.at,
            }),
            key: Some(&self.key),
            digest,
            scope: None,
        })
    }
}

fn valid_position(value: f32) -> bool {
    value.is_finite() && value.abs() <= 1_000_000.
}

impl TemplatePlan {
    pub(crate) fn apply(
        self,
        connection: &Connection,
        scene: &mut Scene,
    ) -> Result<Result<AppliedPatch, (&'static str, &'static str)>, StoreError> {
        let template = connection.query_row(
            "SELECT name, CASE WHEN length(CAST(elements_json AS BLOB)) <= ?2 THEN elements_json END
             FROM whiteboard_templates WHERE id = ?1",
            params![self.template,MAX_TEMPLATE_BYTES],
            |row| Ok((row.get::<_,String>(0)?,row.get::<_,Option<String>>(1)?)),
        ).optional()?;
        let Some((name, Some(raw))) = template else {
            return Ok(Err((
                "not_found",
                "template is missing or exceeds the placement limit; list templates again",
            )));
        };
        if fingerprint(&name, &raw) != self.expected {
            return Ok(Err((
                "not_found",
                "template changed or was replaced; list templates again",
            )));
        }
        let Ok(elements) = serde_json::from_str::<Vec<Element>>(&raw) else {
            return Ok(Err((
                "invalid_input",
                "stored template contains invalid native elements",
            )));
        };
        if !(1..=MAX_TEMPLATE_ELEMENTS).contains(&elements.len()) {
            return Ok(Err((
                "invalid_input",
                "place templates containing 1–512 elements",
            )));
        }
        let mut next = scene.next_element_id.max(
            scene
                .elements
                .iter()
                .map(|element| element.id.saturating_add(1))
                .max()
                .unwrap_or(0),
        );
        let Some(copies) = duplicate_elements(&elements, self.at, &mut next) else {
            return Ok(Err((
                "invalid_input",
                "template has repeated IDs or the Whiteboard ran out of element IDs",
            )));
        };
        if !copies.iter().all(|copy| {
            let (l, t, r, b) = copy.world_bounds();
            [l, t, r, b].into_iter().all(valid_position)
        }) {
            return Ok(Err((
                "invalid_input",
                "the template would extend outside the supported world coordinates",
            )));
        }
        let references = elements
            .iter()
            .zip(&copies)
            .map(|(source, copy)| (format!("el_{}", source.id), format!("el_{}", copy.id)))
            .collect();
        scene.next_element_id = next;
        scene.elements.extend(copies);
        Ok(Ok(AppliedPatch {
            references,
            placements: Vec::new(),
            order_subjects: Vec::new(),
        }))
    }
}
