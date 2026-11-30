# Pooler results for 0.2.3

Run on 2026-11-30 with the capture SQL that the generator of 0.2.3 writes (`cargo run -p auditstream-pg --example pooler_schema` at `7855130`), psql and pgbench 18.6. See [`bench/poolers`](../../../poolers/README.md) for what the suite checks.

| Pooler | PostgreSQL | Clients | Failed transactions | Wrong actors | Output |
| --- | --- | ---: | ---: | ---: | --- |
| PgBouncer 1.26.1, transaction mode, 4 server connections | 15, 16, 17, 18, 19 | 16 | 0 | 0 | `pgbouncer-1.26-pg*.txt` |
| Neon pooler (us-east-1) | 18.7 | 16 | 0 | 0 | [`neon-pg18.txt`](neon-pg18.txt) |
| Neon pooler | 18.7 | 160, one server session each | 0 | 0 | [`neon-pg18-160-clients.txt`](neon-pg18-160-clients.txt) |
| Neon pooler, leak test | 18.7 | 1,200 over at most 774 server sessions | 0 of 28,625 | 0 | [`neon-pg18-1200-clients.txt`](neon-pg18-1200-clients.txt) |

Each run of the suite also matched the 17 expected rows of T1 to T9 and counted the 3 denied changes of the history. The published CLI 0.2.3 ran `verify` (direct connection, no findings), `status` and `history` (through the Neon pooler).

The throughput of the Neon runs includes the round trip from the client to us-east-1 and says nothing about the database.

```sh
ADMIN_URL=<direct URL> APP_URL=<pooled URL of app_user> POOLER_LABEL=neon BENCH_CLIENTS=16 BENCH_SECONDS=10 bench/poolers/run.sh
ADMIN_URL=<direct URL> APP_URL=<pooled URL of app_user> bench/poolers/bench.sh neon 160 10
pgbench -n -M extended -c 1200 -j 100 -T 25 -f bench/poolers/bench_setcfg.sql@1 -f bench/poolers/bench_plain.sql@1 "$APP_URL"
```

Not run: Supabase Supavisor and AWS RDS Proxy.
