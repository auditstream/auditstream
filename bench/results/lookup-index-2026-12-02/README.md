# Lookup index shapes, 2026-12-02

Measurements behind the amendment of [ADR-0008](../../../docs/decisions/0008-history-lookup-index.md) (#206), run on commit `75eb8df` (auditstream/auditstream#300) with the CLI built from it. PostgreSQL 19.0 in the container `postgres:19` with data on `tmpfs`, `fsync=off`, `synchronous_commit=off`, `full_page_writes=off`, `shared_buffers=512MB` and `max_wal_size=4GB`, on an AMD Ryzen 9 9950X3D with 8 CPUs available to the system. Other containers were idle.

| File | Command |
| --- | --- |
| `memory-c4-run1`, `memory-c4-run2` | `cargo xtask bench --clients 4 --jobs 2 --duration 10 --warmup-secs 2 --samples 3 --bulk-runs 3 --export-rows 5000 --history-runs 10 --auditstream-bin target/release/auditstream`, twice |
| `memory-c4-reordered` | The same, with the variants of `xtask/src/bench/mod.rs` reordered by hand for this run only: `record_key` first and `record_id_hash` last |
| [`set-config-interleaved.txt`](set-config-interleaved.txt) | [`set-config-interleaved.sh 3`](set-config-interleaved.sh) |

`DATABASE_URL` names an empty server for each command.

## How to read them

- The column "20k history rows: new keys / key with 300k events" of the lookup index variants is the hot-row case of #206. `xtask` inserts 20,000 history rows with new keys, then 300,000 with one key, then 20,000 more with that key, and reports the medians and their ratio.
- **Hot row.** The hash index takes 14.2 to 14.7 times as long for the key that has 300,000 events. `record_key` takes 0.86 to 0.88 times as long.
- **10,000-row `INSERT`.** `record_key` takes 52.4 to 53.9 ms in the three runs, `record_id_hash` 52.2 to 52.4 ms, `table_record` 64.1 to 68.0 ms, and no lookup index 40.6 to 41.4 ms.
- **Single-row `UPDATE`.** Whichever variant runs last measures less:
  - `record_key`, last in runs 1 and 2: 28,556 and 30,762 tps with `set_config`, against 34,454 and 34,416 for `record_id_hash`.
  - With the order reversed, `record_key` measures 34,025 and `record_id_hash`, now last, 31,546 (and 48,296 with a comment, the lowest of that run).
  - The core workloads of run 1 use `record_key` too, the default index: 34,756 tps with `set_config`.
  - `set-config-interleaved.txt` alternates the hash index, `record_key`, and `record_key` without deduplication in three rounds. Apart from round 1, which ran while the machine was busy, they are within 8 % of each other and none is ahead in both rounds.
