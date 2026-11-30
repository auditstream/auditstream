# Benchmark results for 0.2.0

Output of `cargo xtask bench` on 2026-11-29, commit `1db6e7f` (the engine code of 0.2.0), PostgreSQL 19.0 in the container `postgres:19` with `shared_buffers=512MB` and `max_wal_size=4GB`, on an AMD Ryzen 9 9950X3D with 8 CPUs available to the system, 31 GiB of memory and an NVMe disk behind device-mapper. Other containers were idle on the machine.

| Files | Server | Command |
| --- | --- | --- |
| `durable-c16` | data on disk, `fsync=on`, `synchronous_commit=on` | `cargo xtask bench --clients 16 --jobs 8` + the options below |
| `durable-c4` | data on disk, `fsync=on`, `synchronous_commit=on` | `cargo xtask bench --clients 4 --jobs 2` + the options below |
| `memory-c4` | data on `tmpfs`, `fsync=off`, `synchronous_commit=off`, `full_page_writes=off` | `cargo xtask bench --clients 4 --jobs 2` + the options below |

Options: `--duration 10 --warmup-secs 2 --samples 3 --bulk-runs 3 --export-rows 5000 --history-runs 10`.

How to read them:

- "Overhead" is the throughput lost against the same table without capture. "µs / row" is the time divided by the rows of all clients together, so it is not the latency of one statement.
- `memory-c4` shows what capture costs when the CPU is the limit. It is close to the worst case.
- In the `durable` runs the commits wait for the disk. `durable-c16` loses 6.7 % on single-row `UPDATE`; its single-row `INSERT` and everything single-row in `durable-c4` vary more between samples (see Min–Max) than with and without capture, so they say nothing about its cost.
