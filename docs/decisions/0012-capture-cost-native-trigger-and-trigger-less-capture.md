---
status: proposed
date: 2026-12-02
decision-makers: Auditstream maintainers
---

# Keep PL/pgSQL capture by default, offer native capture as an extension, and take trigger-less capture to an RFC

## Context and Problem Statement

`auditstream.capture()` costs 35 to 41 µs of server CPU per single-row `UPDATE` without an actor and 53 to 61 µs with the actor in a trailing comment ([ADR-0003](0003-carry-the-actor-in-a-trailing-sql-comment.md)). On a 4-CPU server that came to 47,000 to 65,000 audited single-row `UPDATE`s per second without an actor, against 136,000 to 195,000 without auditing ([#319](https://github.com/auditstream/auditstream/issues/319)).

The research in [`bench/research/capture-cost/`](../../bench/research/capture-cost/REPORT.md) measured where that cost goes and four other ways of capturing, in 21 experiments, E001 to E021. Which of them should Auditstream adopt, and on what conditions?

## Decision Drivers

* Every committed change recorded, in the same transaction as the change ([ADR-0002](0002-capture-changes-with-generated-triggers.md)), with the actor its writer claimed.
* No way for an application role to create, alter or suppress history rows.
* The same events as `capture()`, checked against the conformance suite.
* Server CPU per audited change, and the throughput left to the application.
* What an installation needs: extensions, server settings, processes to operate.

## Considered Options

* **A. `capture()` as it is.**
* **B. A faster `capture()` in PL/pgSQL.**
* **C. A native trigger, as an optional extension**, in C or in Rust with pgrx.
* **D. The event as a transactional WAL message**, inserted by a consumer.
* **E. Capture without a trigger:** the audited tables in a publication, with events built from logical decoding by a consumer.

## Decision Outcome

Proposed: **B by default, C as an option, not D, and E only through an RFC.**

* **B.** Keep `capture()` in PL/pgSQL as the capture that works on every server. Reduce what it evaluates per single-row transaction: PL/pgSQL sets up every expression once per transaction, at about 0.11 µs each (E016). That is 8.3 µs of `capture()` without an actor and 18.6 µs with a comment (E013). Only a rewrite that passes the conformance suite and is measured counts. The actor block rewrites tried so far saved at most 3 to 7 µs (E013).
* **C.** Offer native capture as an optional extension, written in Rust with pgrx. It gave C's events within 10% to 12% of C's cost (E019), and needs:
  * the parent partition locked before the leaf (E020);
  * `EXECUTE` revoked from `PUBLIC` in the extension's install script, and a check when it fires that its table is audited (E021);
  * the conformance suite for every operation it covers.
* **D.** Do not adopt it. Its writer was cheap, 4.2 to 5.0 µs per row, but in total it cost more than C. One consumer did not keep up, its slot filled the disk, and any role could forge its events (E010, E015).
* **E.** Do not adopt it without an RFC ([ADR-0001](0001-record-architecture-decisions-with-madr.md)). It changes the contract: the history is written after the commit by a consumer; the actor travels as a message, not a comment; and the WAL does not carry `db_user`. Its writer cost what no auditing costs (E014, E018), and it records changes the trigger misses (E017). A streaming consumer, measured keeping up during the writes, is the evidence the RFC would need.

### Consequences

* Good, because every installation keeps the current guarantees, and the ones that can load an extension get 4 to 5.6 times less CPU per audited change (E009) with the same events.
* Good, because the native extension stays in the project's language (E019).
* Bad, because a native extension is a second implementation of capture, kept equivalent to `capture()` by the conformance suite, built for each supported PostgreSQL version.
* Bad, because the biggest gain measured, capture without a trigger, waits for an RFC and a consumer that does not exist yet.
* Neutral, because whether managed services load such an extension, allow `wal_level=logical`, or allow a custom output plugin was not checked.

## Pros and Cons of the Options

### A. `capture()` as it is

* Good, because it runs everywhere and is proven.
* Bad, because of 35 to 61 µs per single-row `UPDATE`: the history `INSERT` 22 to 25 µs, the comment 17 to 21 µs, and expression setup 8 to 19 µs (E002, E004, E013).

### B. A faster `capture()` in PL/pgSQL

* Good, because nothing changes for installations.
* Bad, because the rewrites measured saved at most 5.5%, and cost more on multi-row statements (E013).
* Neutral, because fewer expressions per transaction is the remaining lever, worth up to the 8 to 19 µs of setup. That figure is not yet measured as a rewrite.

### C. A native trigger

* Good, because it records the same events in the same transaction: 8.9 against 36 µs, 9.5 against 53.4 µs with a comment, and 130,000 against 50,000 `UPDATE`s per second (E009). The order held with durable commits (E012), and so did consistency under concurrent writes and DDL (E011).
* Bad, because the prototype first deadlocked with DDL on the history, and 18 of 20 deadlocks cancelled an application transaction (E020).
* Bad, because a role could write history rows through a native function left with default privileges, and a later `REVOKE` did not stop an existing trigger (E021).
* Bad, because it needs an extension installed on the server.

### D. The event as a WAL message

* Good, because the writer costs 4.2 to 5.0 µs per row (E010).
* Bad, because writer plus SQL consumer cost 20.4 to 21.8 µs per event, one consumer did not keep up, and the slot filled the disk (E010).
* Bad, because with PostgreSQL's defaults any role can write events the consumer trusts (E015).

### E. Capture without a trigger

* Good, because the writer costs what no auditing costs. The C output plugin built `capture()`'s events in 19 of 19 cases, and replays were absorbed by the change's LSN (E014, E018).
* Good, because it records changes made with the trigger turned off (E017).
* Bad, because the history is not written in the transaction. It needs `wal_level=logical`, `REPLICA IDENTITY FULL`, an allowed output plugin and a consumer. It loses `db_user`, and a slot over its WAL limit loses changes (E017, E018).
* Bad, because writer plus SQL consumer cost 16 to 21 µs per event, more than C (E018).

## More Information

* [Research report](../../bench/research/capture-cost/REPORT.md) and [ledger](../../bench/research/capture-cost/LEDGER.md)
* [#319](https://github.com/auditstream/auditstream/issues/319)
