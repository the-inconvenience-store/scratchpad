use std::{
    collections::BTreeMap,
    env, fs,
    hint::black_box,
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context as _, Result, bail};
use gpui_whiteboard::{
    BoxGeom, Element, ElementKind, ImageGeom, LocalThumbnailSnapshot, RunStyle, Scene, SegGeom,
    SegmentStyle, Stroke, StyleSpan, TextGeom,
};
use serde::{Deserialize, Serialize};
use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, get_current_pid};
use tempfile::TempDir;

use crate::{
    model::{Block, BlockKind, encode, encode_with_spare_capacity, sync_blocks},
    store::Store,
};

const RESULT_SCHEMA_VERSION: u32 = 1;
const BENCHMARK_EDIT: &str = "\nlet measured_value = 42;";

#[derive(Debug)]
pub struct BenchmarkCommand {
    config_path: PathBuf,
    scenario_name: String,
    output_path: PathBuf,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct BenchmarkConfig {
    schema_version: u32,
    sample_interval_ms: u64,
    scenarios: Vec<Scenario>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
struct Scenario {
    name: String,
    #[serde(default)]
    workload: Workload,
    document_count: usize,
    blocks_per_document: usize,
    lines_per_block: usize,
    characters_per_line: usize,
    minimum_edit_operations: usize,
    save_every_edits: usize,
    reload_every_edits: usize,
    minimum_duration_ms: u64,
    #[serde(default)]
    changed_blocks_per_save: Option<usize>,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Workload {
    #[default]
    Usage,
    Persistence,
    Whiteboard,
}

#[derive(Debug, Serialize)]
struct BenchmarkResult {
    schema_version: u32,
    benchmark: &'static str,
    recorded_at_unix_ms: u128,
    git_revision: Option<String>,
    machine: Machine,
    scenario: Scenario,
    summary: Summary,
    phases: Vec<Phase>,
    samples: Vec<Sample>,
    operation_latency_us: Option<LatencySummary>,
    latencies_us: BTreeMap<&'static str, LatencySummary>,
}

#[derive(Debug, Serialize)]
struct Machine {
    operating_system: String,
    operating_system_version: Option<String>,
    architecture: &'static str,
    logical_cpu_count: usize,
}

#[derive(Debug, Serialize)]
struct Summary {
    wall_time_ms: u128,
    edit_operations: usize,
    save_operations: usize,
    reload_operations: usize,
    peak_rss_bytes: u64,
    average_cpu_percent: f64,
    peak_cpu_percent: f32,
    cpu_core_seconds: f64,
    disk_read_bytes: u64,
    disk_written_bytes: u64,
    disk_read_bytes_per_second: f64,
    disk_write_bytes_per_second: f64,
    logical_bytes_read: u64,
    logical_bytes_written: u64,
}

#[derive(Debug, Serialize)]
struct Phase {
    name: &'static str,
    duration_ms: u128,
    operations: usize,
}

#[derive(Clone, Debug, Serialize)]
struct Sample {
    elapsed_ms: u128,
    rss_bytes: u64,
    virtual_memory_bytes: u64,
    cpu_percent: f32,
    disk_read_bytes: u64,
    disk_written_bytes: u64,
}

#[derive(Debug, Serialize)]
struct LatencySummary {
    count: usize,
    minimum: u64,
    p50: u64,
    p95: u64,
    p99: u64,
    maximum: u64,
    mean: f64,
}

#[derive(Default)]
struct WorkloadCounters {
    edits: usize,
    saves: usize,
    reloads: usize,
    logical_bytes_read: u64,
    logical_bytes_written: u64,
    operation_latencies_us: Vec<u64>,
    latencies_us: BTreeMap<&'static str, Vec<u64>>,
}

impl WorkloadCounters {
    fn record_latency(&mut self, name: &'static str, duration: Duration) {
        self.latencies_us
            .entry(name)
            .or_default()
            .push(duration_micros(duration));
    }
}

struct ProcessSampler {
    stop: Arc<AtomicBool>,
    samples: Arc<Mutex<Vec<Sample>>>,
    handle: Option<JoinHandle<Result<()>>>,
}

pub fn command_from_env() -> Result<Option<BenchmarkCommand>> {
    let mut arguments = env::args_os().skip(1);
    let Some(command) = arguments.next() else {
        return Ok(None);
    };
    if command != "benchmark" {
        return Ok(None);
    }

    let mut config_path = PathBuf::from("benchmarks/scenarios.json");
    let mut scenario_name = None;
    let mut output_path = None;
    while let Some(argument) = arguments.next() {
        match argument.to_str() {
            Some("--config") => {
                config_path = PathBuf::from(next_argument(&mut arguments, "--config")?);
            }
            Some("--scenario") => {
                scenario_name = Some(
                    next_argument(&mut arguments, "--scenario")?
                        .into_string()
                        .map_err(|_| anyhow::anyhow!("--scenario must be valid UTF-8"))?,
                );
            }
            Some("--output") => {
                output_path = Some(PathBuf::from(next_argument(&mut arguments, "--output")?));
            }
            Some(other) => bail!("unknown benchmark argument {other:?}"),
            None => bail!("benchmark arguments must be valid UTF-8"),
        }
    }

    Ok(Some(BenchmarkCommand {
        config_path,
        scenario_name: scenario_name.context("benchmark requires --scenario <scenario-name>")?,
        output_path: output_path.context("benchmark requires --output <result.json>")?,
    }))
}

fn next_argument(
    arguments: &mut impl Iterator<Item = std::ffi::OsString>,
    option: &str,
) -> Result<std::ffi::OsString> {
    arguments
        .next()
        .with_context(|| format!("{option} requires a value"))
}

pub fn run(command: BenchmarkCommand) -> Result<()> {
    let config = load_config(&command.config_path)?;
    let scenario = config
        .scenarios
        .iter()
        .find(|scenario| scenario.name == command.scenario_name)
        .cloned()
        .with_context(|| {
            format!(
                "scenario {:?} was not found in {}",
                command.scenario_name,
                command.config_path.display()
            )
        })?;
    validate_scenario(&scenario)?;

    let started = Instant::now();
    let mut sampler = ProcessSampler::start(config.sample_interval_ms, started)?;
    let temporary_directory =
        TempDir::new().context("could not create an isolated benchmark directory")?;

    let setup_started = Instant::now();
    let store = Store::open(temporary_directory.path().join("benchmark.sqlite3"))
        .context("could not open the benchmark database")?;
    let mut documents = match scenario.workload {
        Workload::Usage | Workload::Persistence => seed_documents(&store, &scenario)?,
        Workload::Whiteboard => seed_whiteboard_documents(&store, &scenario)?,
    };
    let setup_phase = Phase {
        name: "setup",
        duration_ms: setup_started.elapsed().as_millis(),
        operations: documents.len(),
    };

    let usage_started = Instant::now();
    let counters = match scenario.workload {
        Workload::Usage => run_usage(&store, &scenario, &mut documents)?,
        Workload::Persistence => run_persistence(&store, &scenario, &mut documents)?,
        Workload::Whiteboard => run_whiteboard(&store, &scenario, &mut documents)?,
    };
    let usage_phase = Phase {
        name: match scenario.workload {
            Workload::Usage => "usage",
            Workload::Persistence => "persistence",
            Workload::Whiteboard => "whiteboard",
        },
        duration_ms: usage_started.elapsed().as_millis(),
        operations: counters.edits + counters.saves + counters.reloads,
    };

    let verification_started = Instant::now();
    verify_documents(&store, &documents)?;
    let verification_phase = Phase {
        name: "verification",
        duration_ms: verification_started.elapsed().as_millis(),
        operations: documents.len(),
    };

    let benchmark_elapsed = started.elapsed();
    let samples = sampler.finish()?;
    let operation_latency_us = latency_summary(&counters.operation_latencies_us);
    let latencies_us = counters
        .latencies_us
        .iter()
        .filter_map(|(name, values)| latency_summary(values).map(|summary| (*name, summary)))
        .collect();
    let summary = summarize(benchmark_elapsed, &samples, counters);
    let result = BenchmarkResult {
        schema_version: RESULT_SCHEMA_VERSION,
        benchmark: match scenario.workload {
            Workload::Usage => "scratchpad_headless_usage",
            Workload::Persistence => "scratchpad_persistence",
            Workload::Whiteboard => "scratchpad_whiteboard",
        },
        recorded_at_unix_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock is earlier than the Unix epoch")?
            .as_millis(),
        git_revision: git_revision(),
        machine: machine(),
        scenario,
        summary,
        phases: vec![setup_phase, usage_phase, verification_phase],
        samples,
        operation_latency_us,
        latencies_us,
    };
    write_result(&command.output_path, &result)?;
    println!("{}", command.output_path.display());
    Ok(())
}

fn load_config(path: &Path) -> Result<BenchmarkConfig> {
    let contents = fs::read_to_string(path)
        .with_context(|| format!("could not read benchmark config {}", path.display()))?;
    let config: BenchmarkConfig = serde_json::from_str(&contents)
        .with_context(|| format!("could not parse benchmark config {}", path.display()))?;
    if config.schema_version != 1 {
        bail!(
            "unsupported benchmark config schema version {}",
            config.schema_version
        );
    }
    if config.sample_interval_ms < sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.as_millis() as u64 {
        bail!(
            "sample_interval_ms must be at least {} for reliable CPU samples",
            sysinfo::MINIMUM_CPU_UPDATE_INTERVAL.as_millis()
        );
    }
    if config.scenarios.is_empty() {
        bail!("benchmark config must contain at least one scenario");
    }
    Ok(config)
}

fn validate_scenario(scenario: &Scenario) -> Result<()> {
    if scenario.name.trim().is_empty() {
        bail!("scenario name must not be empty");
    }
    for (name, value) in [
        ("document_count", scenario.document_count),
        ("blocks_per_document", scenario.blocks_per_document),
        ("lines_per_block", scenario.lines_per_block),
        ("characters_per_line", scenario.characters_per_line),
        ("minimum_edit_operations", scenario.minimum_edit_operations),
        ("save_every_edits", scenario.save_every_edits),
        ("reload_every_edits", scenario.reload_every_edits),
    ] {
        if value == 0 {
            bail!(
                "{name} must be greater than zero in scenario {:?}",
                scenario.name
            );
        }
    }
    if scenario.minimum_duration_ms == 0 {
        bail!(
            "minimum_duration_ms must be greater than zero in scenario {:?}",
            scenario.name
        );
    }
    if scenario.workload == Workload::Persistence {
        let changed_blocks = scenario
            .changed_blocks_per_save
            .context("persistence scenarios require changed_blocks_per_save")?;
        if changed_blocks == 0 || changed_blocks > scenario.blocks_per_document {
            bail!(
                "changed_blocks_per_save must be between 1 and blocks_per_document in scenario {:?}",
                scenario.name
            );
        }
        if scenario.document_count != 1 {
            bail!(
                "persistence scenarios currently require document_count to be 1 in scenario {:?}",
                scenario.name
            );
        }
    }
    Ok(())
}

fn seed_documents(store: &Store, scenario: &Scenario) -> Result<Vec<(i64, Vec<Block>)>> {
    benchmark_document_ids(store, scenario.document_count)?
        .into_iter()
        .enumerate()
        .map(|(document_index, document_id)| {
            let blocks = (0..scenario.blocks_per_document)
                .map(|block_index| seed_block(scenario, document_index, block_index))
                .collect::<Vec<_>>();
            let changed_block_count = blocks.len();
            let saved = store
                .save_document(document_id, blocks, changed_block_count, &[])
                .context("could not seed a benchmark document")?;
            Ok((document_id, saved))
        })
        .collect()
}

fn seed_whiteboard_documents(store: &Store, scenario: &Scenario) -> Result<Vec<(i64, Vec<Block>)>> {
    benchmark_document_ids(store, scenario.document_count)?
        .into_iter()
        .enumerate()
        .map(|(document_index, document_id)| {
            let scene = seed_whiteboard_scene(scenario, document_index);
            let blocks = vec![Block {
                id: None,
                kind: BlockKind::Whiteboard,
                body: scene.to_json(),
                syntax: "text".to_owned(),
                syntax_manually_selected: false,
            }];
            let saved = store
                .save_document(document_id, blocks, 1, &[])
                .context("could not seed a whiteboard benchmark document")?;
            Ok((document_id, saved))
        })
        .collect()
}

fn benchmark_document_ids(store: &Store, document_count: usize) -> Result<Vec<i64>> {
    let existing = store
        .load_documents()
        .context("could not load the initial benchmark document")?;
    let first_document = existing
        .first()
        .context("benchmark database did not create an initial document")?;
    let mut document_ids = vec![first_document.id];
    for _ in 1..document_count {
        document_ids.push(
            store
                .create_document()
                .context("could not create a benchmark document")?
                .id,
        );
    }
    Ok(document_ids)
}

fn seed_block(scenario: &Scenario, document_index: usize, block_index: usize) -> Block {
    let mut body = String::with_capacity(
        scenario.lines_per_block * (scenario.characters_per_line.saturating_add(1)),
    );
    for line_index in 0..scenario.lines_per_block {
        if line_index > 0 {
            body.push('\n');
        }
        let prefix = format!("d{document_index} b{block_index} l{line_index} ");
        body.push_str(&prefix);
        body.extend(std::iter::repeat_n(
            'x',
            scenario.characters_per_line.saturating_sub(prefix.len()),
        ));
    }
    Block {
        id: None,
        kind: Default::default(),
        body,
        syntax: if block_index.is_multiple_of(3) {
            "rust".to_owned()
        } else {
            "text".to_owned()
        },
        syntax_manually_selected: block_index.is_multiple_of(3),
    }
}

fn seed_whiteboard_scene(scenario: &Scenario, document_index: usize) -> Scene {
    let elements = (0..scenario.blocks_per_document)
        .map(|element_index| {
            seed_whiteboard_element(
                scenario,
                document_index,
                element_index,
                u64::try_from(element_index).unwrap_or(u64::MAX),
            )
        })
        .collect();
    Scene {
        elements,
        ..Scene::default()
    }
}

fn seed_whiteboard_element(
    scenario: &Scenario,
    document_index: usize,
    element_index: usize,
    id: u64,
) -> Element {
    let column = (element_index % 100) as f32;
    let row = (element_index / 100) as f32;
    let x = column * 180.0 + document_index as f32 * 12.0;
    let y = row * 130.0 + document_index as f32 * 12.0;
    let kind = match element_index % 10 {
        0 => ElementKind::Draw(Stroke {
            points: (0..scenario.lines_per_block)
                .map(|point_index| {
                    let offset = point_index as f32;
                    [x + offset * 2.0, y + (offset * 0.35).sin() * 24.0]
                })
                .collect(),
            width: 2.0,
        }),
        1 => ElementKind::Rect(benchmark_box(x, y)),
        2 => ElementKind::Ellipse(benchmark_box(x, y)),
        3 => ElementKind::Diamond(benchmark_box(x, y)),
        4 => ElementKind::RoundRect(benchmark_box(x, y)),
        5 => ElementKind::Arrow(SegGeom {
            x1: x,
            y1: y,
            x2: x + 140.0,
            y2: y + 90.0,
            width: 2.0,
            style: SegmentStyle::Solid,
            start_anchor: None,
            end_anchor: None,
        }),
        6 | 7 => ElementKind::Text(TextGeom {
            x,
            y,
            content: benchmark_text(document_index, element_index, scenario.characters_per_line),
            size: 16.0,
            rotation: 0.0,
            measured_w: 0.0,
            measured_h: 0.0,
        }),
        8 => ElementKind::Image(ImageGeom {
            src: format!("images/benchmark-{document_index}-{element_index}.png"),
            x,
            y,
            w: 160.0,
            h: 100.0,
            rotation: 0.0,
        }),
        _ => ElementKind::Line(SegGeom {
            x1: x,
            y1: y,
            x2: x + 140.0,
            y2: y + 90.0,
            width: 2.0,
            style: SegmentStyle::Dashed,
            start_anchor: None,
            end_anchor: None,
        }),
    };
    let styles = match &kind {
        ElementKind::Text(text) if !text.content.is_empty() => vec![StyleSpan {
            start: 0,
            end: text.content.len().min(12),
            style: RunStyle {
                bold: true,
                highlight: Some(0xffd54fff),
                ..RunStyle::default()
            },
        }],
        _ => Vec::new(),
    };
    Element {
        id,
        kind,
        stroke: element_index.is_multiple_of(3).then_some(0x2f81f7ff),
        fill: element_index.is_multiple_of(5).then_some(0x2f81f733),
        label: element_index
            .is_multiple_of(11)
            .then(|| format!("Node {element_index}")),
        label_color: None,
        styles,
        mindmap: None,
    }
}

fn benchmark_box(x: f32, y: f32) -> BoxGeom {
    BoxGeom {
        x,
        y,
        w: 140.0,
        h: 90.0,
        width: 2.0,
        rotation: 0.0,
    }
}

fn benchmark_text(document_index: usize, element_index: usize, length: usize) -> String {
    let prefix = format!("board {document_index} element {element_index} ");
    let mut text = String::with_capacity(length.max(prefix.len()));
    text.push_str(&prefix);
    text.extend(std::iter::repeat_n(
        'x',
        length.saturating_sub(prefix.len()),
    ));
    text
}

fn run_usage(
    store: &Store,
    scenario: &Scenario,
    documents: &mut [(i64, Vec<Block>)],
) -> Result<WorkloadCounters> {
    let minimum_duration = Duration::from_millis(scenario.minimum_duration_ms);
    let started = Instant::now();
    let mut counters = WorkloadCounters::default();

    while counters.edits < scenario.minimum_edit_operations || started.elapsed() < minimum_duration
    {
        let document_index = counters.edits % documents.len();
        let (document_id, blocks) = &mut documents[document_index];
        let block_count = blocks.len();
        let mut encoded = encode_with_spare_capacity(blocks, BENCHMARK_EDIT.len());
        encoded.push_str(BENCHMARK_EDIT);
        let synced = sync_blocks(&encoded, std::mem::take(blocks));
        if synced.layouts.len() != block_count {
            bail!("layout generation changed the number of Blocks");
        }
        *blocks = synced.blocks;
        counters.edits += 1;

        if counters.edits.is_multiple_of(scenario.save_every_edits) {
            counters.logical_bytes_written += encoded.len() as u64;
            *blocks = store
                .save_document(*document_id, std::mem::take(blocks), 1, &[])
                .context("could not save a benchmark edit")?;
            counters.saves += 1;
        }
        if counters.edits.is_multiple_of(scenario.reload_every_edits) {
            *blocks = store
                .load_document(*document_id)
                .context("could not reload a benchmark document")?;
            counters.logical_bytes_read += encode(blocks).len() as u64;
            counters.reloads += 1;
        }
    }

    // Scratchpad flushes dirty Documents when focus is lost or the app quits.
    for (document_id, blocks) in documents {
        let encoded = encode(blocks);
        counters.logical_bytes_written += encoded.len() as u64;
        *blocks = store
            .save_document(*document_id, std::mem::take(blocks), 1, &[])
            .context("could not perform the final benchmark flush")?;
        counters.saves += 1;
    }
    Ok(counters)
}

fn run_persistence(
    store: &Store,
    scenario: &Scenario,
    documents: &mut [(i64, Vec<Block>)],
) -> Result<WorkloadCounters> {
    let changed_blocks = scenario
        .changed_blocks_per_save
        .context("persistence scenario is missing changed_blocks_per_save")?;
    let (document_id, blocks) = documents
        .first_mut()
        .context("persistence scenario did not create a Document")?;
    let mut counters = WorkloadCounters::default();

    for operation in 0..scenario.minimum_edit_operations {
        let first_changed = operation.saturating_mul(changed_blocks) % blocks.len();
        for offset in 0..changed_blocks {
            let block_index = (first_changed + offset) % blocks.len();
            blocks[block_index].body.push_str("\nchanged");
        }
        counters.edits += changed_blocks;
        counters.logical_bytes_written += encode(blocks).len() as u64;

        let save_started = Instant::now();
        *blocks = store
            .save_document(*document_id, std::mem::take(blocks), changed_blocks, &[])
            .context("could not save a persistence benchmark operation")?;
        let save_elapsed = save_started.elapsed();
        counters
            .operation_latencies_us
            .push(duration_micros(save_elapsed));
        counters.record_latency("save", save_elapsed);
        counters.saves += 1;
    }

    Ok(counters)
}

fn run_whiteboard(
    store: &Store,
    scenario: &Scenario,
    documents: &mut [(i64, Vec<Block>)],
) -> Result<WorkloadCounters> {
    let mut scenes = documents
        .iter()
        .map(|(_, blocks)| {
            blocks
                .first()
                .map(|block| Scene::from_json(&block.body))
                .context("whiteboard benchmark document did not contain a Block")
        })
        .collect::<Result<Vec<_>>>()?;
    let minimum_duration = Duration::from_millis(scenario.minimum_duration_ms);
    let started = Instant::now();
    let mut counters = WorkloadCounters::default();

    while counters.edits < scenario.minimum_edit_operations || started.elapsed() < minimum_duration
    {
        let operation_started = Instant::now();
        let document_index = counters.edits % documents.len();
        let scene = &mut scenes[document_index];
        let edit_started = Instant::now();
        mutate_whiteboard_scene(scene, counters.edits);
        counters.record_latency("edit", edit_started.elapsed());

        let (document_id, blocks) = &mut documents[document_index];
        let Some(block) = blocks.first_mut() else {
            bail!("whiteboard benchmark document lost its Block");
        };
        counters.edits += 1;

        if counters.edits.is_multiple_of(scenario.save_every_edits) {
            let serialization_started = Instant::now();
            block.body = scene.to_json();
            counters.record_latency("serialize", serialization_started.elapsed());
            let preview_started = Instant::now();
            let thumbnail =
                LocalThumbnailSnapshot::for_scene_all_content(scene.clone(), 960.0, 540.0);
            black_box(&thumbnail.spec);
            counters.record_latency("preview_frame", preview_started.elapsed());
            counters.logical_bytes_written += block.body.len() as u64;
            let save_started = Instant::now();
            *blocks = store
                .save_document(*document_id, std::mem::take(blocks), 1, &[])
                .context("could not save a whiteboard benchmark edit")?;
            counters.record_latency("save", save_started.elapsed());
            counters.saves += 1;
        }
        if counters.edits.is_multiple_of(scenario.reload_every_edits) {
            let reload_started = Instant::now();
            *blocks = store
                .load_document(*document_id)
                .context("could not reload a whiteboard benchmark document")?;
            let reloaded = blocks
                .first()
                .context("reloaded whiteboard benchmark document had no Block")?;
            counters.logical_bytes_read += reloaded.body.len() as u64;
            scenes[document_index] = Scene::from_json(&reloaded.body);
            counters.record_latency("reload", reload_started.elapsed());
            counters.reloads += 1;
        }
        counters
            .operation_latencies_us
            .push(duration_micros(operation_started.elapsed()));
    }

    for ((document_id, blocks), scene) in documents.iter_mut().zip(&scenes) {
        let Some(block) = blocks.first_mut() else {
            bail!("whiteboard benchmark document lost its Block before final flush");
        };
        let serialization_started = Instant::now();
        block.body = scene.to_json();
        counters.record_latency("serialize", serialization_started.elapsed());
        let preview_started = Instant::now();
        let thumbnail = LocalThumbnailSnapshot::for_scene_all_content(scene.clone(), 960.0, 540.0);
        black_box(&thumbnail.spec);
        counters.record_latency("preview_frame", preview_started.elapsed());
        counters.logical_bytes_written += block.body.len() as u64;
        let save_started = Instant::now();
        *blocks = store
            .save_document(*document_id, std::mem::take(blocks), 1, &[])
            .context("could not perform the final whiteboard benchmark flush")?;
        counters.record_latency("save", save_started.elapsed());
        counters.saves += 1;
    }

    Ok(counters)
}

fn mutate_whiteboard_scene(scene: &mut Scene, operation: usize) {
    let element_count = scene.elements.len();
    let Some(element) = scene.elements.get_mut(operation % element_count.max(1)) else {
        return;
    };
    let delta = if operation.is_multiple_of(2) {
        0.75
    } else {
        -0.5
    };
    match &mut element.kind {
        ElementKind::Draw(stroke) => {
            let point_count = stroke.points.len();
            if let Some(point) = stroke.points.get_mut(operation % point_count.max(1)) {
                point[0] += delta;
                point[1] -= delta;
            }
        }
        ElementKind::Rect(geometry)
        | ElementKind::Ellipse(geometry)
        | ElementKind::Diamond(geometry)
        | ElementKind::Triangle(geometry)
        | ElementKind::RoundRect(geometry)
        | ElementKind::Star(geometry)
        | ElementKind::Hexagon(geometry) => {
            geometry.x += delta;
            geometry.rotation += delta * 0.001;
        }
        ElementKind::Line(geometry) | ElementKind::Arrow(geometry) => {
            geometry.x2 += delta;
            geometry.y2 -= delta;
        }
        ElementKind::Text(geometry) => {
            geometry.x += delta;
            geometry.rotation += delta * 0.001;
        }
        ElementKind::Embed(geometry) => {
            geometry.x += delta;
        }
        ElementKind::Image(geometry) => {
            geometry.x += delta;
            geometry.rotation += delta * 0.001;
        }
    }
}

fn verify_documents(store: &Store, documents: &[(i64, Vec<Block>)]) -> Result<()> {
    for (document_id, expected) in documents {
        let loaded = store
            .load_document(*document_id)
            .context("could not verify a benchmark document")?;
        if loaded != *expected {
            bail!(
                "benchmark verification failed for Document {document_id}: expected {} Blocks and loaded {}",
                expected.len(),
                loaded.len()
            );
        }
    }
    Ok(())
}

impl ProcessSampler {
    fn start(sample_interval_ms: u64, started: Instant) -> Result<Self> {
        let pid = get_current_pid().map_err(|error| {
            anyhow::anyhow!("could not determine benchmark process ID: {error}")
        })?;
        let stop = Arc::new(AtomicBool::new(false));
        let samples = Arc::new(Mutex::new(Vec::new()));
        let thread_stop = Arc::clone(&stop);
        let thread_samples = Arc::clone(&samples);
        let interval = Duration::from_millis(sample_interval_ms);
        let handle = thread::Builder::new()
            .name("benchmark-sampler".to_owned())
            .spawn(move || {
                let mut system = System::new();
                let refresh_kind = ProcessRefreshKind::new()
                    .with_cpu()
                    .with_memory()
                    .with_disk_usage();
                record_sample(&mut system, pid, refresh_kind, started, &thread_samples)?;
                while !thread_stop.load(Ordering::Relaxed) {
                    thread::sleep(interval);
                    record_sample(&mut system, pid, refresh_kind, started, &thread_samples)?;
                }
                Ok(())
            })
            .context("could not start the benchmark sampler")?;
        Ok(Self {
            stop,
            samples,
            handle: Some(handle),
        })
    }

    fn finish(&mut self) -> Result<Vec<Sample>> {
        self.stop.store(true, Ordering::Relaxed);
        let handle = self
            .handle
            .take()
            .context("benchmark sampler was already stopped")?;
        handle
            .join()
            .map_err(|_| anyhow::anyhow!("benchmark sampler thread panicked"))??;
        let samples = self
            .samples
            .lock()
            .map_err(|_| anyhow::anyhow!("benchmark samples lock was poisoned"))?
            .clone();
        if samples.len() < 2 {
            bail!("benchmark completed before two resource samples were collected");
        }
        Ok(samples)
    }
}

fn record_sample(
    system: &mut System,
    pid: sysinfo::Pid,
    refresh_kind: ProcessRefreshKind,
    started: Instant,
    samples: &Mutex<Vec<Sample>>,
) -> Result<()> {
    system.refresh_processes_specifics(ProcessesToUpdate::Some(&[pid]), refresh_kind);
    let process = system
        .process(pid)
        .context("benchmark process disappeared while sampling")?;
    let disk = process.disk_usage();
    let sample = Sample {
        elapsed_ms: started.elapsed().as_millis(),
        rss_bytes: process.memory(),
        virtual_memory_bytes: process.virtual_memory(),
        cpu_percent: process.cpu_usage(),
        disk_read_bytes: disk.total_read_bytes,
        disk_written_bytes: disk.total_written_bytes,
    };
    samples
        .lock()
        .map_err(|_| anyhow::anyhow!("benchmark samples lock was poisoned"))?
        .push(sample);
    Ok(())
}

fn summarize(elapsed: Duration, samples: &[Sample], counters: WorkloadCounters) -> Summary {
    let first = &samples[0];
    let last = &samples[samples.len() - 1];
    let measured = &samples[1..];
    let sample_seconds =
        Duration::from_millis(last.elapsed_ms.saturating_sub(first.elapsed_ms) as u64)
            .as_secs_f64()
            .max(0.001);
    let average_cpu_percent = measured
        .iter()
        .map(|sample| f64::from(sample.cpu_percent))
        .sum::<f64>()
        / measured.len() as f64;
    let peak_cpu_percent = measured
        .iter()
        .map(|sample| sample.cpu_percent)
        .fold(0.0, f32::max);
    let disk_read_bytes = last.disk_read_bytes.saturating_sub(first.disk_read_bytes);
    let disk_written_bytes = last
        .disk_written_bytes
        .saturating_sub(first.disk_written_bytes);

    Summary {
        wall_time_ms: elapsed.as_millis(),
        edit_operations: counters.edits,
        save_operations: counters.saves,
        reload_operations: counters.reloads,
        peak_rss_bytes: samples
            .iter()
            .map(|sample| sample.rss_bytes)
            .max()
            .unwrap_or_default(),
        average_cpu_percent,
        peak_cpu_percent,
        cpu_core_seconds: average_cpu_percent / 100.0 * sample_seconds,
        disk_read_bytes,
        disk_written_bytes,
        disk_read_bytes_per_second: disk_read_bytes as f64 / sample_seconds,
        disk_write_bytes_per_second: disk_written_bytes as f64 / sample_seconds,
        logical_bytes_read: counters.logical_bytes_read,
        logical_bytes_written: counters.logical_bytes_written,
    }
}

fn latency_summary(latencies: &[u64]) -> Option<LatencySummary> {
    if latencies.is_empty() {
        return None;
    }
    let mut sorted = latencies.to_vec();
    sorted.sort_unstable();
    Some(LatencySummary {
        count: sorted.len(),
        minimum: sorted[0],
        p50: percentile(&sorted, 50),
        p95: percentile(&sorted, 95),
        p99: percentile(&sorted, 99),
        maximum: sorted[sorted.len() - 1],
        mean: sorted.iter().map(|value| *value as f64).sum::<f64>() / sorted.len() as f64,
    })
}

fn percentile(sorted: &[u64], percentile: usize) -> u64 {
    let index = sorted
        .len()
        .saturating_mul(percentile)
        .div_ceil(100)
        .saturating_sub(1)
        .min(sorted.len().saturating_sub(1));
    sorted[index]
}

fn duration_micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

fn machine() -> Machine {
    Machine {
        operating_system: System::name().unwrap_or_else(|| env::consts::OS.to_owned()),
        operating_system_version: System::os_version(),
        architecture: env::consts::ARCH,
        logical_cpu_count: thread::available_parallelism().map_or(1, usize::from),
    }
}

fn git_revision() -> Option<String> {
    let output = Command::new("git")
        .args(["rev-parse", "--verify", "HEAD"])
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn write_result(path: &Path, result: &BenchmarkResult) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("could not create result directory {}", parent.display()))?;
    }
    let contents =
        serde_json::to_vec_pretty(result).context("could not serialize benchmark result")?;
    fs::write(path, contents)
        .with_context(|| format!("could not write benchmark result {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scenario() -> Scenario {
        Scenario {
            name: "test".to_owned(),
            workload: Workload::Usage,
            document_count: 1,
            blocks_per_document: 1,
            lines_per_block: 1,
            characters_per_line: 20,
            minimum_edit_operations: 1,
            save_every_edits: 1,
            reload_every_edits: 1,
            minimum_duration_ms: 1,
            changed_blocks_per_save: None,
        }
    }

    #[test]
    fn validate_scenario_should_reject_zero_save_frequency() {
        let mut scenario = scenario();
        scenario.save_every_edits = 0;

        let error = validate_scenario(&scenario)
            .err()
            .unwrap_or_else(|| panic!("zero save frequency should be rejected"));

        assert!(error.to_string().contains("save_every_edits"));
    }

    #[test]
    fn seed_block_should_use_requested_line_width() {
        let block = seed_block(&scenario(), 0, 0);

        assert_eq!(block.body.len(), 20);
    }

    #[test]
    fn percentile_should_use_nearest_rank() {
        let values = [1, 2, 3, 4, 5];

        assert_eq!(percentile(&values, 95), 5);
    }

    #[test]
    fn seed_whiteboard_scene_should_create_the_requested_mixed_element_count() {
        let mut scenario = scenario();
        scenario.workload = Workload::Whiteboard;
        scenario.blocks_per_document = 20;
        scenario.lines_per_block = 8;

        let scene = seed_whiteboard_scene(&scenario, 0);

        assert_eq!(scene.elements.len(), 20);
    }

    #[test]
    fn mutate_whiteboard_scene_should_change_serialized_content() {
        let mut scenario = scenario();
        scenario.workload = Workload::Whiteboard;
        scenario.blocks_per_document = 10;
        let mut scene = seed_whiteboard_scene(&scenario, 0);
        let before = scene.to_json();

        mutate_whiteboard_scene(&mut scene, 0);

        assert_ne!(scene.to_json(), before);
    }
}
