# Auditstream Benchmark Report

- **PostgreSQL:** `PostgreSQL 19.0 (Debian 19.0-2.pgdg13+1) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit`
- **Commit:** `75eb8df`
- **Environment:** `linux/x86_64` · `AMD Ryzen 9 9950X3D 16-Core Processor` (8 cores, 31185 MiB RAM)
- **pgbench:** `-M prepared -c 4 -j 2 -T 10`
- **Sampling:** `3 sample(s)` (median reported), warmup `2s`, bulk iterations `3`
- **Export / History:** `5000` seeded rows, `10` history lookups/sample

## Core Capture Workloads (Default D2 Schema)

| Workload | Median | Min–Max | µs / row | Overhead (%) | Extra µs / row | Rows Written | Rows Captured |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single-row UPDATE (baseline) | 165127.3 tps | 151272.8–174139.9 | 6.1 | baseline | — | 4902314 | 0 |
| Single-row UPDATE (comment) | 17991.0 tps | 15767.0–34900.2 | 55.6 | +89.1% | +49.5 µs | 686110 | 686110 |
| Single-row UPDATE (set_config) | 27404.5 tps | 27163.0–31844.3 | 36.5 | +83.4% | +30.4 µs | 863639 | 863639 |
| Single-row INSERT (baseline) | 199119.5 tps | 186044.4–203796.3 | 5.0 | baseline | — | 5886090 | 0 |
| Single-row INSERT (comment) | 55930.4 tps | 54638.3–57352.0 | 17.9 | +71.9% | +12.9 µs | 1678265 | 1678265 |
| 10,000-row INSERT (baseline) | 12.7 ms/stmt | 12.7–12.7 | 1.3 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 58.9 ms/stmt | 58.6–60.5 | 5.9 | +362.0% | +4.6 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 19.4 ms/stmt | 19.0–19.5 | 1.9 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 268.5 ms/stmt | 267.6–273.3 | 26.8 | +1285.6% | +24.9 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) | 20k history rows: new keys / key with 300k events |
| --- | ---: | ---: | ---: | ---: |
| `none` — None (no lookup index) | 53470.6 tps (+67.6%, +12.6 µs/row) | 33155.4 tps (+79.9%, +24.1 µs/row) | 41.4 ms (+225.0%, +2.9 µs/row) | 51.8 / 42.6 ms (×0.82) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 50738.6 tps (+69.3%, +13.7 µs/row) | 32924.3 tps (+80.1%, +24.3 µs/row) | 65.9 ms (+417.3%, +5.3 µs/row) | 70.4 / 89.8 ms (×1.28) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 52600.2 tps (+68.1%, +13.0 µs/row) | 34143.4 tps (+79.3%, +23.2 µs/row) | 53.4 ms (+318.9%, +4.1 µs/row) | 66.9 / 59.6 ms (×0.89) |
| `record_id_hash` — Partial hash of releases up to 0.2: `USING hash (record_id) WHERE record_id IS NOT NULL` | 53680.3 tps (+67.5%, +12.6 µs/row) | 34416.0 tps (+79.2%, +23.0 µs/row) | 52.3 ms (+310.0%, +4.0 µs/row) | 60.9 / 872.9 ms (×14.32) |
| `table_record` — B-tree: `(table_name, record_id) WHERE record_id IS NOT NULL` | 49347.5 tps (+70.1%, +14.2 µs/row) | 32508.9 tps (+80.3%, +24.7 µs/row) | 68.0 ms (+433.8%, +5.5 µs/row) | 71.3 / 86.7 ms (×1.22) |
| `record_key` — Default B-tree on a hash of table and key (ADR-0008): `((jsonb_hash_extended(record_id, hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL` | 49925.6 tps (+69.8%, +14.0 µs/row) | 30761.9 tps (+81.4%, +26.5 µs/row) | 53.9 ms (+322.9%, +4.1 µs/row) | 66.4 / 58.2 ms (×0.88) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 188844.4 | 184640.9–192677.5 | 26.5 | baseline | 5000 |
| auditstream export (redacted JSONL) | 175838.0 | 174714.0–177286.3 | 28.4 | +6.9% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 5.54 | 5.5–5.6 | 5.69 | 5.6–5.8 | 10 |
