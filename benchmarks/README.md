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
