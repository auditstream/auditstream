# Auditstream Benchmark Report

- **PostgreSQL:** `PostgreSQL 19.0 (Debian 19.0-2.pgdg13+1) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit`
- **Commit:** `5c3e737`
- **Environment:** `linux/x86_64` · `AMD Ryzen 9 9950X3D 16-Core Processor` (8 cores, 31185 MiB RAM)
- **pgbench:** `-M prepared -c 4 -j 2 -T 10`
- **Sampling:** `3 sample(s)` (median reported), warmup `2s`, bulk iterations `3`
- **Export / History:** `25000` seeded rows, `30` history lookups/sample

## Core Capture Workloads (Default D2 Schema)

| Workload | Median | Min–Max | µs / row | Overhead (%) | Extra µs / row | Rows Written | Rows Captured |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single-row UPDATE (baseline) | 206882.8 tps | 206868.0–207205.0 | 4.8 | baseline | — | 6205910 | 0 |
| Single-row UPDATE (comment) | 55142.5 tps | 54941.9–55242.0 | 18.1 | +73.3% | +13.3 µs | 1652404 | 1652404 |
| Single-row UPDATE (set_config) | 35379.0 tps | 35174.9–35448.9 | 28.3 | +82.9% | +23.4 µs | 1059457 | 1059457 |
| Single-row INSERT (baseline) | 216185.2 tps | 215238.4–216293.9 | 4.6 | baseline | — | 6473356 | 0 |
| Single-row INSERT (comment) | 62682.9 tps | 58308.9–62733.3 | 16.0 | +71.0% | +11.3 µs | 1836171 | 1836171 |
| 10,000-row INSERT (baseline) | 12.6 ms/stmt | 12.5–12.6 | 1.3 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 55.3 ms/stmt | 54.1–55.7 | 5.5 | +340.3% | +4.3 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 19.1 ms/stmt | 18.7–19.4 | 1.9 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 261.0 ms/stmt | 260.9–261.1 | 26.1 | +1267.0% | +24.2 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) |
| --- | ---: | ---: | ---: |
| `none` — None (no lookup index) | 56741.5 tps (+72.6%, +12.8 µs/row) | 36144.5 tps (+82.5%, +22.8 µs/row) | 41.0 ms (+226.4%, +2.8 µs/row) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 53246.6 tps (+74.3%, +13.9 µs/row) | 34398.7 tps (+83.4%, +24.2 µs/row) | 64.4 ms (+412.7%, +5.2 µs/row) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 54447.6 tps (+73.7%, +13.5 µs/row) | 35147.4 tps (+83.0%, +23.6 µs/row) | 53.4 ms (+325.6%, +4.1 µs/row) |
| `record_id_hash` — Default partial hash (ADR-0008): `USING hash (record_id) WHERE record_id IS NOT NULL` | 54963.4 tps (+73.4%, +13.4 µs/row) | 35103.3 tps (+83.0%, +23.7 µs/row) | 51.6 ms (+311.2%, +3.9 µs/row) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 207845.4 | 206050.6–208723.9 | 120.3 | baseline | 25000 |
| auditstream export (redacted JSONL) | 172612.5 | 170177.5–174494.2 | 144.8 | +17.0% | 25000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 23.74 | 23.6–23.7 | 24.11 | 24.1–24.7 | 30 |
