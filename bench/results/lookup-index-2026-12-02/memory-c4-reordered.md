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
| Single-row UPDATE (baseline) | 194847.8 tps | 192327.4–195253.6 | 5.1 | baseline | — | 5820810 | 0 |
| Single-row UPDATE (comment) | 51585.5 tps | 50593.9–52615.7 | 19.4 | +73.5% | +14.3 µs | 1547132 | 1547132 |
| Single-row UPDATE (set_config) | 34165.7 tps | 33967.8–34423.4 | 29.3 | +82.5% | +24.1 µs | 1025030 | 1025030 |
| Single-row INSERT (baseline) | 206933.7 tps | 204775.6–207823.2 | 4.8 | baseline | — | 6191644 | 0 |
| Single-row INSERT (comment) | 59812.4 tps | 59423.4–60180.9 | 16.7 | +71.1% | +11.9 µs | 1793120 | 1793120 |
| 10,000-row INSERT (baseline) | 12.5 ms/stmt | 12.5–12.6 | 1.3 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 59.4 ms/stmt | 58.6–59.9 | 5.9 | +374.3% | +4.7 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 24.5 ms/stmt | 21.9–28.8 | 2.5 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 278.8 ms/stmt | 271.4–279.4 | 27.9 | +1035.9% | +25.4 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) | 20k history rows: new keys / key with 300k events |
| --- | ---: | ---: | ---: | ---: |
| `record_key` — Default B-tree on a hash of table and key (ADR-0008): `((jsonb_hash_extended(record_id, hashtext(table_name))), schema_name) WHERE record_id IS NOT NULL` | 51323.3 tps (+73.7%, +14.4 µs/row) | 34024.8 tps (+82.5%, +24.3 µs/row) | 52.4 ms (+318.8%, +4.0 µs/row) | 66.1 / 56.9 ms (×0.86) |
| `none` — None (no lookup index) | 54861.8 tps (+71.8%, +13.1 µs/row) | 30917.5 tps (+84.1%, +27.2 µs/row) | 40.8 ms (+226.2%, +2.8 µs/row) | 51.4 / 42.8 ms (×0.83) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 51751.3 tps (+73.4%, +14.2 µs/row) | 33654.8 tps (+82.7%, +24.6 µs/row) | 63.7 ms (+409.2%, +5.1 µs/row) | 69.9 / 90.9 ms (×1.30) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 53191.2 tps (+72.7%, +13.7 µs/row) | 33765.9 tps (+82.7%, +24.5 µs/row) | 51.3 ms (+309.7%, +3.9 µs/row) | 66.7 / 59.8 ms (×0.90) |
| `table_record` — B-tree: `(table_name, record_id) WHERE record_id IS NOT NULL` | 51905.6 tps (+73.4%, +14.1 µs/row) | 32171.6 tps (+83.5%, +26.0 µs/row) | 65.0 ms (+419.3%, +5.2 µs/row) | 69.5 / 85.9 ms (×1.23) |
| `record_id_hash` — Partial hash of releases up to 0.2: `USING hash (record_id) WHERE record_id IS NOT NULL` | 48296.1 tps (+75.2%, +15.6 µs/row) | 31546.5 tps (+83.8%, +26.6 µs/row) | 52.2 ms (+316.8%, +4.0 µs/row) | 61.4 / 869.4 ms (×14.15) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 198068.8 | 197697.6–201017.0 | 25.2 | baseline | 5000 |
| auditstream export (redacted JSONL) | 179863.2 | 179429.8–180667.0 | 27.8 | +9.2% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 5.43 | 5.4–5.5 | 5.57 | 5.6–5.7 | 10 |
