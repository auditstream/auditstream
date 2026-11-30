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
| Single-row UPDATE (baseline) | 188715.3 tps | 188545.3–188932.8 | 5.3 | baseline | — | 5661023 | 0 |
| Single-row UPDATE (comment) | 50896.8 tps | 50756.9–51341.3 | 19.6 | +73.0% | +14.3 µs | 1529729 | 1529729 |
| Single-row UPDATE (set_config) | 32369.0 tps | 32158.9–32435.2 | 30.9 | +82.8% | +25.6 µs | 969490 | 969490 |
| Single-row INSERT (baseline) | 200872.5 tps | 200698.9–201111.9 | 5.0 | baseline | — | 6025861 | 0 |
| Single-row INSERT (comment) | 57264.8 tps | 57126.9–57937.6 | 17.5 | +71.5% | +12.5 µs | 1723029 | 1723029 |
| 10,000-row INSERT (baseline) | 10.5 ms/stmt | 10.4–10.6 | 1.1 | baseline | — | 90000 | 0 |
| 10,000-row INSERT (comment) | 52.8 ms/stmt | 52.3–53.0 | 5.3 | +401.4% | +4.2 µs | 90000 | 90000 |
| 10,000-row UPDATE (baseline) | 17.1 ms/stmt | 17.1–17.7 | 1.7 | baseline | — | 90000 | 0 |
| 10,000-row UPDATE (comment) | 256.5 ms/stmt | 255.2–257.5 | 25.7 | +1401.4% | +23.9 µs | 90000 | 90000 |

## Lookup Index Variants

| Variant | UPDATE comment (tps / cost) | UPDATE `set_config` (tps / cost) | 10k INSERT (ms / cost) |
| --- | ---: | ---: | ---: |
| `none` — None (no lookup index) | 52136.5 tps (+72.4%, +13.9 µs/row) | 32975.0 tps (+82.5%, +25.0 µs/row) | 37.6 ms (+256.8%, +2.7 µs/row) |
| `current` — Legacy composite B-tree: `(table_name, record_id, occurred_at)` | 49086.2 tps (+74.0%, +15.1 µs/row) | 31610.4 tps (+83.2%, +26.3 µs/row) | 61.0 ms (+479.5%, +5.0 µs/row) |
| `table_occurred_at` — Narrow: `(table_name, occurred_at DESC)` | 50338.9 tps (+73.3%, +14.6 µs/row) | 32226.8 tps (+82.9%, +25.7 µs/row) | 48.7 ms (+362.7%, +3.8 µs/row) |
| `record_id_hash` — Default partial hash (ADR-0008): `USING hash (record_id) WHERE record_id IS NOT NULL` | 50198.7 tps (+73.4%, +14.6 µs/row) | 27607.0 tps (+85.4%, +30.9 µs/row) | 48.9 ms (+364.3%, +3.8 µs/row) |

## CLI Export Throughput (`auditstream export`)

| Workload | Median (events/s) | Min–Max (events/s) | Elapsed (ms) | Overhead (%) | Rows Exported |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream export (plain JSONL) | 121956.2 | 121251.1–123156.3 | 41.0 | baseline | 5000 |
| auditstream export (redacted JSONL) | 111382.3 | 111099.8–113173.5 | 44.9 | +8.7% | 5000 |

## CLI History Lookup Latency (`auditstream history`)

| Workload | p50 (ms) | p50 Min–Max (ms) | p99 (ms) | p99 Min–Max (ms) | Queries / Sample |
| --- | ---: | ---: | ---: | ---: | ---: |
| auditstream history (--table public.invoice --record-id) | 6.26 | 6.2–6.3 | 6.31 | 6.3–6.3 | 10 |
