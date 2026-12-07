use std::{collections::BTreeMap, sync::Arc};

use gpui_whiteboard::{Element, Font, LayoutFootprint};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::whiteboard_apply::ScopeFence;

const WARNING_LIMIT: usize = 64;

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
        records.retain(|_, (before, after)| {
            before.is_some_and(Element::participates_in_layout)
                || after.is_some_and(Element::participates_in_layout)
        });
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
                let footprint = |element: &Element| {
                    let footprint = element.layout_footprint(font)?;
                    scope
                        .is_none_or(|scope| {
                            footprint.lies_within(|bounds| scope.region.contains_edges(bounds))
                        })
                        .then_some(footprint)
                };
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
        let collides = |left: &Option<LayoutFootprint>, right: &Option<LayoutFootprint>| {
            left.as_ref()
                .zip(right.as_ref())
                .is_some_and(|(left, right)| left.overlaps_text(right))
        };
        // A changed footprint is compared with every neighbor, not just other
        // changed records. Visit pairs with two changed footprints only once.
        for (id, before, after) in &elements {
            if before == after {
                continue;
            }
            for (other, old, new) in &elements {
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
