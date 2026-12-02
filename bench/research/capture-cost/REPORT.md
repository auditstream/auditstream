# Capture cost research (#319): report

What it costs to capture a change, where that cost goes, and how far each way of capturing can bring it down without losing what Auditstream guarantees. 21 experiments, E001 to E021, on 2026-12-02. Each has its question and answer in [`LEDGER.md`](LEDGER.md) and its script in its directory.

## Summary

- **`capture()` today** costs 35 to 41 µs of server CPU per single-row `UPDATE` without an actor, and 53 to 61 µs with the actor in a comment. On a 4-CPU server that came to 47,000 to 65,000 audited single-row `UPDATE`s per second without an actor, and 36,000 to 49,000 with one, against 136,000 to 195,000 without auditing (E010, E013, E018).
- **Where it goes:**
  - the history `INSERT`, 22 to 25 µs;
  - reading the actor from the comment, 17 to 21 µs (63 µs in a 3,000-character statement);
  - PL/pgSQL setting up each expression once per transaction: 8 to 19 µs of every single-row transaction, about 0.11 µs per expression.
- **Faster PL/pgSQL gains little.** The best rewrite saved 3 to 7 µs (about 5.5%) and cost more on multi-row statements.
- **A native trigger** records the same events in the same transaction for 4 to 5.6 times less CPU. Single-row `UPDATE`s with a comment rose from 50,000 to 130,000 per second.
  - It held every invariant under concurrent writers and DDL, once its locks are taken in the executor's order.
  - Written in Rust with pgrx, it was within 10% to 12% of C.
  - It has to be closed to other roles when it is created.
- **Capture without a trigger**, from logical decoding, leaves the writer's cost at no auditing's level and built the same events. It trades the in-transaction guarantee, the database role (`db_user`) and the comment transport for an asynchronous consumer and a replication slot to operate.
- **The WAL message route** cut the commit path to 4 to 5 µs per row, but cost more CPU in total than the native trigger. Any role could forge its events unless a `pg_catalog` function is revoked.

## Guarantees and question

Auditstream promises three things:
- every committed change is recorded, in the same transaction;
- the event carries the actor its writer claimed;
- the application cannot alter the history.

The question was which way of capturing costs least while keeping these guarantees, or what it costs to give one up.

## Method

- **Server.** PostgreSQL 19.0 in Docker, a fresh server for every run, on one x86_64 machine with 8 CPUs. The server is pinned to 4 CPUs, pgbench to 2.
  - The `memory` server keeps data on tmpfs with `fsync`, `synchronous_commit` and `full_page_writes` off, to measure CPU.
  - The `disk` server keeps all three on (E012).
- **Metric.** Server CPU per transaction: the usage of the server's cgroup, every backend and background process included, divided by committed transactions. It is reported over the same statement on a table without auditing. Throughput is reported alongside.
- **Repetition.** In general, two runs of five interleaved rounds (4 to 8 s each), with the median of the rounds. Where noted, variants are compared round by round (paired).
- **Correctness before speed.** A variant counted only if it recorded the same events as `capture()`:
  - the same equivalence cases, from 18 to 63 depending on the experiment, compared event by event in order;
  - history rows against committed `UPDATE`s times rows after every measured workload;
  - amcheck on every index;
  - under concurrency (E011, E020), every row's events carry `v` = 1..n exactly once, with `before.v` = `after.v` − 1.
- **Evidence.** Every run recorded the state of the machine and the server before and after it. Raw outputs and each experiment's full write-up are kept outside the repository, with checksums. The numbers below are from them; anything not measured is listed as not checked.

## Results by track

**1. `capture()` in PL/pgSQL.** Server CPU per `UPDATE`:

| Part | Cost | Experiment |
| --- | --- | --- |
| firing a trigger, entering PL/pgSQL | 0.3 µs, 1 µs | E001, E002 |
| the history `INSERT` | 22 to 25 µs; its three `CHECK`s 4.6 µs, its lookup index 2.6 to 3.5 µs | E002, E003 |
| the actor in a comment | 17.5 µs (short statement), 63 µs (3,000 characters), 6.3 µs per row of a 100-row `UPDATE` | E004 |
| `set_config` or JWT instead | 8 µs, 12 µs | E004 |
| setting up each expression once per transaction | 0.11 µs per expression (25 to 200, linear); 8.3 µs of `capture()` without an actor, 18.6 µs with a comment | E013, E016 |
| one `INSERT ... SELECT` per 100-row statement instead of per row | 6.1 against 14.3 µs per row | E005 |
| PL/pgSQL rewrites of the actor block | best −3.2 µs (comment) and −7.2 µs (long statement), +1.4 to 1.5 µs per row on multi-row statements; others +1.5 to +5.4 µs | E013 |

**2. A native trigger** (research prototypes, same events as `capture()`):

| | `capture()` | native | Experiment |
| --- | ---: | ---: | --- |
| single-row `UPDATE`, no actor | 36 µs | 8.9 µs | E009 |
| single-row `UPDATE`, actor in a comment | 53.4 µs | 9.5 µs | E009 |
| per row of a 100-row `UPDATE` | 21.7 µs | 7.5 µs | E009 |
| single-row `UPDATE`s per second, comment | 50,000 | 130,000 | E009 |
| durable commits, 32 clients | 50 to 75 µs | 15 to 22 µs | E012 |

- **Consistency.** Under 8 concurrent writers with savepoints, rollbacks and deadlocks, and DDL on the history every few hundred milliseconds, no event was lost, duplicated or added (E011).
- **Lock order.** The prototype first locked only the leaf partition. That deadlocked with DDL 20 times in two runs, and 18 of those cancelled an application transaction. Locking the parent first removed them all, for at most 0.2 µs per row (E020).
- **Rust.** The same function in Rust with pgrx gave identical events. Calling into Rust cost about nothing, and the full function cost 0.43 to 0.52 µs per row more than C on 100-row statements (E019).
- **Privileges.** A native function with `PUBLIC`'s default `EXECUTE` let a role without `INSERT` on the history write rows into it, by attaching the function to its own table. A `REVOKE` afterwards did not stop a trigger created before it. `capture()` is closed to such roles (E021).

**3. The event as a WAL message**, plus a consumer that inserts it (E006, E010, E012, E015):
- **Writer:** 4.2 to 5.0 µs per row; 158,000 to 164,000 single-row `UPDATE`s per second; 7 to 11 µs with durable commits.
- **Writer and SQL consumer:** 20.4 to 21.8 µs per event, more than the native trigger.
- **Keeping up:** one consumer did not keep up with four writers, and the slot's WAL filled the 12 GB server once.
- **Forgery:** with PostgreSQL 19's defaults any role can call `pg_logical_emit_message()`. A role with no privilege on the history wrote events that the consumer recorded for rows never changed. `REVOKE EXECUTE ... FROM PUBLIC` stopped it.

**4. Capture without a trigger:** the table in a publication, events built from logical decoding (E014, E017, E018).
- **Writer:** −0.44 to 1.37 µs per row, within the spread of no auditing, which kept its throughput. `REPLICA IDENTITY FULL` added 31 to 33 bytes of WAL per row.
- **Events:** a C output plugin built `capture()`'s events in 19 of 19 cases, with the actor sent as a transactional message. Replays were absorbed by the change's LSN.
- **Writer and SQL consumer:** 16 to 19 µs per single-row event, 20 to 21 µs per row of 100-row statements. Decoding and building were 5.4 to 6.9 µs of that.
- **Requirements:**
  - `wal_level=logical`;
  - `REPLICA IDENTITY FULL`, or unchanged values stored out of line are missing;
  - the plugin listed in `output_plugin_libraries` (new in PostgreSQL 19);
  - the actor as a message.
- **What it loses:**
  - the database role (`db_user`), which is not in the WAL;
  - the statement's time (the commit time instead);
  - the in-transaction guarantee: the history is behind until the consumer catches up.
- **What it gains:** it records changes the trigger misses, made under `session_replication_role = replica` or with the trigger disabled by the owner.
- **Risks:**
  - a slot without a WAL limit can fill the disk;
  - a slot over its limit is invalidated and its changes are lost;
  - a published table without a key rejects `UPDATE` and `DELETE` until its replica identity is set.

## Threats to validity

- **One machine, with other load.** Other programs, once a compiler, were running in some runs' snapshots. Variants within a round share its conditions; spreads are reported.
- **PostgreSQL 19.0 only.** Results on 15 to 18 may differ, for example `output_plugin_libraries` is new in 19.
- **Mostly the memory server.** Durable commits were measured for three routes only (E012), on a disk whose throughput varied up to six times.
- **Research prototypes, not production code.** The native and decoding prototypes cover single-row and multi-row `UPDATE` with a one-column key. `INSERT`, `DELETE`, `TRUNCATE`, excluded columns and composite keys were not compared.
- **SQL consumers.** A consumer over the streaming replication protocol was not built. The SQL interface re-decodes from the slot's restart point on every call.
- **Repetitions.** Two runs of five rounds per experiment. Differences under about 1 µs per single-row transaction are within the rounds' spread unless paired results say otherwise.

## Reproduce

Each `E<nnn>-<name>/` holds its script; `lib/run.sh <dir> <label> memory|disk <script> [args]` starts a fresh server and records the run. The extensions build with their `Dockerfile`s: C in `E007-native/ext/`, the output plugin in `E018-decoder/ext/`, and Rust/pgrx in `E019-pgrx/ext/`.

## Not checked

- a streaming consumer, and whether one consumer keeps up during the writes;
- native capture of `INSERT`, `DELETE` and `TRUNCATE`;
- the native function's check, when it fires, that its table is audited;
- managed services: whether they allow a native extension, `wal_level=logical`, or a custom output plugin;
- PostgreSQL versions other than 19.
