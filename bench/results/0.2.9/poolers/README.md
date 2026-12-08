# Pooler results for 0.2.9

These results come from the [`Poolers (cloud)`](../../../../.github/workflows/poolers-cloud.yml) workflow, [run 48062689791](https://github.com/auditstream/auditstream/actions/runs/48062689791), on 2026-12-08:
- The Neon job ran in the first attempt and the Supavisor job in the second, because the first Supavisor job never left the queue.
- The run used commit `aa0ee97`, five commits after `auditstream-v0.2.9`. None of those commits changes the capture SQL: `cargo run -p auditstream-pg --example pooler_schema` prints the same SQL at both commits.
- The client was psql and pgbench 18.7 on a GitHub-hosted runner.
- The databases were a free Neon project and a free Supabase project, both in AWS us-east-1.

See [`bench/poolers`](../../../poolers/README.md) for what the suite checks.

| Pooler | PostgreSQL | Clients | Failed transactions | Wrong actors | Output |
| --- | --- | ---: | ---: | ---: | --- |
| Neon pooler (us-east-1) | 18.7 | 16 | 0 | 0 | [`neon.txt`](neon.txt) |
| Neon pooler | 18.7 | 160 | 0 | 0 | [`neon-160-clients.txt`](neon-160-clients.txt) |
| Supabase Supavisor, transaction mode (us-east-1) | 17.12 | 16 | 0 (simple, extended) | 0 | [`supavisor.txt`](supavisor.txt) |
| Supabase Supavisor, transaction mode | 17.12 | 150 | 0 (simple, extended) | 0 | [`supavisor-150-clients.txt`](supavisor-150-clients.txt) |

Each file has the same three checks:
- **SQL suite:** the T1–T9 suite matched the 17 expected rows and counted the 3 denied changes of the history (in `neon.txt` and `supavisor.txt`).
- **Audit rows:** in every row of the `pgbench` matrix, each transaction left one audit row with the expected source: `comment` or `set_config`.
- **Leak test:** it ran `set_config` transactions and updates without an actor on the same pooled connections. Every update without an actor was recorded with no actor, and every `set_config` update with `set_config`. The rows checked were:

| Output | Updates without an actor | `set_config` updates |
| --- | ---: | ---: |
| `neon.txt` | 4,351 | 4,456 |
| `neon-160-clients.txt` | 18,364 | 18,257 |
| `supavisor.txt` | 3,583 | 3,481 |
| `supavisor-150-clients.txt` | 5,510 | 5,561 |

Supavisor did not run named prepared statements (`pgbench -M prepared`): it rejects them with or without Auditstream (`prepared statement "P_0" already exists`).

The 1,200-client leak test of [0.2.3](../../0.2.3/poolers/README.md) was not repeated.

The throughput of these runs includes the round trip from the runner to us-east-1 and says nothing about the database.
