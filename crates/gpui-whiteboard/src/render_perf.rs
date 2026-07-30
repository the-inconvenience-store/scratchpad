use std::collections::HashMap;

use crate::{Scene, bbox};

/// World-space viewport used to skip elements that cannot affect the current
/// canvas. The screen-space margin keeps strokes, arrowheads, and handles from
/// popping at an edge while panning.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct WorldViewport {
    left: f32,
    top: f32,
    right: f32,
    bottom: f32,
}

impl WorldViewport {
    pub(crate) fn from_canvas(
        width_px: f32,
        height_px: f32,
        camera_x: f32,
        camera_y: f32,
        zoom: f32,
        margin_px: f32,
    ) -> Option<Self> {
        if width_px <= 1.0 || height_px <= 1.0 || !zoom.is_finite() || zoom <= 0.0 {
            return None;
        }
        let margin = margin_px.max(0.0) / zoom;
        Some(Self {
            left: camera_x - margin,
            top: camera_y - margin,
            right: camera_x + width_px / zoom + margin,
            bottom: camera_y + height_px / zoom + margin,
        })
    }

    pub(crate) fn intersects(self, bounds: (f32, f32, f32, f32)) -> bool {
        let (left, top, right, bottom) = bounds;
        right >= self.left && left <= self.right && bottom >= self.top && top <= self.bottom
    }
}

const SPATIAL_CELL_SIZE: f32 = 512.0;
const LINEAR_SCAN_LIMIT: usize = 256;
const MAX_ELEMENT_CELLS: i64 = 64;
const MAX_QUERY_CELLS: i64 = 4_096;

/// Retained uniform-grid index over element bounds. Results are returned in
/// scene order so querying never changes the board's z-order.
#[derive(Default)]
pub(crate) struct SceneSpatialIndex {
    bounds: Vec<(f32, f32, f32, f32)>,
    buckets: HashMap<(i32, i32), Vec<usize>>,
    oversized: Vec<usize>,
}

impl SceneSpatialIndex {
    pub(crate) fn rebuild(&mut self, scene: &Scene) {
        self.bounds.clear();
        self.buckets.clear();
        self.oversized.clear();
        self.bounds.reserve(scene.elements.len());

        for (index, element) in scene.elements.iter().enumerate() {
            let bounds = bbox(&element.kind);
            self.bounds.push(bounds);
            let (left, top, right, bottom) = cell_span(bounds);
            let cell_count =
                i64::from(right - left + 1).saturating_mul(i64::from(bottom - top + 1));
            if cell_count > MAX_ELEMENT_CELLS {
                self.oversized.push(index);
                continue;
            }
            for y in top..=bottom {
                for x in left..=right {
                    self.buckets.entry((x, y)).or_default().push(index);
                }
            }
        }
    }

    pub(crate) fn visible_indices(&self, viewport: Option<WorldViewport>) -> Vec<usize> {
        let Some(viewport) = viewport else {
            return (0..self.bounds.len()).collect();
        };
        if self.bounds.len() <= LINEAR_SCAN_LIMIT {
            return self
                .bounds
                .iter()
                .enumerate()
                .filter_map(|(index, bounds)| viewport.intersects(*bounds).then_some(index))
                .collect();
        }

        let query_bounds = (viewport.left, viewport.top, viewport.right, viewport.bottom);
        let (left, top, right, bottom) = cell_span(query_bounds);
        let cell_count = i64::from(right - left + 1).saturating_mul(i64::from(bottom - top + 1));
        if cell_count > MAX_QUERY_CELLS {
            return self
                .bounds
                .iter()
                .enumerate()
                .filter_map(|(index, bounds)| viewport.intersects(*bounds).then_some(index))
                .collect();
        }

        let mut candidates = Vec::new();
        candidates.extend(self.oversized.iter().copied());
        for y in top..=bottom {
            for x in left..=right {
                if let Some(indices) = self.buckets.get(&(x, y)) {
                    candidates.extend(indices.iter().copied());
                }
            }
        }
        candidates.sort_unstable();
        candidates.dedup();
        candidates.retain(|index| {
            self.bounds
                .get(*index)
                .is_some_and(|bounds| viewport.intersects(*bounds))
        });
        candidates
    }
}

fn cell_span(bounds: (f32, f32, f32, f32)) -> (i32, i32, i32, i32) {
    let finite_cell = |value: f32| {
        if value.is_finite() {
            (value / SPATIAL_CELL_SIZE)
                .floor()
                .clamp(i32::MIN as f32, i32::MAX as f32) as i32
        } else {
            0
        }
    };
    let left = finite_cell(bounds.0.min(bounds.2));
    let top = finite_cell(bounds.1.min(bounds.3));
    let right = finite_cell(bounds.0.max(bounds.2));
    let bottom = finite_cell(bounds.1.max(bounds.3));
    (left, top, right, bottom)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BoxGeom, Element, ElementKind};

    fn rect(id: u64, x: f32, y: f32, w: f32, h: f32) -> Element {
        Element {
            id,
            kind: ElementKind::Rect(BoxGeom {
                x,
                y,
                w,
                h,
                width: 1.0,
                rotation: 0.0,
            }),
            stroke: None,
            fill: None,
            label: None,
            label_color: None,
            styles: Vec::new(),
            mindmap: None,
        }
    }

    #[test]
    fn viewport_converts_screen_margin_to_world_units() {
        let viewport = WorldViewport::from_canvas(800.0, 600.0, 100.0, 200.0, 2.0, 80.0)
            .expect("valid viewport");

        assert!(viewport.intersects((60.0, 160.0, 61.0, 161.0)));
        assert!(viewport.intersects((539.0, 539.0, 540.0, 540.0)));
        assert!(!viewport.intersects((40.0, 100.0, 50.0, 150.0)));
        assert!(!viewport.intersects((541.0, 541.0, 600.0, 600.0)));
    }

    #[test]
    fn unknown_canvas_size_disables_culling_for_first_paint() {
        assert_eq!(
            WorldViewport::from_canvas(0.0, 600.0, 0.0, 0.0, 1.0, 80.0),
            None
        );
        assert_eq!(
            WorldViewport::from_canvas(800.0, 0.0, 0.0, 0.0, 1.0, 80.0),
            None
        );
    }

    #[test]
    fn spatial_query_preserves_scene_order_and_culls_sparse_elements() {
        let scene = Scene {
            elements: vec![
                rect(1, 5_000.0, 5_000.0, 20.0, 20.0),
                rect(2, 20.0, 20.0, 20.0, 20.0),
                rect(3, 40.0, 40.0, 20.0, 20.0),
            ],
            ..Scene::default()
        };
        let mut index = SceneSpatialIndex::default();
        index.rebuild(&scene);
        let viewport = WorldViewport::from_canvas(100.0, 100.0, 0.0, 0.0, 1.0, 0.0);

        assert_eq!(index.visible_indices(viewport), vec![1, 2]);
    }

    #[test]
    fn spatial_query_keeps_oversized_elements_that_cross_the_viewport() {
        let mut elements = (0..LINEAR_SCAN_LIMIT)
            .map(|index| rect(index as u64, 10_000.0 + index as f32, 10_000.0, 1.0, 1.0))
            .collect::<Vec<_>>();
        elements.push(rect(999, -10_000.0, -10_000.0, 20_100.0, 20_100.0));
        let scene = Scene {
            elements,
            ..Scene::default()
        };
        let mut index = SceneSpatialIndex::default();
        index.rebuild(&scene);
        let viewport = WorldViewport::from_canvas(100.0, 100.0, 0.0, 0.0, 1.0, 0.0);

        assert_eq!(index.visible_indices(viewport), vec![LINEAR_SCAN_LIMIT]);
    }
}
