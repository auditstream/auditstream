# Auditstream Benchmark Report

- **PostgreSQL:** `PostgreSQL 19.0 (Debian 19.0-2.pgdg13+1) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit`
- **Commit:** `1db6e7f`
- **Environment:** `linux/x86_64` · `AMD Ryzen 9 9950X3D 16-Core Processor` (8 cores, 31185 MiB RAM)
- **pgbench:** `-M prepared -c 4 -j 2 -T 10`
- **Sampling:** `3 sample(s)` (median reported), warmup `2s`, bulk iterations `3`
- **Export / History:** `5000` seeded rows, `10` history lookups/sample

## Core Capture Workloads (Default D2 Schema)

| Workload | Median | Min–Max | µs / row | Overhead (%) | Extra µs / row | Rows Written | Rows Captured |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single-row UPDATE (baseline) | 1413.3 tps | 1313.9–1567.6 | 707.6 | baseline | — | 42965 | 0 |
| Single-row UPDATE (comment) | 1691.0 tps | 653.1–1886.1 | 591.4 | -19.7% | -116.2 µs | 42315 | 42315 |
| Single-row UPDATE (set_config) | 1452.0 tps | 213.7–1859.7 | 688.7 | -2.7% | -18.9 µs | 35259 | 35259 |
| Single-row INSERT (baseline) | 1673.7 tps | 816.4–1829.7 | 597.5 | baseline | — | 43200 | 0 |
| Single-row INSERT (comment) | 1104.1 tps | 982.9–1840.1 | 905.8 | +34.0% | +308.3 µs | 39281 | 39281 |
| 10,000-row INSERT (baseline) | 13.2 ms/stmt | 12.9–13.8 | 1.3 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 54.9 ms/stmt | 51.2–56.5 | 5.5 | +315.2% | +4.2 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 23.0 ms/stmt | 21.6–25.3 | 2.3 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 253.4 ms/stmt | 250.8–259.7 | 25.3 | +1000.9% | +23.0 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) |
| --- | ---: | ---: | ---: |
| `none` — None (no lookup index) | 1609.3 tps (-13.9%, -86.2 µs/row) | 1115.3 tps (+21.1%, +189.1 µs/row) | 41.0 ms (+210.3%, +2.8 µs/row) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 1319.2 tps (+6.7%, +50.5 µs/row) | 1394.1 tps (+1.4%, +9.7 µs/row) | 66.2 ms (+400.9%, +5.3 µs/row) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 1329.2 tps (+5.9%, +44.7 µs/row) | 1431.1 tps (-1.3%, -8.8 µs/row) | 57.4 ms (+334.1%, +4.4 µs/row) |
| `record_id_hash` — Default partial hash (ADR-0008): `USING hash (record_id) WHERE record_id IS NOT NULL` | 1633.7 tps (-15.6%, -95.5 µs/row) | 1546.8 tps (-9.5%, -61.1 µs/row) | 55.5 ms (+320.3%, +4.2 µs/row) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 67937.6 | 66681.4–79538.0 | 73.6 | baseline | 5000 |
| auditstream export (redacted JSONL) | 71375.4 | 68941.3–85849.5 | 70.1 | -5.1% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 6.27 | 6.2–6.3 | 6.35 | 6.3–6.5 | 10 |
