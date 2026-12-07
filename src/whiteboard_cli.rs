use std::{collections::BTreeMap, ffi::OsString};

use anyhow::Result;
use gpui_whiteboard::{Element, ElementKind, Scene, SegmentAnchor};
use serde::{Deserialize, Serialize};

use crate::{
    store::{ClosedBlockInput, Store},
    workspace::{DocumentResponse, DocumentResult, create_closed_block, format_revision, parse_id},
};

const MAX_ELEMENTS: usize = 100;
const MAX_LABEL_BYTES: usize = 512;

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum WhiteboardRequest {
    CreateWhiteboard {
        document: String,
        key: String,
    },
    WhiteboardOverview {
        document: String,
        board: String,
    },
    WhiteboardInspectRegion {
        document: String,
        board: String,
        region: [f32; 4],
        limit: usize,
        cursor: Option<String>,
    },
    WhiteboardInspectElement {
        document: String,
        board: String,
        element: String,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WhiteboardReport {
    document: String,
    board: String,
    revision: String,
    #[serde(flatten)]
    result: Inspection,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum Inspection {
    Overview {
        bounds: Option<[f32; 4]>,
        count: usize,
        counts: BTreeMap<ElementType, usize>,
    },
    Region {
        bounds: [f32; 4],
        elements: Vec<ElementSummary>,
        truncated: bool,
        next_cursor: Option<String>,
    },
    Element {
        element: ElementSummary,
    },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ElementType {
    Draw,
    Rect,
    Ellipse,
    Diamond,
    Triangle,
    RoundRect,
    Star,
    Hexagon,
    Line,
    Arrow,
    Text,
    Embed,
    Image,
}

impl From<&ElementKind> for ElementType {
    fn from(kind: &ElementKind) -> Self {
        match kind {
            ElementKind::Draw(_) => Self::Draw,
            ElementKind::Rect(_) => Self::Rect,
            ElementKind::Ellipse(_) => Self::Ellipse,
            ElementKind::Diamond(_) => Self::Diamond,
            ElementKind::Triangle(_) => Self::Triangle,
            ElementKind::RoundRect(_) => Self::RoundRect,
            ElementKind::Star(_) => Self::Star,
            ElementKind::Hexagon(_) => Self::Hexagon,
            ElementKind::Line(_) => Self::Line,
            ElementKind::Arrow(_) => Self::Arrow,
            ElementKind::Text(_) => Self::Text,
            ElementKind::Embed(_) => Self::Embed,
            ElementKind::Image(_) => Self::Image,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct ElementSummary {
    id: String,
    kind: ElementType,
    bounds: [f32; 4],
    z_index: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    label_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_anchor: Option<Anchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_anchor: Option<Anchor>,
}

#[derive(Serialize, Deserialize)]
struct Anchor {
    element: String,
    connector: usize,
}

impl From<SegmentAnchor> for Anchor {
    fn from(anchor: SegmentAnchor) -> Self {
        Self {
            element: format!("el_{}", anchor.element_id),
            connector: anchor.connector,
        }
    }
}

type Bounds = (f32, f32, f32, f32);

fn extent((left, top, right, bottom): Bounds) -> [f32; 4] {
    [left, top, right - left, bottom - top]
}

fn summary(element: &Element, z_index: usize, bounds: Bounds) -> ElementSummary {
    let label = match &element.kind {
        ElementKind::Text(text) => Some(text.content.as_str()),
        ElementKind::Embed(card) => Some(card.title.as_str()),
        _ => element.label.as_deref(),
    };
    let (start_anchor, end_anchor) = match &element.kind {
        ElementKind::Line(segment) | ElementKind::Arrow(segment) => (
            segment.start_anchor.map(Anchor::from),
            segment.end_anchor.map(Anchor::from),
        ),
        _ => (None, None),
    };
    ElementSummary {
        id: format!("el_{}", element.id),
        kind: ElementType::from(&element.kind),
        bounds: extent(bounds),
        z_index,
        label: label.map(|text| {
            text[..text.floor_char_boundary(MAX_LABEL_BYTES.min(text.len()))].to_owned()
        }),
        label_truncated: label.is_some_and(|text| text.len() > MAX_LABEL_BYTES),
        start_anchor,
        end_anchor,
    }
}

fn overview(scene: &Scene) -> Inspection {
    let mut counts = BTreeMap::new();
    let bounds = scene
        .elements
        .iter()
        .map(|element| {
            *counts.entry(ElementType::from(&element.kind)).or_insert(0) += 1;
            element.world_bounds()
        })
        .reduce(|(x0, y0, x1, y1), (x2, y2, x3, y3)| {
            (x0.min(x2), y0.min(y2), x1.max(x3), y1.max(y3))
        });
    Inspection::Overview {
        bounds: bounds.map(extent),
        count: scene.elements.len(),
        counts,
    }
}

impl WhiteboardRequest {
    pub(crate) fn is_write(&self) -> bool {
        matches!(self, Self::CreateWhiteboard { .. })
    }

    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
        let (document, board) = match &self {
            Self::CreateWhiteboard { document, key } => {
                return create_closed_block(store, document, key, ClosedBlockInput::Whiteboard);
            }
            Self::WhiteboardOverview { document, board }
            | Self::WhiteboardInspectRegion {
                document, board, ..
            }
            | Self::WhiteboardInspectElement {
                document, board, ..
            } => (document, board),
        };
        let (Some(document_id), Some(board_id)) =
            (parse_id(document, "doc_"), parse_id(board, "blk_"))
        else {
            return Ok(DocumentResponse::error(
                "invalid_input",
                "provide a document ID and Whiteboard Block ID",
            ));
        };
        let Some((revision, scene)) = store.get_whiteboard(document_id, board_id)? else {
            return Ok(DocumentResponse::error(
                "not_found",
                "Whiteboard Block not found in the selected document",
            ));
        };
        let revision = format_revision(document_id, revision);
        let result = match &self {
            Self::WhiteboardOverview { .. } => overview(&scene),
            Self::WhiteboardInspectElement { element, .. } => {
                let Some(element) = element
                    .strip_prefix("el_")
                    .and_then(|id| id.parse::<u64>().ok())
                else {
                    return Ok(DocumentResponse::error(
                        "invalid_input",
                        "use an element ID from sp whiteboard inspect --bounds",
                    ));
                };
                let Some((index, element)) = scene
                    .elements
                    .iter()
                    .enumerate()
                    .find(|(_, item)| item.id == element)
                else {
                    return Ok(DocumentResponse::error(
                        "not_found",
                        "element not found on this Whiteboard",
                    ));
                };
                Inspection::Element {
                    element: summary(element, index, element.world_bounds()),
                }
            }
            Self::WhiteboardInspectRegion {
                region,
                limit,
                cursor,
                ..
            } => match inspect_region(&scene, *region, *limit, cursor.as_deref(), board, &revision)
            {
                Ok(inspection) => inspection,
                Err((code, message)) => return Ok(DocumentResponse::error(code, message)),
            },
            Self::CreateWhiteboard { .. } => unreachable!("creation returns before inspecting"),
        };
        Ok(DocumentResponse::new(DocumentResult::Whiteboard {
            whiteboard: WhiteboardReport {
                document: document.clone(),
                board: board.clone(),
                revision,
                result,
            },
        }))
    }
}

fn inspect_region(
    scene: &Scene,
    region: [f32; 4],
    limit: usize,
    cursor: Option<&str>,
    board: &str,
    revision: &str,
) -> std::result::Result<Inspection, (&'static str, &'static str)> {
    let [x, y, width, height] = region;
    let (right, bottom) = (x + width, y + height);
    if !(1..=MAX_ELEMENTS).contains(&limit)
        || !region.into_iter().all(f32::is_finite)
        || width <= 0.0
        || height <= 0.0
        || !right.is_finite()
        || !bottom.is_finite()
    {
        return Err((
            "invalid_input",
            "use finite --bounds x,y,width,height with positive dimensions and a limit from 1 to 100",
        ));
    }
    let prefix = format!(
        "{revision}:{board}:{:08x}{:08x}{:08x}{:08x}:",
        x.to_bits(),
        y.to_bits(),
        width.to_bits(),
        height.to_bits()
    );
    let offset = match cursor {
        Some(cursor) => {
            if cursor.split_once(':').is_some_and(|(at, _)| at != revision) {
                return Err((
                    "conflict",
                    "Whiteboard changed; repeat inspection without the cursor",
                ));
            }
            cursor
                .strip_prefix(&prefix)
                .and_then(|offset| offset.parse::<usize>().ok())
                .filter(|offset| *offset < scene.elements.len())
                .ok_or((
                    "invalid_input",
                    "use the cursor from a previous page of these same bounds",
                ))?
        }
        None => 0,
    };
    let mut elements = Vec::new();
    let mut next_cursor = None;
    for (index, element) in scene.elements.iter().enumerate().skip(offset) {
        let bounds @ (left, top, far_x, far_y) = element.world_bounds();
        if left <= right && top <= bottom && far_x >= x && far_y >= y {
            if elements.len() == limit {
                next_cursor = Some(format!("{prefix}{index}"));
                break;
            }
            elements.push(summary(element, index, bounds));
        }
    }
    Ok(Inspection::Region {
        bounds: region,
        elements,
        truncated: next_cursor.is_some(),
        next_cursor,
    })
}

pub(crate) fn parse_inspection(args: &[OsString]) -> Option<WhiteboardRequest> {
    let [command, rest @ ..] = args else {
        return None;
    };
    let inspect = command == "inspect";
    if !inspect && command != "overview" {
        return None;
    }
    let (mut document, mut board, mut region, mut element, mut cursor, mut limit) =
        (None, None, None, None, None, None);
    let mut options = rest.iter();
    while let Some(option) = options.next() {
        match option.to_str()? {
            "--doc" if document.is_none() => document = Some(options.next()?.to_str()?.to_owned()),
            "--bounds" if inspect && region.is_none() => {
                region = Some(parse_region(options.next()?.to_str()?)?)
            }
            "--element" if inspect && element.is_none() => {
                element = Some(options.next()?.to_str()?.to_owned())
            }
            "--cursor" if inspect && cursor.is_none() => {
                cursor = Some(options.next()?.to_str()?.to_owned())
            }
            "--limit" if inspect && limit.is_none() => {
                limit = Some(options.next()?.to_str()?.parse::<usize>().ok()?)
            }
            block if board.is_none() && block.starts_with("blk_") => board = Some(block.to_owned()),
            _ => return None,
        }
    }
    let (document, board) = (document?, board?);
    match (inspect, region, element, cursor, limit) {
        (false, None, None, None, None) => {
            Some(WhiteboardRequest::WhiteboardOverview { document, board })
        }
        (true, Some(region), None, cursor, limit) => {
            Some(WhiteboardRequest::WhiteboardInspectRegion {
                document,
                board,
                region,
                limit: limit.unwrap_or(MAX_ELEMENTS),
                cursor,
            })
        }
        (true, None, Some(element), None, None) => {
            Some(WhiteboardRequest::WhiteboardInspectElement {
                document,
                board,
                element,
            })
        }
        _ => None,
    }
}

fn parse_region(value: &str) -> Option<[f32; 4]> {
    let mut values = value.split(',');
    let mut region = [0.0; 4];
    for value in &mut region {
        *value = values.next()?.trim().parse().ok()?;
    }
    values.next().is_none().then_some(region)
}
