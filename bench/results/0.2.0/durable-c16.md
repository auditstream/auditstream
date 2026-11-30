# Auditstream Benchmark Report

- **PostgreSQL:** `PostgreSQL 19.0 (Debian 19.0-2.pgdg13+1) on x86_64-pc-linux-gnu, compiled by gcc (Debian 14.2.0-19) 14.2.0, 64-bit`
- **Commit:** `1db6e7f`
- **Environment:** `linux/x86_64` · `AMD Ryzen 9 9950X3D 16-Core Processor` (8 cores, 31185 MiB RAM)
- **pgbench:** `-M prepared -c 16 -j 8 -T 10`
- **Sampling:** `3 sample(s)` (median reported), warmup `2s`, bulk iterations `3`
- **Export / History:** `5000` seeded rows, `10` history lookups/sample

## Core Capture Workloads (Default D2 Schema)

| Workload | Median | Min–Max | µs / row | Overhead (%) | Extra µs / row | Rows Written | Rows Captured |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| Single-row UPDATE (baseline) | 6591.1 tps | 6517.5–6688.8 | 151.7 | baseline | — | 197962 | 0 |
| Single-row UPDATE (comment) | 6151.8 tps | 6122.9–6309.5 | 162.6 | +6.7% | +10.8 µs | 185868 | 185868 |
| Single-row UPDATE (set_config) | 6326.8 tps | 2913.6–6364.2 | 158.1 | +4.0% | +6.3 µs | 156095 | 156095 |
| Single-row INSERT (baseline) | 4734.0 tps | 3825.7–7405.9 | 211.2 | baseline | — | 159649 | 0 |
| Single-row INSERT (comment) | 6017.9 tps | 2758.5–7138.2 | 166.2 | -27.1% | -45.1 µs | 159174 | 159174 |
| 10,000-row INSERT (baseline) | 13.6 ms/stmt | 12.9–14.2 | 1.4 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 56.6 ms/stmt | 56.3–57.9 | 5.7 | +315.4% | +4.3 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 24.0 ms/stmt | 23.9–24.2 | 2.4 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 263.9 ms/stmt | 259.3–268.5 | 26.4 | +1001.2% | +24.0 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) |
| --- | ---: | ---: | ---: |
| `none` — None (no lookup index) | 4521.2 tps (+31.4%, +69.5 µs/row) | 5322.1 tps (+19.3%, +36.2 µs/row) | 64.1 ms (+370.8%, +5.1 µs/row) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 6393.5 tps (+3.0%, +4.7 µs/row) | 5535.3 tps (+16.0%, +28.9 µs/row) | 89.0 ms (+553.6%, +7.5 µs/row) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 6802.4 tps (-3.2%, -4.7 µs/row) | 6214.0 tps (+5.7%, +9.2 µs/row) | 73.4 ms (+438.9%, +6.0 µs/row) |
| `record_id_hash` — Default partial hash (ADR-0008): `USING hash (record_id) WHERE record_id IS NOT NULL` | 6676.6 tps (-1.3%, -1.9 µs/row) | 5841.6 tps (+11.4%, +19.5 µs/row) | 79.4 ms (+483.3%, +6.6 µs/row) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 86334.5 | 57226.0–86619.9 | 57.9 | baseline | 5000 |
| auditstream export (redacted JSONL) | 71839.9 | 53196.4–80338.6 | 69.6 | +16.8% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 6.17 | 6.1–6.3 | 6.28 | 6.3–8.3 | 10 |
