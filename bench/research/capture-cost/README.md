# Where the cost of capture goes (#319)

A search for the fastest way to capture changes that keeps the guarantees of Auditstream: every committed change recorded in the same transaction, with the actor its writer claimed, and no way for the application to alter the history. Every approach was in scope: faster PL/pgSQL, a native extension in C or Rust, another transport for the actor, statement-level capture, and capture outside the writing transaction.

- [`REPORT.md`](REPORT.md): the method, the results by track, threats to validity, and what was not checked.
- [`LEDGER.md`](LEDGER.md): one entry per experiment, with its question and answer.
- [ADR-0012](../../../docs/decisions/0012-capture-cost-native-trigger-and-trigger-less-capture.md): the decision proposed from it.

## Rules the experiments followed

- **No claim without an experiment.** What was not measured is written as not checked.
- **One experiment at a time**, a fresh server for each run, and the server's version and settings recorded. `lib/env.sh` also records the load on the machine before and after each run.
- **Interleaved rounds, medians.** The variants of an experiment run in turn within each round, so that drift over time hits all of them.
- **Correctness before speed.** A variant counted only once it recorded the same events as `capture()`.

## Layout

- `lib/`:
  - `server.sh` starts a fresh server: `memory` (tmpfs, `fsync`, `synchronous_commit` and `full_page_writes` off) to measure CPU, `disk` for durable commits;
  - `env.sh` records the state of the machine and the server;
  - `measure.sh` runs pgbench and reads the server's CPU;
  - `run.sh` makes one recorded run: `lib/run.sh <dir> <label> memory|disk <script> [args]`.
- `E<nnn>-<name>/`: one experiment's script. The usage line at its top gives the image and settings it needs. Extensions: `E007-native/ext/` (C), `E018-decoder/ext/` (output plugin), `E019-pgrx/ext/` (Rust, pgrx).
- A run writes its record to `E<nnn>-<name>/results/`, which is not kept in the repository. The records of the runs in the ledger, and each experiment's full write-up, are kept outside it.
