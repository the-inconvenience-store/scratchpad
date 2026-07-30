use std::{
    cell::RefCell,
    collections::BTreeMap,
    panic,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::{
    AnyElement, App, AppContext as _, BenchAppContext, Bounds, Context, Element as GpuiElement,
    ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId, Pixels, Render,
    StyleRefinement, Styled as _, Window, rgb,
};
use gpui_whiteboard::{
    BoardThumbnailView, BoxGeom, Camera, Element as SceneElement, ElementKind,
    LocalThumbnailSnapshot, Scene, SegGeom, SegmentStyle, Stroke, TextGeom, WhiteboardStyle,
    WhiteboardStyleFn, WhiteboardView,
};

#[derive(Default)]
struct PhaseSamples {
    layout: Vec<Duration>,
    prepaint: Vec<Duration>,
    paint: Vec<Duration>,
}

impl PhaseSamples {
    fn append(&mut self, mut other: Self) {
        self.layout.append(&mut other.layout);
        self.prepaint.append(&mut other.prepaint);
        self.paint.append(&mut other.paint);
    }

    fn print(&self, mode: &str, element_count: usize) {
        eprintln!(
            "Whiteboard GPUI phase report (all observed iterations): \
             {mode}, {element_count} elements"
        );
        print_phase("layout", &self.layout);
        print_phase("prepaint", &self.prepaint);
        print_phase("paint", &self.paint);
    }
}

thread_local! {
    static AGGREGATE_SAMPLES: RefCell<BTreeMap<(&'static str, usize), PhaseSamples>> =
        RefCell::new(BTreeMap::new());
}

fn aggregate_samples(mode: &'static str, element_count: usize, samples: PhaseSamples) {
    AGGREGATE_SAMPLES.with_borrow_mut(|aggregate| {
        aggregate
            .entry((mode, element_count))
            .or_default()
            .append(samples);
    });
}

fn print_aggregate_samples(mode: &'static str) {
    AGGREGATE_SAMPLES.with_borrow_mut(|aggregate| {
        for ((sample_mode, element_count), samples) in aggregate.iter() {
            if *sample_mode == mode {
                samples.print(mode, *element_count);
            }
        }
        aggregate.retain(|(sample_mode, _), _| *sample_mode != mode);
    });
}

fn print_phase(name: &str, samples: &[Duration]) {
    if samples.is_empty() {
        return;
    }
    let mut nanos = samples.iter().map(Duration::as_nanos).collect::<Vec<_>>();
    nanos.sort_unstable();
    let percentile = |quantile: f64| {
        let index = ((nanos.len() - 1) as f64 * quantile).round() as usize;
        Duration::from_nanos(nanos[index].min(u64::MAX as u128) as u64)
    };
    let mean = nanos.iter().sum::<u128>() / nanos.len() as u128;
    eprintln!(
        "  {name}: samples {}, mean {}, p50 {}, p95 {}, p99 {}, max {}",
        nanos.len(),
        format_duration(Duration::from_nanos(mean.min(u64::MAX as u128) as u64)),
        format_duration(percentile(0.50)),
        format_duration(percentile(0.95)),
        format_duration(percentile(0.99)),
        format_duration(percentile(1.0)),
    );
}

fn format_duration(duration: Duration) -> String {
    format!("{:.3}ms", duration.as_secs_f64() * 1_000.0)
}

struct MeasuredElement {
    inner: AnyElement,
    samples: Rc<RefCell<PhaseSamples>>,
}

impl IntoElement for MeasuredElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl GpuiElement for MeasuredElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let started = Instant::now();
        let layout_id = self.inner.request_layout(window, cx);
        self.samples.borrow_mut().layout.push(started.elapsed());
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        self.inner.prepaint(window, cx);
        self.samples.borrow_mut().prepaint.push(started.elapsed());
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let started = Instant::now();
        self.inner.paint(window, cx);
        self.samples.borrow_mut().paint.push(started.elapsed());
    }
}

struct MeasuredView<V> {
    child: gpui::Entity<V>,
    samples: Rc<RefCell<PhaseSamples>>,
}

struct MeasuredCachedView<V> {
    child: gpui::Entity<V>,
    samples: Rc<RefCell<PhaseSamples>>,
}

impl<V> Render for MeasuredCachedView<V>
where
    V: Render,
{
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        MeasuredElement {
            inner: self
                .child
                .clone()
                .cached(StyleRefinement::default().size_full())
                .into_any_element(),
            samples: self.samples.clone(),
        }
    }
}

impl<V> Render for MeasuredView<V>
where
    V: Render,
{
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        MeasuredElement {
            inner: self.child.clone().into_any_element(),
            samples: self.samples.clone(),
        }
    }
}

#[gpui::bench(
    inputs = element_counts(),
    group = "Whiteboard edit GPU frame",
    input_name = "elements",
    sample_size = 20,
    fps = 120
)]
fn whiteboard_edit_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let scene = dense_scene(*element_count);
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board = cx.new(|cx| WhiteboardView::new(scene, benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, _, cx| cx.notify());
    let samples = std::mem::take(&mut *samples.borrow_mut());
    aggregate_samples("edit", *element_count, samples);
}

#[gpui::bench(
    inputs = element_counts(),
    group = "Whiteboard preview GPU frame",
    input_name = "elements",
    sample_size = 20,
    fps = 120
)]
fn whiteboard_preview_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let snapshot =
        LocalThumbnailSnapshot::for_scene_all_content(dense_scene(*element_count), 960.0, 540.0);
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let preview = cx.new(|_| BoardThumbnailView::new(snapshot, benchmark_style()));
        window.replace_root(cx, |_, _| MeasuredCachedView {
            child: preview,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, _, cx| cx.notify());
    let samples = std::mem::take(&mut *samples.borrow_mut());
    aggregate_samples("preview", *element_count, samples);
}

#[gpui::bench(
    inputs = element_counts(),
    group = "Whiteboard cold preview GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_cold_preview_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let snapshot =
        LocalThumbnailSnapshot::for_scene_all_content(dense_scene(*element_count), 960.0, 540.0);
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let preview = cx.new(|_| BoardThumbnailView::new(snapshot, benchmark_style()));
        window.replace_root(cx, |_, _| MeasuredCachedView {
            child: preview,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |view, _, cx| {
        view.child.update(cx, |_, cx| cx.notify());
    });
    aggregate_samples(
        "cold-preview",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = mixed_element_counts(),
    group = "Whiteboard mixed edit GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_mixed_edit_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board =
            cx.new(|cx| WhiteboardView::new(mixed_scene(*element_count), benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, _, cx| cx.notify());
    aggregate_samples(
        "mixed",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = sparse_element_counts(),
    group = "Whiteboard sparse edit GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_sparse_edit_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board =
            cx.new(|cx| WhiteboardView::new(sparse_scene(*element_count), benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, _, cx| cx.notify());
    aggregate_samples(
        "sparse",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = mixed_element_counts(),
    group = "Whiteboard zoomed detail GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_zoomed_detail_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let mut scene = mixed_scene(*element_count);
    scene.camera = Camera {
        x: 0.0,
        y: 0.0,
        zoom: 0.1,
    };
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board = cx.new(|cx| WhiteboardView::new(scene, benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, _, cx| cx.notify());
    aggregate_samples(
        "zoomed-detail",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = camera_element_counts(),
    group = "Whiteboard camera change GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_camera_change_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let zoom_in = Rc::new(std::cell::Cell::new(true));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board =
            cx.new(|cx| WhiteboardView::new(mixed_scene(*element_count), benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, move |view, _, cx| {
        let zoom_in_now = zoom_in.replace(!zoom_in.get());
        view.child.update(cx, |board, cx| {
            if zoom_in_now {
                board.zoom_in(cx);
            } else {
                board.zoom_out(cx);
            }
        });
    });
    aggregate_samples(
        "camera-change",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = camera_element_counts(),
    group = "Whiteboard pan GPU frame",
    input_name = "elements",
    sample_size = 15,
    fps = 120
)]
fn whiteboard_pan_frame_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let forward = Rc::new(std::cell::Cell::new(true));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board =
            cx.new(|cx| WhiteboardView::new(mixed_scene(*element_count), benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, move |view, _, cx| {
        let direction = if forward.replace(!forward.get()) {
            1.0
        } else {
            -1.0
        };
        view.child.update(cx, |board, cx| {
            board.pan_by(8.0 * direction, -6.0 * direction, cx);
        });
    });
    aggregate_samples(
        "pan",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = completion_element_counts(),
    group = "Whiteboard GPU completion readback",
    input_name = "elements",
    sample_size = 10,
    fps = 120
)]
fn whiteboard_gpu_completion_benchmark(element_count: &usize, cx: &mut BenchAppContext) {
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let mut window = cx.add_empty_window();
    let root = window.update(|window, cx| {
        let board =
            cx.new(|cx| WhiteboardView::new(mixed_scene(*element_count), benchmark_style(), cx));
        window.replace_root(cx, |_, _| MeasuredView {
            child: board,
            samples: samples.clone(),
        })
    });

    cx.bench_renderer(root, |_, window, cx| {
        // GPUI's regular headless present measures real Metal submission but
        // intentionally does not wait for completion. Reading the prior frame
        // back forces completion and gives us a conservative end-to-end GPU
        // latency measure (completion + transfer), then this iteration submits
        // the next frame as usual.
        let _completed_frame = window.render_to_image();
        cx.notify();
    });
    aggregate_samples(
        "gpu-completion",
        *element_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

fn dense_scene(element_count: usize) -> Scene {
    let columns = (element_count as f64).sqrt().ceil().max(1.0) as usize;
    let elements = (0..element_count)
        .map(|index| {
            let column = index % columns;
            let row = index / columns;
            SceneElement {
                id: index as u64 + 1,
                kind: ElementKind::Rect(BoxGeom {
                    x: column as f32 * 18.0,
                    y: row as f32 * 18.0,
                    w: 12.0,
                    h: 12.0,
                    width: 1.0,
                    rotation: 0.0,
                }),
                stroke: None,
                fill: Some(0x5A8DEE55),
                label: None,
                label_color: None,
                styles: Vec::new(),
                mindmap: None,
            }
        })
        .collect();
    Scene {
        elements,
        ..Scene::default()
    }
}

fn mixed_scene(element_count: usize) -> Scene {
    let columns = (element_count as f64).sqrt().ceil().max(1.0) as usize;
    let elements = (0..element_count)
        .map(|index| {
            let column = index % columns;
            let row = index / columns;
            let x = column as f32 * 72.0;
            let y = row as f32 * 54.0;
            let kind = match index % 6 {
                0 => ElementKind::Rect(box_geom(x, y)),
                1 => ElementKind::Ellipse(box_geom(x, y)),
                2 => ElementKind::RoundRect(box_geom(x, y)),
                3 => ElementKind::Draw(Stroke {
                    points: (0..48)
                        .map(|point| {
                            let dx = point as f32;
                            [x + dx, y + (dx * 0.35).sin() * 12.0 + 18.0]
                        })
                        .collect(),
                    width: 2.0,
                }),
                4 => ElementKind::Text(TextGeom {
                    x,
                    y,
                    content: format!("Node {index} = 42"),
                    size: 16.0,
                    rotation: 0.0,
                    measured_w: 0.0,
                    measured_h: 0.0,
                }),
                _ => ElementKind::Arrow(SegGeom {
                    x1: x,
                    y1: y,
                    x2: x + 48.0,
                    y2: y + 32.0,
                    width: 2.0,
                    style: SegmentStyle::Solid,
                    start_anchor: None,
                    end_anchor: None,
                }),
            };
            SceneElement {
                id: index as u64 + 1,
                kind,
                stroke: None,
                fill: (index % 6 < 3).then_some(0x5A8DEE55),
                label: None,
                label_color: None,
                styles: Vec::new(),
                mindmap: None,
            }
        })
        .collect();
    Scene {
        elements,
        ..Scene::default()
    }
}

fn sparse_scene(element_count: usize) -> Scene {
    let elements = (0..element_count)
        .map(|index| SceneElement {
            id: index as u64 + 1,
            kind: ElementKind::Rect(box_geom(index as f32 * 1_000.0, index as f32 * 1_000.0)),
            stroke: None,
            fill: Some(0x5A8DEE55),
            label: None,
            label_color: None,
            styles: Vec::new(),
            mindmap: None,
        })
        .collect();
    Scene {
        elements,
        ..Scene::default()
    }
}

fn box_geom(x: f32, y: f32) -> BoxGeom {
    BoxGeom {
        x,
        y,
        w: 48.0,
        h: 32.0,
        width: 1.0,
        rotation: 0.0,
    }
}

fn benchmark_style() -> WhiteboardStyleFn {
    Rc::new(|| WhiteboardStyle {
        bg: rgb(0x181A1F).into(),
        grid: rgb(0x343842).into(),
        text: rgb(0xA9AFBC).into(),
        ink: rgb(0xE5E9F0).into(),
        panel: rgb(0x242832).into(),
        panel_strong: rgb(0x242832).into(),
        accent: rgb(0x5A8DEE).into(),
        selection: rgb(0x5A8DEE).into(),
        swatches: Vec::new(),
    })
}

fn element_counts() -> Vec<usize> {
    vec![100, 1_000, 5_000]
}

fn mixed_element_counts() -> Vec<usize> {
    vec![100, 1_000]
}

fn sparse_element_counts() -> Vec<usize> {
    vec![10_000]
}

fn camera_element_counts() -> Vec<usize> {
    vec![1_000]
}

fn completion_element_counts() -> Vec<usize> {
    vec![100, 1_000]
}

fn whiteboard_edit_frame(criterion: &mut criterion::Criterion) {
    whiteboard_edit_frame_benchmark(criterion);
    print_aggregate_samples("edit");
}

fn whiteboard_preview_frame(criterion: &mut criterion::Criterion) {
    whiteboard_preview_frame_benchmark(criterion);
    print_aggregate_samples("preview");
}

fn whiteboard_mixed_edit_frame(criterion: &mut criterion::Criterion) {
    whiteboard_mixed_edit_frame_benchmark(criterion);
    print_aggregate_samples("mixed");
}

fn whiteboard_cold_preview_frame(criterion: &mut criterion::Criterion) {
    whiteboard_cold_preview_frame_benchmark(criterion);
    print_aggregate_samples("cold-preview");
}

fn whiteboard_sparse_edit_frame(criterion: &mut criterion::Criterion) {
    whiteboard_sparse_edit_frame_benchmark(criterion);
    print_aggregate_samples("sparse");
}

fn whiteboard_zoomed_detail_frame(criterion: &mut criterion::Criterion) {
    whiteboard_zoomed_detail_frame_benchmark(criterion);
    print_aggregate_samples("zoomed-detail");
}

fn whiteboard_camera_change_frame(criterion: &mut criterion::Criterion) {
    whiteboard_camera_change_frame_benchmark(criterion);
    print_aggregate_samples("camera-change");
}

fn whiteboard_pan_frame(criterion: &mut criterion::Criterion) {
    whiteboard_pan_frame_benchmark(criterion);
    print_aggregate_samples("pan");
}

fn whiteboard_gpu_completion(criterion: &mut criterion::Criterion) {
    whiteboard_gpu_completion_benchmark(criterion);
    print_aggregate_samples("gpu-completion");
}

gpui::bench_group!(
    benches,
    whiteboard_edit_frame,
    whiteboard_preview_frame,
    whiteboard_cold_preview_frame,
    whiteboard_mixed_edit_frame,
    whiteboard_sparse_edit_frame,
    whiteboard_zoomed_detail_frame,
    whiteboard_camera_change_frame,
    whiteboard_pan_frame,
    whiteboard_gpu_completion
);
gpui::bench_main!(benches);
