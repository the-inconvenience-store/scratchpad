// This benchmark mounts the production modules as a standalone crate root.
// Startup-only APIs and their test helpers are intentionally unused here.
#![allow(dead_code, unused_imports)]

mod app;
mod block_structure;
mod calculation;
mod cli;
mod cli_docs;
mod collaboration;
mod diagnostics_cli;
mod documents;
mod editor;
mod editor_preferences;
mod footer;
mod global_capture;
mod keybind_cli;
mod keybinds;
mod language;
mod model;
mod portable;
mod preferences_cli;
mod search_cli;
mod settings;
mod skills_cli;
mod spellcheck;
mod store;
mod theme_preferences;
mod whiteboard;
mod whiteboard_apply;
mod whiteboard_cli;
mod whiteboard_digest;
mod whiteboard_layout;
mod whiteboard_render;
mod whiteboard_revert;
mod whiteboard_templates;
mod whiteboard_watch;
mod workspace;

use std::{
    cell::RefCell,
    collections::BTreeMap,
    panic,
    rc::Rc,
    time::{Duration, Instant},
};

use app::{Scratchpad, ScratchpadInit};
use calculation::install_calculations;
use documents::Document;
use editor_preferences::EditorPreferences;
use global_capture::GlobalCaptureService;
use gpui::{
    AnyElement, App, AppContext as _, BenchAppContext, Bounds, Context, Element as GpuiElement,
    ElementId, GlobalElementId, InspectorElementId, IntoElement, LayoutId, ParentElement as _,
    Pixels, Render, Styled as _, Window, div, point, px,
};
use gpui_component::input::Position;
use keybinds::KeybindingConfig;
use model::{Block, BlockKind};
use spellcheck::install_spellcheck_preference;
use store::Store;
use tempfile::TempDir;
use theme_preferences::ThemePreference;

const LINES_PER_BLOCK: usize = 7;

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

    fn print(&self, mode: &str, block_count: usize) {
        eprintln!(
            "Document GPUI phase report (all observed iterations): \
             {mode}, {block_count} Blocks"
        );
        print_phase("layout", &self.layout);
        print_phase("prepaint", &self.prepaint);
        print_phase("paint", &self.paint);
    }
}

thread_local! {
    static AGGREGATE_SAMPLES: RefCell<BTreeMap<(&'static str, usize), PhaseSamples>> =
        const { RefCell::new(BTreeMap::new()) };
}

fn aggregate_samples(mode: &'static str, block_count: usize, samples: PhaseSamples) {
    AGGREGATE_SAMPLES.with_borrow_mut(|aggregate| {
        aggregate
            .entry((mode, block_count))
            .or_default()
            .append(samples);
    });
}

fn print_aggregate_samples(mode: &'static str) {
    AGGREGATE_SAMPLES.with_borrow_mut(|aggregate| {
        for ((sample_mode, block_count), samples) in aggregate.iter() {
            if *sample_mode == mode {
                samples.print(mode, *block_count);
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

struct MeasuredDocumentView {
    scratchpad: gpui::Entity<Scratchpad>,
    samples: Rc<RefCell<PhaseSamples>>,
    _database: Rc<TempDir>,
}

impl Render for MeasuredDocumentView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(MeasuredElement {
            inner: self.scratchpad.clone().into_any_element(),
            samples: self.samples.clone(),
        })
    }
}

#[gpui::bench(
    inputs = document_block_counts(),
    group = "Document steady GPU frame",
    input_name = "Blocks",
    sample_size = 15,
    fps = 120
)]
fn document_steady_frame_benchmark(block_count: &usize, cx: &mut BenchAppContext) {
    let (view, samples) = mount_document(*block_count, cx);

    cx.bench_renderer(view, |_, _, cx| cx.notify());
    aggregate_samples(
        "steady",
        *block_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = interactive_block_counts(),
    group = "Document cursor GPU frame",
    input_name = "Blocks",
    sample_size = 15,
    fps = 120
)]
fn document_cursor_frame_benchmark(block_count: &usize, cx: &mut BenchAppContext) {
    let (view, samples) = mount_document(*block_count, cx);
    let at_end = Rc::new(std::cell::Cell::new(true));
    let final_line = (*block_count * LINES_PER_BLOCK).saturating_sub(2) as u32;

    cx.bench_renderer(view, move |view, window, cx| {
        let position = if at_end.replace(!at_end.get()) {
            Position::new(final_line, 0)
        } else {
            Position::new(0, 0)
        };
        view.scratchpad.update(cx, |scratchpad, cx| {
            scratchpad.editor.update(cx, |editor, cx| {
                editor.set_cursor_position(position, window, cx);
            });
        });
        window.blur();
        cx.notify();
    });
    aggregate_samples(
        "cursor",
        *block_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = interactive_block_counts(),
    group = "Document scroll GPU frame",
    input_name = "Blocks",
    sample_size = 15,
    fps = 120
)]
fn document_scroll_frame_benchmark(block_count: &usize, cx: &mut BenchAppContext) {
    let (view, samples) = mount_document(*block_count, cx);
    let at_end = Rc::new(std::cell::Cell::new(true));
    let far_offset = px(-((*block_count * LINES_PER_BLOCK) as f32 * 18.0 * 0.75));

    cx.bench_renderer(view, move |view, _, cx| {
        let y = if at_end.replace(!at_end.get()) {
            far_offset
        } else {
            px(0.0)
        };
        view.scratchpad.update(cx, |scratchpad, cx| {
            scratchpad.editor.update(cx, |editor, cx| {
                editor.set_scroll_offset(point(px(0.0), y), cx);
            });
        });
        cx.notify();
    });
    aggregate_samples(
        "scroll",
        *block_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

#[gpui::bench(
    inputs = completion_block_counts(),
    group = "Document GPU completion readback",
    input_name = "Blocks",
    sample_size = 10,
    fps = 120
)]
fn document_gpu_completion_benchmark(block_count: &usize, cx: &mut BenchAppContext) {
    let (view, samples) = mount_document(*block_count, cx);

    cx.bench_renderer(view, |_, window, cx| {
        // The regular frame benchmark includes Metal submission but does not
        // wait for completion. Reading the prior frame back forces completion
        // and measures a conservative completion-plus-transfer latency.
        let _completed_frame = window.render_to_image();
        cx.notify();
    });
    aggregate_samples(
        "gpu-completion",
        *block_count,
        std::mem::take(&mut *samples.borrow_mut()),
    );
}

fn mount_document(
    block_count: usize,
    cx: &mut BenchAppContext,
) -> (
    gpui::Entity<MeasuredDocumentView>,
    Rc<RefCell<PhaseSamples>>,
) {
    init_context(cx);
    let database = Rc::new(
        tempfile::tempdir()
            .unwrap_or_else(|error| panic!("benchmark database directory should open: {error}")),
    );
    let store = Store::open(database.path().join("document-render.sqlite3"))
        .unwrap_or_else(|error| panic!("benchmark store should open: {error}"));
    let keybindings = KeybindingConfig::load(&store)
        .unwrap_or_else(|error| panic!("benchmark keybindings should load: {error}"));
    let preferences = EditorPreferences {
        calculations: false,
        spellcheck: false,
        ..EditorPreferences::default()
    };
    let samples = Rc::new(RefCell::new(PhaseSamples::default()));
    let blocks = benchmark_blocks(block_count);
    let documents = vec![Document {
        id: 1,
        public_id: 1,
        title: "Render benchmark".to_owned(),
        tab_position: Some(0),
        active: true,
    }];
    let mut window = cx.add_empty_window();
    let measured = window.update(|window, cx| {
        let scratchpad = cx.new(|cx| {
            Scratchpad::new(
                ScratchpadInit {
                    blocks,
                    documents,
                    active_document_id: 1,
                    store,
                    keybindings,
                    editor_preferences: preferences,
                    theme_preference: ThemePreference::default(),
                    global_capture: GlobalCaptureService::disabled(),
                    focus_editor: false,
                },
                window,
                cx,
            )
        });
        window.replace_root(cx, |_, _cx| MeasuredDocumentView {
            scratchpad,
            samples: samples.clone(),
            _database: database,
        })
    });
    cx.run_until_idle();
    window.update(|window, _cx| window.blur());
    cx.run_until_idle();
    (measured, samples)
}

fn init_context(cx: &mut BenchAppContext) {
    cx.update(|cx| {
        gpui_component::init(cx);
        install_calculations(false, cx);
        install_spellcheck_preference(false, cx);
    });
}

fn benchmark_blocks(block_count: usize) -> Vec<Block> {
    (0..block_count)
        .map(|index| Block {
            id: Some(index as i64 + 1),
            kind: BlockKind::Text,
            body: format!(
                "fn benchmark_{index}(input: usize) -> usize {{\n\
                 \tlet adjusted = input + {index};\n\
                 \tadjusted * 2\n\
                 }}\n\
                 // Render Block {index}\n\
                 let value_{index} = benchmark_{index}({index});"
            ),
            syntax: "rust".to_owned(),
            syntax_manually_selected: true,
        })
        .collect()
}

fn document_block_counts() -> Vec<usize> {
    vec![10, 100, 250]
}

fn interactive_block_counts() -> Vec<usize> {
    vec![100, 250]
}

fn completion_block_counts() -> Vec<usize> {
    vec![100, 250]
}

fn document_steady_frame(criterion: &mut criterion::Criterion) {
    document_steady_frame_benchmark(criterion);
    print_aggregate_samples("steady");
}

fn document_cursor_frame(criterion: &mut criterion::Criterion) {
    document_cursor_frame_benchmark(criterion);
    print_aggregate_samples("cursor");
}

fn document_scroll_frame(criterion: &mut criterion::Criterion) {
    document_scroll_frame_benchmark(criterion);
    print_aggregate_samples("scroll");
}

fn document_gpu_completion(criterion: &mut criterion::Criterion) {
    document_gpu_completion_benchmark(criterion);
    print_aggregate_samples("gpu-completion");
}

gpui::bench_group! {
    name = benches;
    config = criterion::Criterion::default()
        .warm_up_time(Duration::from_secs(1))
        .measurement_time(Duration::from_secs(2));
    targets =
        document_steady_frame,
        document_cursor_frame,
        document_scroll_frame,
        document_gpu_completion
}

#[cfg(not(debug_assertions))]
gpui::bench_main!(benches);

#[cfg(debug_assertions)]
fn main() {}
