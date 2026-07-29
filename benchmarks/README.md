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
