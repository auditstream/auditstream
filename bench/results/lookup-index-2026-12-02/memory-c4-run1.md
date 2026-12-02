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
| Single-row UPDATE (baseline) | 200988.8 tps | 198769.9–201329.9 | 5.0 | baseline | — | 6007345 | 0 |
| Single-row UPDATE (comment) | 53751.1 tps | 53737.3–54107.0 | 18.6 | +73.3% | +13.6 µs | 1615103 | 1615103 |
| Single-row UPDATE (set_config) | 34755.8 tps | 34681.1–34963.9 | 28.8 | +82.7% | +23.8 µs | 1043452 | 1043452 |
| Single-row INSERT (baseline) | 213791.4 tps | 213051.4–214773.4 | 4.7 | baseline | — | 6412383 | 0 |
| Single-row INSERT (comment) | 60854.6 tps | 60545.9–61247.7 | 16.4 | +71.5% | +11.8 µs | 1825412 | 1825412 |
| 10,000-row INSERT (baseline) | 12.5 ms/stmt | 12.4–12.7 | 1.3 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 57.8 ms/stmt | 57.3–57.8 | 5.8 | +361.0% | +4.5 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 19.2 ms/stmt | 18.5–19.7 | 1.9 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 267.2 ms/stmt | 266.2–267.8 | 26.7 | +1289.1% | +24.8 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) | 20k history rows: new keys / key with 300k events |
| --- | ---: | ---: | ---: | ---: |
| `none` — None (no lookup index) | 56102.4 tps (+72.1%, +12.8 µs/row) | 35296.9 tps (+82.4%, +23.4 µs/row) | 40.6 ms (+223.9%, +2.8 µs/row) | 51.3 / 42.3 ms (×0.83) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 52079.5 tps (+74.1%, +14.2 µs/row) | 33962.6 tps (+83.1%, +24.5 µs/row) | 64.7 ms (+416.2%, +5.2 µs/row) | 69.4 / 90.1 ms (×1.30) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 53499.1 tps (+73.4%, +13.7 µs/row) | 34072.1 tps (+83.0%, +24.4 µs/row) | 52.2 ms (+316.3%, +4.0 µs/row) | 66.7 / 60.0 ms (×0.90) |
| `record_id_hash` — Partial hash of releases up to 0.2: `USING hash (record_id) WHERE record_id IS NOT NULL` | 54215.9 tps (+73.0%, +13.5 µs/row) | 34454.2 tps (+82.9%, +24.0 µs/row) | 52.4 ms (+318.1%, +4.0 µs/row) | 61.2 / 897.8 ms (×14.68) |
| `table_record` — B-tree: `(table_name, record_id) WHERE record_id IS NOT NULL` | 51399.5 tps (+74.4%, +14.5 µs/row) | 34249.7 tps (+83.0%, +24.2 µs/row) | 64.1 ms (+412.0%, +5.2 µs/row) | 70.5 / 85.8 ms (×1.22) |
| `record_key` — Default B-tree on a hash of table and key (ADR-0008): `((jsonb_hash_extended(record_id, hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL` | 51650.1 tps (+74.3%, +14.4 µs/row) | 28556.2 tps (+85.8%, +30.0 µs/row) | 53.2 ms (+324.7%, +4.1 µs/row) | 66.3 / 58.3 ms (×0.88) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 196228.6 | 195477.3–199438.7 | 25.5 | baseline | 5000 |
| auditstream export (redacted JSONL) | 175193.0 | 162584.0–175738.1 | 28.5 | +10.7% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 5.63 | 5.6–5.7 | 5.84 | 5.7–5.9 | 10 |
