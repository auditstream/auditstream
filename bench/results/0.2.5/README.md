# Benchmark results for 0.2.5

Run on 2026-12-01 with the published CLI 0.2.5 (`auditstream-x86_64-unknown-linux-musl.tar.xz`) and the capture SQL of the tag `auditstream-v0.2.5` (`5c3e737`). PostgreSQL 19.0 in the container `postgres:19` with `shared_buffers=512MB` and `max_wal_size=4GB`, psql and pgbench 18.6 outside of it, on an AMD Ryzen 9 9950X3D with 8 CPUs available to the system, 31 GiB of memory and an NVMe disk (btrfs on LUKS). Other containers were idle on the machine.

"Memory" means data on `tmpfs` with `fsync=off`, `synchronous_commit=off` and `full_page_writes=off`. "Disk" means `fsync=on` and `synchronous_commit=on`.

| File | Server | Command |
| --- | --- | --- |
| `memory-c4` | memory | `cargo xtask bench --clients 4 --jobs 2` + the options below |
| `durable-c16` | disk | `cargo xtask bench --clients 16 --jobs 8` + the options below |
| [`workloads-memory.txt`](workloads-memory.txt) | memory | `bench/capture/workloads.sh 10 3` |
| [`durable-rows.txt`](durable-rows.txt) | disk | `bench/capture/durable.sh 10 12` |
| [`scale-500k.txt`](scale-500k.txt) | disk | `bench/scale/run.sh 500000` |
| [`pgbouncer-64-clients.txt`](pgbouncer-64-clients.txt) | memory, behind PgBouncer 1.26.1 in transaction mode with 8 server connections | `BENCH_CLIENTS=64 BENCH_SECONDS=15 bench/poolers/run.sh` |

Options of `cargo xtask bench`: `--duration 10 --warmup-secs 2 --samples 3 --bulk-runs 3 --export-rows 25000 --history-runs 30 --auditstream-bin <the CLI>`.

`DATABASE_URL` names an empty server for each command, and `AUDITSTREAM_BIN` the CLI. The PgBouncer container is the one in [`bench/poolers`](../../poolers/README.md#local-run-postgresql--pgbouncer-126) with `DEFAULT_POOL_SIZE=8`.

Every run checks that no transaction failed and that the history has one row per row written.

## How to read them

- "Overhead" and "throughput" compare the same table with and without capture. "µs / row" is the time divided by the rows of all clients together, so it is not the latency of one statement.
- The memory runs show what capture costs when the CPU is the limit. They are close to the worst case.
- **Disk, single rows:** the time of a commit on this disk changes between one run and the next more than between a table with and one without capture. `durable-rows.txt` alternates both 12 times: the medians of the pairs are −1.4 % (`UPDATE`) and −3.5 % (`INSERT`), and single pairs range from −72 % to +106 %. Do not read a cost of capture from these numbers or from the single-row rows of `durable-c16`; they only show that it is smaller than the variation of the disk.
- **`history` in `memory-c4` and `durable-c16`** reads a table that has no capture, so the CLI cannot complete the key and scans the partition. `scale-500k.txt` measures `history --record-id` on a captured table.

PgBouncer: 4,507,076 transactions (4,007,327 in the six runs and 499,749 in the leak test), 0 failed, 0 without their row in the history. The six runs give every transaction the same actor, so only the leak test, where transactions with `set_config` and without an actor share the server connections, can show an actor reaching another transaction: 0 did.
