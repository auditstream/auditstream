# Auditstream Benchmark Report

- **PostgreSQL:** `PostgreSQL 19.0 (Debian 19.0-2.pgdg13+1) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit`
- **Commit:** `5c3e737`
- **Environment:** `linux/x86_64` · `AMD Ryzen 9 9950X3D 16-Core Processor` (8 cores, 31185 MiB RAM)
- **pgbench:** `-M prepared -c 16 -j 8 -T 10`
- **Sampling:** `3 sample(s)` (median reported), warmup `2s`, bulk iterations `3`
- **Export / History:** `25000` seeded rows, `30` history lookups/sample

## Core Capture Workloads (Default D2 Schema)

| Workload | Median | Min–Max | µs / row | Overhead (%) | Extra µs / row | Rows Written | Rows Captured |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single-row UPDATE (baseline) | 6662.5 tps | 6554.6–6676.2 | 150.1 | baseline | — | 198777 | 0 |
| Single-row UPDATE (comment) | 6462.5 tps | 6439.6–6522.5 | 154.7 | +3.0% | +4.6 µs | 194107 | 194107 |
| Single-row UPDATE (set_config) | 6174.6 tps | 3286.8–6410.5 | 162.0 | +7.3% | +11.9 µs | 158622 | 158622 |
| Single-row INSERT (baseline) | 5366.4 tps | 2952.5–7526.3 | 186.3 | baseline | — | 158299 | 0 |
| Single-row INSERT (comment) | 6192.1 tps | 2620.2–7319.1 | 161.5 | -15.4% | -24.8 µs | 161236 | 161236 |
| 10,000-row INSERT (baseline) | 17.3 ms/stmt | 15.2–20.4 | 1.7 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 55.8 ms/stmt | 52.9–63.2 | 5.6 | +222.5% | +3.9 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 22.0 ms/stmt | 21.7–27.0 | 2.2 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 255.9 ms/stmt | 255.6–259.7 | 25.6 | +1062.4% | +23.4 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) |
| --- | ---: | ---: | ---: |
| `none` — None (no lookup index) | 6044.4 tps (+9.3%, +15.3 µs/row) | 4694.1 tps (+29.5%, +62.9 µs/row) | 44.2 ms (+155.1%, +2.7 µs/row) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 4944.2 tps (+25.8%, +52.2 µs/row) | 4681.1 tps (+29.7%, +63.5 µs/row) | 65.7 ms (+279.3%, +4.8 µs/row) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 5429.3 tps (+18.5%, +34.1 µs/row) | 5625.7 tps (+15.6%, +27.7 µs/row) | 54.1 ms (+212.4%, +3.7 µs/row) |
| `record_id_hash` — Default partial hash (ADR-0008): `USING hash (record_id) WHERE record_id IS NOT NULL` | 4870.4 tps (+26.9%, +55.2 µs/row) | 5075.5 tps (+23.8%, +46.9 µs/row) | 61.7 ms (+256.1%, +4.4 µs/row) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 206820.2 | 204953.8–206911.4 | 120.9 | baseline | 25000 |
| auditstream export (redacted JSONL) | 173853.4 | 171760.2–175783.4 | 143.8 | +15.9% | 25000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 23.56 | 23.5–23.6 | 23.99 | 23.8–24.1 | 30 |
