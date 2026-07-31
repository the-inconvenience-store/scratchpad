# Performance benchmarks

The headless harness exercises Scratchpad's real Block encoding, layout,
SQLite save, and reload paths with isolated temporary databases. It samples
resident memory, CPU usage, and process disk I/O throughout each run.

Run all checked-in workloads once, including the longer stress scenarios:

```sh
python3 scripts/run-benchmarks.py
```

Run only the original usage tiers:

```sh
python3 scripts/run-benchmarks.py \
  --scenario light \
  --scenario normal \
  --scenario heavy
```

Run a scenario repeatedly:

```sh
python3 scripts/run-benchmarks.py --scenario normal --repeat 10
```

The scenarios above `heavy` isolate different bottlenecks:

- `cpu_stress` repeatedly encodes and lays out multi-megabyte Documents while
  saving relatively infrequently.
- `memory_stress` retains more than 200 MiB of seeded Block text across many
  Documents and runs the normal edit, save, and reload cycle.
- `disk_stress` saves every second edit to apply sustained pressure to
  Scratchpad's SQLite transaction and WAL path. A run can write several
  gigabytes through the operating system's process I/O counters.

Persistence scenarios use fixed save counts and isolate SQLite from the editor
workload. They cover approximately 100 KiB, 1 MiB, and 10 MiB Documents while
changing one Block, 10% of Blocks, or every Block before each save. Their JSON
results include per-save latency percentiles in `operation_latency_us`.

Whiteboard scenarios exercise mixed scenes containing freehand strokes, shapes,
arrows, rich text, and image metadata. Each operation mutates a real scene.
Scene serialization and all-content preview framing happen at the configured
debounced save interval, matching the application rather than charging every
pointer event for snapshot work. Saves use Scratchpad's element-level SQLite
persistence. The results report process CPU, resident memory, physical and
logical disk throughput, overall operation latency, and separate edit,
serialization, preview framing, save, and reload percentiles in `latencies_us`.

Run the whiteboard suite:

```sh
python3 scripts/run-benchmarks.py \
  --scenario whiteboard_normal \
  --scenario whiteboard_cpu_stress \
  --scenario whiteboard_memory_stress \
  --scenario whiteboard_disk_stress
```

The whiteboard scenarios above are headless model and persistence tests. Run
the GPUI renderer benchmark separately:

```sh
cargo bench -p gpui-whiteboard --bench whiteboard_render
```

It renders through GPUI's headless Metal renderer and covers:

- dense 100, 1,000, and 5,000-element edit scenes;
- warm and explicitly invalidated (cold) previews;
- mixed shapes, text, freehand strokes, and arrows;
- a sparse 10,000-element scene for viewport-index performance;
- zoomed-out detail for text/stroke level-of-detail behavior;
- alternating camera zoom for dynamic path invalidation;
- alternating camera translation for pan responsiveness;
- an explicit GPU-completion/readback workload.

Criterion's regular render durations include frame update, draw, and real Metal
submission. The completion workload additionally reads back the prior frame,
forcing GPU completion and measuring a conservative completion-plus-transfer
latency. The GPUI reports show window dirty-to-draw and draw distributions,
while the Whiteboard phase report separates layout, prepaint, and paint CPU
time. Frame-budget overruns use a 120 Hz (8.33 ms) target. None of these include
the monitor compositor or vsync latency.

Run the regular Document-view renderer benchmark separately:

```sh
cargo bench --bench document_render
```

This mounts the production `Scratchpad` view with real text Blocks, tabs,
gutter, syntax decorations, editor, and footer. It measures steady frames,
cursor jumps between the first and last Block, long-distance scrolling, and an
explicit GPU-completion/readback workload at 10, 100, and 250 Blocks. The
headless test window leaves native text input unfocused because it has no macOS
window handle; the editor's layout and paint path remains unchanged. Criterion
reports full frame latency and the additional Document phase report separates
layout, prepaint, and paint CPU time. The initial and optimized reference run
is recorded in [`document-render-baseline.md`](document-render-baseline.md).

In the model scenarios, `blocks_per_document` is the element count,
`lines_per_block` is the point count for each freehand stroke, and
`characters_per_line` is the target text-element length.

Run the complete persistence matrix:

```sh
python3 scripts/run-benchmarks.py \
  --scenario persistence_100k_one_block \
  --scenario persistence_100k_ten_percent \
  --scenario persistence_100k_all_blocks \
  --scenario persistence_1m_one_block \
  --scenario persistence_1m_ten_percent \
  --scenario persistence_1m_all_blocks \
  --scenario persistence_10m_one_block \
  --scenario persistence_10m_ten_percent \
  --scenario persistence_10m_all_blocks
```

Workloads are defined in `scenarios.json`. Results are JSON documents matching
`result.schema.json` and are written to `benchmarks/results/` by default. Each
result contains the raw samples, aggregate metrics, workload parameters,
machine details, and Git revision. Compare results only between similar
machines and otherwise-idle runs. Always use the runner, which builds the
release binary once before measuring.

Disk throughput uses the operating system's process I/O counters. Logical bytes
passed through Scratchpad's persistence API are also reported because caches
and SQLite's WAL can make physical disk counters vary between otherwise
equivalent runs.
