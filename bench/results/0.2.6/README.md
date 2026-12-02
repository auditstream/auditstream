# Benchmark results for 0.2.6

0.2.6 replaced the lookup index (#206, ADR-0008), so only the 500,000-event run was measured again. The other results of [0.2.5](../0.2.5/README.md) still hold, and [`lookup-index-2026-12-02`](../lookup-index-2026-12-02/README.md) compares the index shapes.

Run on 2026-12-02 with the published CLI 0.2.6 (`auditstream-x86_64-unknown-linux-musl.tar.xz`, checked against `sha256.sum`). PostgreSQL 19.0 in the container `postgres:19`, on disk (`fsync=on`), `shared_buffers=512MB`, `max_wal_size=4GB`, with the same machine and other containers idle as for 0.2.5.

| File | Command |
| --- | --- |
| [`scale-500k.txt`](scale-500k.txt) | `bench/scale/run.sh 500000` |

**The lookup query changed.** For 0.2.5, `bench/scale/run.sh` looked up with `WHERE record_id = …` alone, which the hash index of 0.2.5 served. The index of 0.2.6 needs the table and its own key in the query. The script now uses the conditions that `auditstream history --table public.invoice --record-id <id>` sends: the schema, the table, the key, the index key, sorted by time with `LIMIT 50`. The single lookup (0.113 ms) and the concurrent lookups (178,354 per second) therefore measure another query than in 0.2.5 (0.054 ms and 224,843 per second). The CLI, which sends that query in both versions, takes 5.7 ms (p50) against 5.4 ms in 0.2.5.
