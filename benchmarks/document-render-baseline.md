# Document render baseline

Measured on 2026-07-31 with an Apple M4 Pro Mac mini (12 CPU cores, 64 GB
memory) running macOS 26.5.1. The command was:

```sh
cargo bench --bench document_render
```

The workload uses the production Scratchpad view and Rust syntax decorations.
Values below are means unless marked as percentiles. Other development
workloads were active on the machine, so small end-to-end changes should be
treated as noise; the GPUI phase samples are the more useful optimization
signal.

## Initial baseline

| Workload | Blocks | Criterion frame/readback | Layout | Prepaint | Paint |
| --- | ---: | ---: | ---: | ---: | ---: |
| Steady frame | 10 | 1.021 ms | 0.167 ms | 0.223 ms | 0.190 ms |
| Steady frame | 100 | 1.067 ms | 0.154 ms | 0.215 ms | 0.178 ms |
| Steady frame | 250 | 0.739 ms | 0.170 ms | 0.342 ms | 0.208 ms |
| Cursor jump | 100 | 4.449 ms | 0.206 ms | 3.385 ms | 0.233 ms |
| Cursor jump | 250 | 4.231 ms | 0.203 ms | 3.376 ms | 0.236 ms |
| Long scroll | 100 | 4.187 ms | 0.168 ms | 3.394 ms | 0.224 ms |
| Long scroll | 250 | 4.271 ms | 0.174 ms | 3.451 ms | 0.233 ms |
| GPU readback | 100 | 19.020 ms | 0.268 ms | 0.553 ms | 0.292 ms |
| GPU readback | 250 | 24.495 ms | 0.299 ms | 0.552 ms | 0.297 ms |

The aggregate steady dirty-to-draw mean was 0.669 ms. Cursor jumps and long
scrolls spent about 3.4 ms in prepaint. A controlled run with syntax
decorations disabled reduced cursor prepaint to 1.3–1.4 ms, identifying cold
syntax-styled text shaping as the dominant interaction cost.

## Rejected two-canvas experiment

This experiment painted visible Block backgrounds and line numbers with two
canvases instead of constructing two GPUI layout nodes per visible row. It also
cached gutter measurement and found the visible Block interval with binary
partitioning.

| Workload | Blocks | Criterion frame/readback | Layout | Prepaint | Paint |
| --- | ---: | ---: | ---: | ---: | ---: |
| Steady frame | 10 | 0.959 ms | 0.129 ms | 0.235 ms | 0.162 ms |
| Steady frame | 100 | 1.098 ms | 0.128 ms | 0.235 ms | 0.162 ms |
| Steady frame | 250 | 1.230 ms | 0.164 ms | 0.292 ms | 0.187 ms |
| Cursor jump | 100 | 4.294 ms | 0.182 ms | 3.466 ms | 0.211 ms |
| Cursor jump | 250 | 5.163 ms | 0.231 ms | 3.979 ms | 0.239 ms |
| Long scroll | 100 | 4.250 ms | 0.146 ms | 3.651 ms | 0.211 ms |
| Long scroll | 250 | 4.473 ms | 0.155 ms | 3.889 ms | 0.217 ms |
| GPU readback | 100 | 14.828 ms | 0.238 ms | 0.477 ms | 0.299 ms |
| GPU readback | 250 | 14.584 ms | 0.228 ms | 0.519 ms | 0.250 ms |

The aggregate steady dirty-to-draw mean fell to 0.622 ms (7.0%). Combined
steady CPU phases improved by 4.0–10.7% across all three Document sizes. Median
layout and paint also fell in every cursor and scroll workload; their
end-to-end totals remain dominated by cold syntax shaping and concurrent
system load. GPU readback means improved by 22.0% at 100 Blocks and 40.5% at
250 Blocks.

The canvas text layer did not display the line-number glyphs in the production
window, so this exact configuration was rejected and is not the current
implementation. Scratchpad keeps the safe background canvas, gutter
measurement cache, and visible-Block binary lookup, but renders line numbers
through GPUI text elements.

A verification run of the corrected implementation was invalidated by heavy
external contention: it contained a 240 ms scroll frame, and GPU readback rose
to 39–49 ms. Those results do not replace the initial reference baseline. Run
the suite again on an otherwise-idle machine before using it for a quantitative
comparison of the corrected renderer.
