mod diagram;

pub(crate) use diagram::Diagram;

use std::collections::{BTreeMap, HashMap};
use std::time::Instant;

use gpui_whiteboard::{
    BoxGeom, Element, ElementKind, RelativePlacement, RunStyle, Scene, SegGeom, SegmentAnchor,
    SegmentStyle, StyleSpan, TextGeom,
};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::collaboration::Region;
use crate::whiteboard_layout::LayoutDelta;
use crate::whiteboard_watch::Affected;
use crate::workspace::{parse_id, parse_revision};

pub(crate) const MAX_PATCH_BYTES: usize = 256 * 1024;
const MAX_OPS: usize = 128;
const MAX_COORDINATE: f32 = 1_000_000.;
const MAX_TEXT_BYTES: usize = 16 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct WhiteboardPatch {
    #[schemars(range(min = 1, max = 1))]
    version: u32,
    #[schemars(length(min = 1, max = 128))]
    ops: Vec<Operation>,
}

/// Scoped Edit input; converted into the normal patch used by the writer.
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct TextEditPatch {
    #[schemars(range(min = 1, max = 1))]
    version: u32,
    #[schemars(length(min = 1, max = 8))]
    ops: Vec<TextEdit>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum TextEdit {
    Update { id: String, changes: TextEditFields },
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TextEditFields {
    text: String,
}

impl From<TextEditPatch> for WhiteboardPatch {
    fn from(patch: TextEditPatch) -> Self {
        Self {
            version: patch.version,
            ops: patch
                .ops
                .into_iter()
                .map(|TextEdit::Update { id, changes }| Operation::Update {
                    id,
                    changes: Update {
                        text: Some(changes.text),
                        bounds: None,
                        stroke: None,
                        fill: None,
                        label: None,
                        styles: None,
                    },
                })
                .collect(),
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Create {
        #[serde(rename = "ref")]
        reference: Option<String>,
        element: NewElement,
    },
    Connect {
        #[serde(rename = "ref")]
        reference: Option<String>,
        from: Endpoint,
        to: Endpoint,
        #[serde(default)]
        dashed: bool,
        /// Stack this arrow under an element created earlier in this batch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        behind: Option<String>,
    },
    Update {
        id: String,
        changes: Update,
    },
    Delete {
        id: String,
        #[serde(default)]
        detach: bool,
    },
    Reorder {
        id: String,
        position: Reorder,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum Reorder {
    Before { before: String },
    After { after: String },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum NewElement {
    Rect {
        bounds: Rect,
        label: Option<String>,
    },
    Ellipse {
        bounds: Rect,
        label: Option<String>,
    },
    Diamond {
        bounds: Rect,
        label: Option<String>,
    },
    Triangle {
        bounds: Rect,
        label: Option<String>,
    },
    RoundRect {
        bounds: Rect,
        label: Option<String>,
    },
    Star {
        bounds: Rect,
        label: Option<String>,
    },
    Hexagon {
        bounds: Rect,
        label: Option<String>,
    },
    Text {
        x: f32,
        y: f32,
        text: String,
        size: f32,
    },
    Line {
        from: [f32; 2],
        to: [f32; 2],
    },
    Arrow {
        from: [f32; 2],
        to: [f32; 2],
    },
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Rect {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    rotation: Option<f32>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(untagged, deny_unknown_fields)]
enum Endpoint {
    Existing {
        id: String,
        side: Side,
    },
    Created {
        #[serde(rename = "ref")]
        reference: String,
        side: Side,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Side {
    Top,
    Right,
    Bottom,
    Left,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct Update {
    bounds: Option<Rect>,
    text: Option<String>,
    stroke: Option<Change<u32>>,
    fill: Option<Change<u32>>,
    label: Option<Change<String>>,
    styles: Option<Vec<StyleRun>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct StyleRun {
    start: usize,
    end: usize,
    style: TextStyle,
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct TextStyle {
    color: Option<u32>,
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    highlight: Option<u32>,
}

impl From<TextStyle> for RunStyle {
    fn from(style: TextStyle) -> Self {
        Self {
            color: style.color,
            bold: style.bold,
            italic: style.italic,
            underline: style.underline,
            strike: style.strike,
            highlight: style.highlight,
        }
    }
}

// Omission preserves the value. An explicit clear is distinct from a set.
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum Change<T> {
    Set(T),
    Clear,
}

impl<T: Clone> Change<T> {
    fn apply(&self, field: &mut Option<T>) {
        *field = match self {
            Self::Set(value) => Some(value.clone()),
            Self::Clear => None,
        };
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ApplyReport {
    pub document: String,
    pub board: String,
    pub revision: String,
    pub dry_run: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub change_id: Option<String>,
    pub references: BTreeMap<String, String>,
    pub affected: PublicAffected,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub layout: Option<LayoutDelta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan: Option<WhiteboardPatch>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct PublicAffected {
    elements: Vec<PublicElement>,
    truncated: bool,
}

impl PublicAffected {
    pub(crate) fn len(&self) -> usize {
        self.elements.len()
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct PublicElement {
    element: String,
    before: Option<[f32; 4]>,
    after: Option<[f32; 4]>,
}

impl From<Affected> for PublicAffected {
    fn from(affected: Affected) -> Self {
        Self {
            elements: affected
                .elements
                .into_iter()
                .map(|element| PublicElement {
                    element: element.element,
                    before: element.before,
                    after: element.after,
                })
                .collect(),
            truncated: affected.truncated,
        }
    }
}

#[derive(Serialize, Deserialize, JsonSchema)]
pub(crate) struct ApplyReply {
    pub apply: ApplyReport,
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct ApplyRequest {
    pub document: String,
    pub board: String,
    pub revision: String,
    pub patch: WhiteboardPatch,
    pub key: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
pub(crate) enum ApplyCommand {
    ApplyWhiteboard(ApplyRequest),
    PlaceWhiteboardTemplate(crate::whiteboard_templates::PlaceTemplate),
    ImportWhiteboardAsset(crate::portable::ImportAsset),
}

impl ApplyCommand {
    pub(crate) fn is_write(&self) -> bool {
        match self {
            Self::ApplyWhiteboard(request) => request.key.is_some(),
            Self::PlaceWhiteboardTemplate(_) | Self::ImportWhiteboardAsset(_) => true,
        }
    }

    pub(crate) fn prepare(&self) -> Result<GuardedApply<'_>, &'static str> {
        match self {
            Self::ApplyWhiteboard(request) => request.prepare(),
            Self::PlaceWhiteboardTemplate(request) => request.prepare(),
            Self::ImportWhiteboardAsset(request) => request.prepare(),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum BoardPlan<'a> {
    Patch(&'a WhiteboardPatch),
    Template(crate::whiteboard_templates::TemplatePlan),
    Asset(crate::portable::AssetPlan<'a>),
}

pub(crate) struct GuardedApply<'a> {
    pub document: i64,
    pub board: i64,
    pub revision: i64,
    pub plan: BoardPlan<'a>,
    pub key: Option<&'a str>,
    pub digest: [u8; 32],
    pub scope: Option<ScopeFence>,
}

#[derive(Clone)]
pub(crate) struct ScopeFence {
    pub region: Region,
    pub deadline: Instant,
    pub font: gpui_whiteboard::Font,
    pub attribution: Option<crate::whiteboard_watch::JournalSession>,
    pub text_only: bool,
}

impl ScopeFence {
    pub(crate) fn changes_fit(
        &self,
        before: &[std::sync::Arc<Element>],
        after: &[Element],
    ) -> bool {
        let before = before
            .iter()
            .map(|element| (element.id, element.as_ref()))
            .collect::<HashMap<_, _>>();
        let after = after
            .iter()
            .map(|element| (element.id, element))
            .collect::<HashMap<_, _>>();
        let fits = |items: &HashMap<u64, &Element>, element: &Element| {
            if self.text_only && !matches!(element.kind, ElementKind::Text(_)) {
                return false;
            }
            if !self
                .region
                .contains_edges(element.measured_world_bounds(&self.font))
            {
                return false;
            }
            let (ElementKind::Line(segment) | ElementKind::Arrow(segment)) = element.kind else {
                return true;
            };
            [segment.start_anchor, segment.end_anchor]
                .into_iter()
                .flatten()
                .all(|anchor| {
                    items.get(&anchor.element_id).is_some_and(|target| {
                        self.region
                            .contains_edges(target.measured_world_bounds(&self.font))
                    })
                })
        };
        before
            .iter()
            .all(|(id, old)| after.get(id) == Some(old) || fits(&before, old))
            && after
                .iter()
                .all(|(id, new)| before.get(id) == Some(new) || fits(&after, new))
    }
}

pub(crate) struct PublishedBoard {
    pub row: i64,
    pub scene: Scene,
    pub order: PublishedOrder,
    pub body: String,
}

pub(crate) enum PublishedOrder {
    Relative(Vec<RelativePlacement>),
    Restored(crate::whiteboard_revert::RestoredOrder),
}

impl ApplyRequest {
    pub(crate) fn prepare(&self) -> Result<GuardedApply<'_>, &'static str> {
        let document = parse_id(&self.document, "doc_").ok_or("provide a valid document ID")?;
        let board = parse_id(&self.board, "blk_").ok_or("provide the Whiteboard Block ID")?;
        let revision = parse_revision(&self.revision, document)
            .ok_or("use a revision from sp whiteboard overview for this document")?;
        let key = self.key.as_deref();
        if key.is_some_and(|key| key.trim().is_empty() || key.len() > 128) {
            return Err("the idempotency key must contain 1–128 bytes");
        }
        let digest = if key.is_some() {
            Sha256::digest(
                serde_json::to_vec(&self.patch).map_err(|_| "patch could not be normalized")?,
            )
            .into()
        } else {
            [0; 32]
        };
        Ok(GuardedApply {
            document,
            board,
            revision,
            plan: BoardPlan::Patch(&self.patch),
            key,
            digest,
            scope: None,
        })
    }
}

pub(crate) struct AppliedPatch {
    pub references: BTreeMap<String, String>,
    pub placements: Vec<RelativePlacement>,
    pub order_subjects: Vec<u64>,
}

impl WhiteboardPatch {
    pub(crate) fn is_authorized_text_replacement(&self, text_elements: &[String]) -> bool {
        !self.ops.is_empty()
            && self.ops.len() <= text_elements.len()
            && self.ops.iter().all(|op| {
                matches!(op, Operation::Update {
                id,
                changes: Update {
                    text: Some(_),
                    bounds: None,
                    stroke: None,
                    fill: None,
                    label: None,
                    styles: None,
                },
            } if text_elements.contains(id))
            })
    }

    pub(crate) fn summary(&self) -> String {
        match self.ops.as_slice() {
            [Operation::Connect { from, to, .. }] => {
                format!("Connect {} to {}", from.name(), to.name())
            }
            [Operation::Create { .. }] => "Create one element".to_owned(),
            [Operation::Update { id, .. }] => format!("Update {id}"),
            [Operation::Delete { id, .. }] => format!("Delete {id}"),
            [Operation::Reorder { id, .. }] => format!("Reorder {id}"),
            ops => format!("{} Whiteboard operations", ops.len()),
        }
    }

    pub(crate) fn review_details(&self) -> String {
        format!("{:#?}", self.ops)
    }

    // Check every named existing dependency before interpreting the proposal.
    pub(crate) fn targets_fit(&self, scene: &Scene, scope: &ScopeFence) -> bool {
        let region = scope.region;
        if scope.text_only {
            return self.ops.iter().all(|operation|
                matches!(operation,Operation::Update{id,..} if text_replacement_fits(scene,id,scope.region,&scope.font)));
        }
        self.ops
            .iter()
            .flat_map(|operation| match operation {
                Operation::Create { .. } => [None, None],
                Operation::Connect { from, to, .. } => [from.existing_id(), to.existing_id()],
                Operation::Update { id, .. } | Operation::Delete { id, .. } => {
                    [Some(id.as_str()), None]
                }
                Operation::Reorder { id, position } => [
                    Some(id.as_str()),
                    Some(
                        match position {
                            Reorder::Before { before } => before,
                            Reorder::After { after } => after,
                        }
                        .as_str(),
                    ),
                ],
            })
            .flatten()
            .all(|id| {
                parse_element_id(id)
                    .ok()
                    .and_then(|id| scene.elements.iter().find(|element| element.id == id))
                    .is_some_and(|element| {
                        region.contains_edges(element.measured_world_bounds(&scope.font))
                    })
            })
    }

    pub(crate) fn apply(&self, scene: &mut Scene) -> Result<AppliedPatch, String> {
        if self.version != 1 || self.ops.is_empty() || self.ops.len() > MAX_OPS {
            return Err(format!("use patch version 1 with 1–{MAX_OPS} operations"));
        }
        let mut references: HashMap<String, u64> = HashMap::new();
        let mut deleted = Vec::new();
        let mut updated = Vec::new();
        let mut detached = std::collections::HashSet::new();
        let mut placements = Vec::new();
        // The argument is the transaction's private candidate, not a published scene.
        for (index, operation) in self.ops.iter().enumerate() {
            let result = match operation {
                Operation::Create { reference, element } => element.build().and_then(|element| {
                    insert(scene, &mut references, reference.as_deref(), element).map(drop)
                }),
                Operation::Connect {
                    reference,
                    from,
                    to,
                    dashed,
                    behind,
                } => connect(
                    scene,
                    &mut references,
                    reference.as_deref(),
                    from,
                    to,
                    *dashed,
                )
                .and_then(|element| {
                    if let Some(reference) = behind {
                        let neighbor = *references
                            .get(reference)
                            .ok_or("behind must name an earlier reference in this patch")?;
                        let placement = RelativePlacement {
                            element,
                            neighbor,
                            before: true,
                        };
                        if element == neighbor || !placement.apply(&mut scene.elements) {
                            return Err("behind must refer to an earlier surviving element");
                        }
                        placements.push(placement);
                    }
                    Ok(())
                }),
                Operation::Update { id, changes } => find_mut(scene, id).and_then(|element| {
                    changes.apply(element)?;
                    if changes.bounds.is_some() || changes.text.is_some() {
                        updated.push(element.id);
                    }
                    Ok(())
                }),
                Operation::Delete { id, detach } => {
                    delete(scene, id, *detach, &mut deleted, &mut detached)
                }
                Operation::Reorder { id, position } => {
                    reorder(scene, id, position).map(|placement| placements.push(placement))
                }
            };
            result.map_err(|message| format!("operation {}: {message}", index + 1))?;
        }
        // Read anchor positions from the final candidate. Existing orphaned legacy
        // connectors aren't made worse unless this batch removed their target.
        let positions: HashMap<_, _> = scene
            .elements
            .iter()
            .filter(|element| updated.contains(&element.id))
            .filter_map(|element| {
                Some((
                    element.id,
                    [
                        element.connector_position(0)?,
                        element.connector_position(1)?,
                        element.connector_position(2)?,
                        element.connector_position(3)?,
                    ],
                ))
            })
            .collect();
        for element in &mut scene.elements {
            let segment = match &mut element.kind {
                ElementKind::Line(segment) | ElementKind::Arrow(segment) => segment,
                _ => continue,
            };
            let mut touched = detached.contains(&element.id);
            if let Some(anchor) = segment.start_anchor {
                if deleted.contains(&anchor.element_id) {
                    return Err("delete attached edges explicitly or pass detach: true".into());
                }
                if let Some(p) = positions
                    .get(&anchor.element_id)
                    .and_then(|sides| sides.get(anchor.connector))
                {
                    touched = true;
                    [segment.x1, segment.y1] = *p;
                }
            }
            if let Some(anchor) = segment.end_anchor {
                if deleted.contains(&anchor.element_id) {
                    return Err("delete attached edges explicitly or pass detach: true".into());
                }
                if let Some(p) = positions
                    .get(&anchor.element_id)
                    .and_then(|sides| sides.get(anchor.connector))
                {
                    touched = true;
                    [segment.x2, segment.y2] = *p;
                }
            }
            if touched && !valid_segment([segment.x1, segment.y1], [segment.x2, segment.y2]) {
                return Err(format!(
                    "connector el_{} needs distinct, bounded endpoints",
                    element.id
                ));
            }
        }
        Ok(AppliedPatch {
            references: references
                .into_iter()
                .filter(|(_, id)| !deleted.contains(id))
                .map(|(key, id)| (key, format!("el_{id}")))
                .collect(),
            order_subjects: placements
                .iter()
                .map(|placement| placement.element)
                .collect(),
            placements: placements
                .into_iter()
                .filter(|placement| {
                    !deleted.contains(&placement.element) && !deleted.contains(&placement.neighbor)
                })
                .collect(),
        })
    }
}

pub(crate) fn text_replacement_fits(
    scene: &Scene,
    id: &str,
    region: Region,
    font: &gpui_whiteboard::Font,
) -> bool {
    let Ok(id) = parse_element_id(id) else {
        return false;
    };
    scene.elements.iter().any(|element| {
        element.id == id
            && matches!(element.kind, ElementKind::Text(_))
            && element.styles.is_empty()
            && region.contains_edges(element.measured_world_bounds(font))
    }) && !scene.elements.iter().any(|element| {
        let (ElementKind::Line(segment) | ElementKind::Arrow(segment)) = element.kind else {
            return false;
        };
        [segment.start_anchor, segment.end_anchor]
            .into_iter()
            .flatten()
            .any(|anchor| anchor.element_id == id)
    })
}

fn valid_coordinate(n: f32) -> bool {
    n.is_finite() && n.abs() <= MAX_COORDINATE
}
fn valid_text(text: &str) -> bool {
    text.len() <= MAX_TEXT_BYTES
}

impl Rect {
    fn apply(&self, width: f32, old_rotation: f32) -> Result<BoxGeom, &'static str> {
        let rotation = self.rotation.unwrap_or(old_rotation);
        if ![self.x, self.y, self.x + self.width, self.y + self.height]
            .into_iter()
            .all(valid_coordinate)
            || !rotation.is_finite()
            || self.width <= 0.
            || self.height <= 0.
            || self.x + self.width <= self.x
            || self.y + self.height <= self.y
        {
            return Err("bounds must have finite bounded coordinates and positive extents");
        }
        Ok(BoxGeom {
            x: self.x,
            y: self.y,
            w: self.width,
            h: self.height,
            width,
            rotation,
        })
    }
}

fn element(kind: ElementKind, label: Option<String>) -> Element {
    Element {
        id: 0,
        kind,
        stroke: None,
        fill: None,
        label,
        label_color: None,
        styles: Vec::new(),
        mindmap: None,
    }
}

impl NewElement {
    fn build(&self) -> Result<Element, &'static str> {
        let (make_box, bounds, label): (fn(BoxGeom) -> ElementKind, _, _) = match self {
            Self::Rect { bounds, label } => (ElementKind::Rect, bounds, label),
            Self::Ellipse { bounds, label } => (ElementKind::Ellipse, bounds, label),
            Self::Diamond { bounds, label } => (ElementKind::Diamond, bounds, label),
            Self::Triangle { bounds, label } => (ElementKind::Triangle, bounds, label),
            Self::RoundRect { bounds, label } => (ElementKind::RoundRect, bounds, label),
            Self::Star { bounds, label } => (ElementKind::Star, bounds, label),
            Self::Hexagon { bounds, label } => (ElementKind::Hexagon, bounds, label),
            Self::Text { x, y, text, size } => {
                if !valid_coordinate(*x)
                    || !valid_coordinate(*y)
                    || !(1. ..=512.).contains(size)
                    || !valid_text(text)
                {
                    return Err(
                        "text needs a bounded origin, size from 1 to 512, and at most 16 KiB",
                    );
                }
                return Ok(element(
                    ElementKind::Text(TextGeom {
                        x: *x,
                        y: *y,
                        content: text.clone(),
                        size: *size,
                        rotation: 0.,
                        measured_w: 0.,
                        measured_h: 0.,
                    }),
                    None,
                ));
            }
            Self::Line { from, to } | Self::Arrow { from, to } => {
                let segment = segment(*from, *to, None, None, false)?;
                let kind = if matches!(self, Self::Line { .. }) {
                    ElementKind::Line(segment)
                } else {
                    ElementKind::Arrow(segment)
                };
                return Ok(element(kind, None));
            }
        };
        if label.as_deref().is_some_and(|label| !valid_text(label)) {
            return Err("labels must be at most 16 KiB");
        }
        Ok(element(make_box(bounds.apply(2., 0.)?), label.clone()))
    }
}

fn segment(
    from: [f32; 2],
    to: [f32; 2],
    start_anchor: Option<SegmentAnchor>,
    end_anchor: Option<SegmentAnchor>,
    dashed: bool,
) -> Result<SegGeom, &'static str> {
    if !from.into_iter().chain(to).all(valid_coordinate) || from == to {
        return Err("segment endpoints must be distinct bounded positions");
    }
    Ok(SegGeom {
        x1: from[0],
        y1: from[1],
        x2: to[0],
        y2: to[1],
        width: 2.,
        style: if dashed {
            SegmentStyle::Dashed
        } else {
            SegmentStyle::Solid
        },
        start_anchor,
        end_anchor,
    })
}

fn valid_reference(alias: &str) -> bool {
    !alias.is_empty()
        && alias.len() <= 64
        && alias
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
}

fn insert(
    scene: &mut Scene,
    refs: &mut HashMap<String, u64>,
    reference: Option<&str>,
    mut element: Element,
) -> Result<u64, &'static str> {
    if reference.is_some_and(|alias| !valid_reference(alias) || refs.contains_key(alias)) {
        return Err("use unique references of 1–64 letters, digits, underscores or hyphens");
    }
    let highest = scene
        .elements
        .iter()
        .map(|e| e.id)
        .max()
        .map_or(0, |id| id.saturating_add(1));
    element.id = scene.next_element_id.max(highest);
    scene.next_element_id = element
        .id
        .checked_add(1)
        .ok_or("Whiteboard element IDs are exhausted")?;
    if let Some(reference) = reference {
        refs.insert(reference.to_owned(), element.id);
    }
    let id = element.id;
    scene.elements.push(element);
    Ok(id)
}

impl Endpoint {
    fn name(&self) -> &str {
        match self {
            Self::Existing { id, .. } => id,
            Self::Created { reference, .. } => reference,
        }
    }

    fn existing_id(&self) -> Option<&str> {
        match self {
            Self::Existing { id, .. } => Some(id),
            Self::Created { .. } => None,
        }
    }
}

fn parse_element_id(id: &str) -> Result<u64, &'static str> {
    id.strip_prefix("el_")
        .and_then(|id| id.parse().ok())
        .ok_or("use a Whiteboard element ID from sp whiteboard inspect")
}

fn endpoint(
    scene: &Scene,
    refs: &HashMap<String, u64>,
    endpoint: &Endpoint,
) -> Result<(SegmentAnchor, [f32; 2]), &'static str> {
    let (element_id, side) = match endpoint {
        Endpoint::Existing { id, side } => (parse_element_id(id)?, *side),
        Endpoint::Created { reference, side } => (
            *refs
                .get(reference)
                .ok_or("connector reference must identify an earlier create in this patch")?,
            *side,
        ),
    };
    let connector = match side {
        Side::Top => 0,
        Side::Right => 1,
        Side::Bottom => 2,
        Side::Left => 3,
    };
    let position = scene
        .elements
        .iter()
        .find(|element| element.id == element_id)
        .and_then(|element| element.connector_position(connector))
        .ok_or("connector target is missing or has no native anchors")?;
    Ok((
        SegmentAnchor {
            element_id,
            connector,
        },
        position,
    ))
}

fn connect(
    scene: &mut Scene,
    refs: &mut HashMap<String, u64>,
    reference: Option<&str>,
    from: &Endpoint,
    to: &Endpoint,
    dashed: bool,
) -> Result<u64, &'static str> {
    let (start, from) = endpoint(scene, refs, from)?;
    let (end, to) = endpoint(scene, refs, to)?;
    let line = segment(from, to, Some(start), Some(end), dashed)?;
    insert(
        scene,
        refs,
        reference,
        element(ElementKind::Arrow(line), None),
    )
}

fn position(scene: &Scene, id: &str) -> Result<usize, &'static str> {
    let id = parse_element_id(id)?;
    scene
        .elements
        .iter()
        .position(|e| e.id == id)
        .ok_or("element does not exist on this Whiteboard")
}

fn find_mut<'a>(scene: &'a mut Scene, id: &str) -> Result<&'a mut Element, &'static str> {
    let index = position(scene, id)?;
    Ok(&mut scene.elements[index])
}

fn valid_segment(from: [f32; 2], to: [f32; 2]) -> bool {
    from != to && from.into_iter().chain(to).all(valid_coordinate)
}

fn delete(
    scene: &mut Scene,
    id: &str,
    detach: bool,
    deleted: &mut Vec<u64>,
    detached: &mut std::collections::HashSet<u64>,
) -> Result<(), &'static str> {
    let index = position(scene, id)?;
    let removed = scene.elements.remove(index);
    let id = removed.id;
    deleted.push(id);
    if detach {
        for element in &mut scene.elements {
            if let ElementKind::Line(line) | ElementKind::Arrow(line) = &mut element.kind {
                for (anchor, x, y) in [
                    (&mut line.start_anchor, &mut line.x1, &mut line.y1),
                    (&mut line.end_anchor, &mut line.x2, &mut line.y2),
                ] {
                    if let Some(existing) = anchor.filter(|anchor| anchor.element_id == id) {
                        if let Some([new_x, new_y]) = removed.connector_position(existing.connector)
                        {
                            (*x, *y) = (new_x, new_y);
                        }
                        *anchor = None;
                        detached.insert(element.id);
                    }
                }
            }
        }
    }
    Ok(())
}

fn reorder(
    scene: &mut Scene,
    id: &str,
    target: &Reorder,
) -> Result<RelativePlacement, &'static str> {
    let element = parse_element_id(id)?;
    let (before, to) = match target {
        Reorder::Before { before } => (true, parse_element_id(before)?),
        Reorder::After { after } => (false, parse_element_id(after)?),
    };
    let placement = RelativePlacement {
        element,
        neighbor: to,
        before,
    };
    placement
        .apply(&mut scene.elements)
        .then_some(placement)
        .ok_or("relative placement requires two distinct existing elements")
}

impl Update {
    fn apply(&self, element: &mut Element) -> Result<(), &'static str> {
        if let Some(change) = &self.stroke {
            change.apply(&mut element.stroke);
        }
        let geometry = match &mut element.kind {
            ElementKind::Rect(g)
            | ElementKind::Ellipse(g)
            | ElementKind::Diamond(g)
            | ElementKind::Triangle(g)
            | ElementKind::RoundRect(g)
            | ElementKind::Star(g)
            | ElementKind::Hexagon(g) => Some(g),
            _ => None,
        };
        if let Some(bounds) = &self.bounds {
            let geometry = geometry.ok_or("bounds can only be set on a native box shape")?;
            *geometry = bounds.apply(geometry.width, geometry.rotation)?;
        } else if (self.fill.is_some() || self.label.is_some()) && geometry.is_none() {
            return Err("fill and label can only be edited on a native box shape");
        }
        if let Some(change) = &self.fill {
            change.apply(&mut element.fill);
        }
        if let Some(change) = &self.label {
            if matches!(change, Change::Set(label) if !valid_text(label)) {
                return Err("labels must be at most 16 KiB");
            }
            change.apply(&mut element.label);
            element.styles.clear();
        }
        if let Some(text) = &self.text {
            let ElementKind::Text(geometry) = &mut element.kind else {
                return Err("text can only be edited on a native text element");
            };
            if !valid_text(text) {
                return Err("text must be at most 16 KiB");
            }
            geometry.content.clone_from(text);
            geometry.measured_w = 0.;
            geometry.measured_h = 0.;
            element.styles.clear();
        }
        if let Some(styles) = &self.styles {
            let text = match &element.kind {
                ElementKind::Text(geometry) => geometry.content.as_str(),
                ElementKind::Rect(_)
                | ElementKind::Ellipse(_)
                | ElementKind::Diamond(_)
                | ElementKind::Triangle(_)
                | ElementKind::RoundRect(_)
                | ElementKind::Star(_)
                | ElementKind::Hexagon(_) => element.label.as_deref().unwrap_or_default(),
                _ => return Err("styles can only be set on native text or shape labels"),
            };
            let mut previous_end = 0;
            let mut spans = Vec::with_capacity(styles.len());
            for run in styles {
                if run.start < previous_end
                    || run.end <= run.start
                    || !text.is_char_boundary(run.start)
                    || !text.is_char_boundary(run.end)
                {
                    return Err(
                        "style ranges must be sorted, non-overlapping UTF-8 byte ranges within the text",
                    );
                }
                previous_end = run.end;
                let style = RunStyle::from(run.style);
                if style != RunStyle::default() {
                    spans.push(StyleSpan {
                        start: run.start,
                        end: run.end,
                        style,
                    });
                }
            }
            element.styles = spans;
        }
        Ok(())
    }
}
