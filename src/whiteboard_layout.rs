use std::{collections::BTreeMap, sync::Arc};

use gpui_whiteboard::{Element, Font};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::whiteboard_apply::ScopeFence;

const WARNING_LIMIT: usize = 64;

type Bounds = (f32, f32, f32, f32);

#[derive(Default, Serialize, Deserialize, JsonSchema)]
pub(crate) struct LayoutDelta {
    introduced: Vec<LayoutWarning>,
    resolved: Vec<LayoutWarning>,
    truncated: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
struct LayoutWarning {
    code: WarningCode,
    elements: [String; 2],
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum WarningCode {
    TextOverlap,
}

#[derive(Clone, Copy, PartialEq)]
struct Footprint {
    body: Bounds,
    text: Option<Bounds>,
}

impl Footprint {
    fn new(element: &Element, font: &Font, scope: Option<&ScopeFence>) -> Option<Self> {
        let (body, text) = element.layout_footprint(font)?;
        if scope.is_some_and(|scope| {
            !scope.region.contains_edges(body)
                || text.is_some_and(|text| !scope.region.contains_edges(text))
        }) {
            return None;
        }
        Some(Self { body, text })
    }

    fn collides(self, other: Self) -> bool {
        self.text.is_some_and(|text| intersects(text, other.body))
            || other.text.is_some_and(|text| intersects(text, self.body))
    }
}

fn intersects((ax, ay, ar, ab): Bounds, (bx, by, br, bb): Bounds) -> bool {
    ar.min(br) > ax.max(bx) && ab.min(bb) > ay.max(by)
}

impl LayoutDelta {
    pub(crate) fn between(
        before: &[Arc<Element>],
        after: &[Arc<Element>],
        scope: Option<&ScopeFence>,
    ) -> Self {
        let mut records = BTreeMap::new();
        for element in before {
            records.entry(element.id).or_insert((None, None)).0 = Some(element.as_ref());
        }
        for element in after {
            records.entry(element.id).or_insert((None, None)).1 = Some(element.as_ref());
        }
        let equal = |before: Option<&Element>, after: Option<&Element>| {
            before
                .zip(after)
                .is_some_and(|(old, new)| old.content_eq(new))
        };
        if records
            .values()
            .all(|&(before, after)| equal(before, after))
        {
            return Self::default();
        }
        let default_font;
        let font = if let Some(scope) = scope {
            &scope.font
        } else {
            default_font = Font::default();
            &default_font
        };
        let elements: Vec<_> = records
            .into_iter()
            .filter_map(|(id, (before, after))| {
                let footprint = |element: &Element| Footprint::new(element, font, scope);
                let old = before.and_then(footprint);
                let new = if equal(before, after) {
                    old
                } else {
                    after.and_then(footprint)
                };
                (old.is_some() || new.is_some()).then_some((id, old, new))
            })
            .collect();
        let mut result = Self::default();
        let collides = |left: Option<Footprint>, right: Option<Footprint>| {
            left.zip(right)
                .is_some_and(|(left, right)| left.collides(right))
        };
        // A changed footprint is compared with every neighbor, not just other
        // changed records. Visit pairs with two changed footprints only once.
        for &(id, before, after) in &elements {
            if before == after {
                continue;
            }
            for &(other, old, new) in &elements {
                if other == id || (other < id && old != new) {
                    continue;
                }
                let warnings = match (collides(before, old), collides(after, new)) {
                    (false, true) => &mut result.introduced,
                    (true, false) => &mut result.resolved,
                    _ => continue,
                };
                if warnings.len() == WARNING_LIMIT {
                    result.truncated = true;
                    continue;
                }
                warnings.push(LayoutWarning {
                    code: WarningCode::TextOverlap,
                    elements: [id.min(other), id.max(other)].map(|id| format!("el_{id}")),
                });
            }
        }
        result
    }
}
