use std::{collections::BTreeMap, ffi::OsString};

use anyhow::Result;
use gpui_whiteboard::{Element, ElementKind, Scene, SegmentAnchor};
use serde::{Deserialize, Serialize};

use crate::{
    collaboration::Region,
    store::{ClosedBlockInput, Store},
    whiteboard_render::{WhiteboardRenderReady, supported_region},
    workspace::{
        DocumentResponse, DocumentResult, create_closed_block, format_revision, parse_id,
        parse_revision,
    },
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
    WhiteboardTemplateList {
        before: Option<i64>,
    },
    WhiteboardRender {
        document: String,
        board: String,
        bounds: [f32; 4],
        at: String,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) struct WhiteboardReport {
    document: String,
    board: String,
    revision: String,
    watch_cursor: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) session_epoch: Option<u64>,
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
        regions: Vec<OccupiedRegion>,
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
    geometry: Geometry,
    #[serde(skip_serializing_if = "Option::is_none")]
    label: Option<String>,
    label_truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    start_anchor: Option<Anchor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    end_anchor: Option<Anchor>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum Geometry {
    Box {
        rect: [f32; 4],
        rotation: f32,
        stroke_width: Option<f32>,
    },
    Segment {
        start: [f32; 2],
        end: [f32; 2],
        stroke_width: f32,
    },
    Text {
        origin: [f32; 2],
        size: f32,
        rotation: f32,
    },
    Stroke {
        points: Vec<[f32; 2]>,
        point_count: usize,
        points_truncated: bool,
        stroke_width: f32,
    },
}

#[derive(Serialize, Deserialize)]
struct OccupiedRegion {
    bounds: [f32; 4],
    count: usize,
}

fn geometry(kind: &ElementKind, detailed: bool) -> Geometry {
    match kind {
        ElementKind::Rect(shape)
        | ElementKind::Ellipse(shape)
        | ElementKind::Diamond(shape)
        | ElementKind::Triangle(shape)
        | ElementKind::RoundRect(shape)
        | ElementKind::Star(shape)
        | ElementKind::Hexagon(shape) => Geometry::Box {
            rect: [shape.x, shape.y, shape.w, shape.h],
            rotation: shape.rotation,
            stroke_width: Some(shape.width),
        },
        ElementKind::Image(image) => Geometry::Box {
            rect: [image.x, image.y, image.w, image.h],
            rotation: image.rotation,
            stroke_width: None,
        },
        ElementKind::Embed(card) => Geometry::Box {
            rect: [card.x, card.y, card.w, card.h],
            rotation: 0.0,
            stroke_width: None,
        },
        ElementKind::Line(segment) | ElementKind::Arrow(segment) => Geometry::Segment {
            start: [segment.x1, segment.y1],
            end: [segment.x2, segment.y2],
            stroke_width: segment.width,
        },
        ElementKind::Text(text) => Geometry::Text {
            origin: [text.x, text.y],
            size: text.size,
            rotation: text.rotation,
        },
        ElementKind::Draw(stroke) => {
            let limit = if detailed { 65_536 } else { 256 };
            let count = stroke.points.len();
            Geometry::Stroke {
                points: stroke.points[..count.min(limit)].to_vec(),
                point_count: count,
                points_truncated: count > limit,
                stroke_width: stroke.width,
            }
        }
    }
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

fn summary(element: &Element, z_index: usize, bounds: Bounds, detailed: bool) -> ElementSummary {
    let label_limit = if detailed { 65_536 } else { MAX_LABEL_BYTES };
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
        geometry: geometry(&element.kind, detailed),
        label: label
            .map(|text| text[..text.floor_char_boundary(label_limit.min(text.len()))].to_owned()),
        label_truncated: label.is_some_and(|text| text.len() > label_limit),
        start_anchor,
        end_anchor,
    }
}

fn overview(scene: &Scene) -> Inspection {
    let mut counts = BTreeMap::new();
    let bounds: Vec<_> = scene
        .elements
        .iter()
        .map(|element| {
            *counts.entry(ElementType::from(&element.kind)).or_insert(0) += 1;
            element.world_bounds()
        })
        .collect();
    let board = bounds.iter().copied().reduce(combine_bounds);
    let regions = board.map_or_else(Vec::new, |board| occupied_regions(bounds, board));
    Inspection::Overview {
        bounds: board.map(extent),
        count: scene.elements.len(),
        counts,
        regions,
    }
}

fn combine_bounds((x0, y0, x1, y1): Bounds, (x2, y2, x3, y3): Bounds) -> Bounds {
    (x0.min(x2), y0.min(y2), x1.max(x3), y1.max(y3))
}

fn occupied_regions(bounds: Vec<Bounds>, board: Bounds) -> Vec<OccupiedRegion> {
    const GRID: usize = 4;
    fn bucket(start: f32, end: f32, min: f32, max: f32) -> usize {
        let (start, end, min, max) = (
            f64::from(start),
            f64::from(end),
            f64::from(min),
            f64::from(max),
        );
        let fraction = ((start + end) / 2.0 - min) / (max - min).max(f64::EPSILON);
        ((fraction * GRID as f64) as usize).min(GRID - 1)
    }
    let mut cells: [Option<(Bounds, usize)>; GRID * GRID] = [None; GRID * GRID];
    for bound @ (left, top, right, bottom) in bounds {
        let x = bucket(left, right, board.0, board.2);
        let y = bucket(top, bottom, board.1, board.3);
        let cell = &mut cells[y * GRID + x];
        *cell = Some(cell.map_or((bound, 1), |(current, count)| {
            (combine_bounds(bound, current), count + 1)
        }));
    }
    cells
        .into_iter()
        .flatten()
        .map(|(bounds, count)| OccupiedRegion {
            bounds: extent(bounds),
            count,
        })
        .collect()
}

impl WhiteboardRequest {
    pub(crate) fn is_write(&self) -> bool {
        matches!(self, Self::CreateWhiteboard { .. })
    }

    pub(crate) fn reads_document(&self, active: i64) -> bool {
        match self {
            Self::CreateWhiteboard { .. } | Self::WhiteboardTemplateList { .. } => false,
            Self::WhiteboardOverview { document, .. }
            | Self::WhiteboardInspectRegion { document, .. }
            | Self::WhiteboardInspectElement { document, .. }
            | Self::WhiteboardRender { document, .. } => parse_id(document, "doc_") == Some(active),
        }
    }

    pub(crate) fn scope_target(&self) -> Option<(&str, &str, Option<[f32; 4]>)> {
        match self {
            Self::CreateWhiteboard { .. }
            | Self::WhiteboardRender { .. }
            | Self::WhiteboardTemplateList { .. } => None,
            Self::WhiteboardOverview { document, board }
            | Self::WhiteboardInspectElement {
                document, board, ..
            } => Some((document, board, None)),
            Self::WhiteboardInspectRegion {
                document,
                board,
                region,
                ..
            } => Some((document, board, Some(*region))),
        }
    }

    pub(crate) fn execute(self, store: &Store) -> Result<DocumentResponse> {
        self.execute_scoped(store, None)
    }

    pub(crate) fn execute_scoped(
        self,
        store: &Store,
        scoped: Option<Region>,
    ) -> Result<DocumentResponse> {
        let (document, board) = match &self {
            Self::CreateWhiteboard { document, key } => {
                return create_closed_block(store, document, key, ClosedBlockInput::Whiteboard);
            }
            Self::WhiteboardTemplateList { before } => {
                return Ok(store.whiteboard_template_catalog(*before)?);
            }
            Self::WhiteboardOverview { document, board }
            | Self::WhiteboardInspectRegion {
                document, board, ..
            }
            | Self::WhiteboardRender {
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
        if let Self::WhiteboardRender { bounds, at, .. } = &self {
            if scoped.is_some() {
                return Ok(DocumentResponse::error(
                    "scope_denied",
                    "this collaboration session does not authorize an image export",
                ));
            }
            if !supported_region(*bounds) {
                return Ok(DocumentResponse::error(
                    "invalid_input",
                    "bounds must fit 10240 world units per side and render at least one logical pixel in both dimensions",
                ));
            }
            let Some(expected) = parse_revision(at, document_id) else {
                return Ok(DocumentResponse::error(
                    "invalid_input",
                    "use a revision from sp whiteboard overview on this document",
                ));
            };
            let Some(actual) = store.get_whiteboard_revision(document_id, board_id)? else {
                return Ok(DocumentResponse::error(
                    "not_found",
                    "Whiteboard Block not found in the selected document",
                ));
            };
            let revision = format_revision(document_id, actual);
            if expected != actual {
                return Ok(DocumentResponse::revision_conflict(
                    document.clone(),
                    board.clone(),
                    revision,
                    "the document changed; read its current Whiteboard revision before rendering",
                ));
            }
            return Ok(DocumentResponse::new(
                DocumentResult::WhiteboardRenderReady {
                    render_ready: WhiteboardRenderReady {
                        document: document.clone(),
                        board: board.clone(),
                        revision,
                        bounds: *bounds,
                    },
                },
            ));
        }
        let Some(snapshot) = store.get_whiteboard(document_id, board_id)? else {
            return Ok(DocumentResponse::error(
                "not_found",
                "Whiteboard Block not found in the selected document",
            ));
        };
        let revision = format_revision(document_id, snapshot.revision);
        let mut scene = snapshot.scene;
        if let Some(scope) = scoped {
            scene
                .elements
                .retain(|element| scope.contains_edges(element.world_bounds()));
            // A connector must not disclose the identity of a hidden endpoint.
            let visible: std::collections::HashSet<_> =
                scene.elements.iter().map(|item| item.id).collect();
            for element in &mut scene.elements {
                if let ElementKind::Line(segment) | ElementKind::Arrow(segment) = &mut element.kind
                {
                    segment.start_anchor = segment
                        .start_anchor
                        .filter(|anchor| visible.contains(&anchor.element_id));
                    segment.end_anchor = segment
                        .end_anchor
                        .filter(|anchor| visible.contains(&anchor.element_id));
                }
            }
        }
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
                    element: summary(element, index, element.world_bounds(), true),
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
            Self::CreateWhiteboard { .. }
            | Self::WhiteboardRender { .. }
            | Self::WhiteboardTemplateList { .. } => {
                unreachable!("handled before inspecting")
            }
        };
        Ok(DocumentResponse::new(DocumentResult::Whiteboard {
            whiteboard: WhiteboardReport {
                document: document.clone(),
                board: board.clone(),
                revision,
                watch_cursor: snapshot.watch_cursor,
                session_epoch: None,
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
    if !(1..=MAX_ELEMENTS).contains(&limit) || !valid_region(region) {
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
            elements.push(summary(element, index, bounds, false));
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

pub(crate) fn parse_region(value: &str) -> Option<[f32; 4]> {
    let mut values = value.split(',');
    let mut region = [0.0; 4];
    for value in &mut region {
        *value = values.next()?.trim().parse().ok()?;
    }
    (values.next().is_none() && valid_region(region)).then_some(region)
}

pub(crate) fn valid_region([x, y, width, height]: [f32; 4]) -> bool {
    [x, y, width, height, x + width, y + height]
        .into_iter()
        .all(f32::is_finite)
        && width > 0.0
        && height > 0.0
}
