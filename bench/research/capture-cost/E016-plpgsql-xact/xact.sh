#!/usr/bin/env bash
# E016: what a PL/pgSQL trigger function pays once per transaction for each expression it evaluates.
#
# E013 found that about 8 µs of capture()'s cost without an actor, and 19 µs with one, is not paid again by
# a second UPDATE in the same transaction. The PL/pgSQL source does work once per transaction for each
# simple expression (PostgreSQL 19.0 pl_exec.c, lines 6214 to 6228 and 6326 to 6339). This measures it
# alone: AFTER UPDATE row triggers that evaluate N assignments and return NULL, nothing else.
#
#   t_none          no trigger
#   t_int_<N>       N times  i := i + 1           (N = 0, 25, 50, 100, 200)
#   t_text_<N>      N times  s := pg_catalog.right(s, 4)   (N = 100)
#
# Workloads, as app with 4 clients: tx1, one single-row UPDATE per transaction; tx10, ten single-row
# UPDATEs per transaction. Per round and table: CPU per UPDATE over t_none, and the fixed cost per
# transaction F = (tx1 - tx10 / 10) / 0.9, which assumes the ten UPDATEs cost the same as the single one
# apart from F. The slope of F over N is the cost per expression per transaction.
#
# Usage: lib/run.sh <this dir> <label> memory ./xact.sh [rounds] [seconds]
set -euo pipefail
U=${DATABASE_URL:?}
rounds=${1:-5}; seconds=${2:-4}; clients=4
here=$(cd "$(dirname "$0")" && pwd)
# shellcheck source=bench/research/capture-cost/lib/measure.sh
source "$here/../lib/measure.sh"
work=$(mktemp -d); trap 'rm -rf "$work"' EXIT; cd "$work"
q() { psql "$U" -qX -v ON_ERROR_STOP=1 "$@"; }
APP_URL=${U/postgres:pg@/app:app@}

tables=(none int_0 int_25 int_50 int_100 int_200 text_100)
q -c "CREATE ROLE app LOGIN PASSWORD 'app'" -c "CREATE SCHEMA e016"
cols="id int PRIMARY KEY, status text NOT NULL DEFAULT 'open', amount numeric(12,2) NOT NULL DEFAULT 10, customer text NOT NULL DEFAULT 'cus_123', note text, v int NOT NULL DEFAULT 0"
for t in "${tables[@]}"; do
  q -c "CREATE TABLE public.t_$t ($cols)" -c "INSERT INTO public.t_$t (id) SELECT g FROM generate_series(1, 100000) g" \
    -c "GRANT SELECT, UPDATE ON public.t_$t TO app"
  [ "$t" = none ] && continue
  kind=${t%_*}; n=${t#*_}
  case $kind in
    int) decl="i int := 0;"; stmt="i := i + 1;" ;;
    text) decl="s text := 'abcdefgh';"; stmt="s := pg_catalog.right(s, 4);" ;;
  esac
  body=$(for _ in $(seq "$n"); do printf '  %s\n' "$stmt"; done)
  q <<SQL
CREATE FUNCTION e016.f_$t() RETURNS trigger LANGUAGE plpgsql AS \$f\$
DECLARE
  $decl
BEGIN
$body
  RETURN NULL;
END
\$f\$;
CREATE TRIGGER e016 AFTER UPDATE ON public.t_$t FOR EACH ROW EXECUTE FUNCTION e016.f_$t();
SQL
  echo "# t_$t: e016.f_$t(), $(psql "$U" -XAtc "SELECT (length(prosrc) - length(replace(prosrc, ':=', ''))) / 2 FROM pg_proc WHERE proname = 'f_$t'") assignments (':=') in its source, the declaration's included"
done
q -c "VACUUM ANALYZE" -c CHECKPOINT

for t in "${tables[@]}"; do
  printf '\\set id random(1, 100000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id;\n' "$t" > "$t.tx1.sql"
  { echo 'BEGIN;'
    for i in $(seq 10); do
      printf '\\set id%d :client_id * 25000 + random(1, 25000)\nUPDATE public.t_%s SET v = v + 1 WHERE id = :id%d;\n' "$i" "$t" "$i"
    done
    echo 'COMMIT;'; } > "$t.tx10.sql"
done
declare -A CPU TPS
for _ in $(seq "$rounds"); do
  for w in tx1 tx10; do
    for t in "${tables[@]}"; do
      read -r tps cpu tx < <(DATABASE_URL=$APP_URL measure "$t.$w.sql" "$seconds" "$clients")
      [ -n "${tx:-}" ] || { echo "no measurement for t_$t, $w"; exit 1; }
      CPU[$t.$w]+="$cpu "; TPS[$t.$w]+="$tps "
    done
  done
  q -c "VACUUM ANALYZE"
done
echo "# $(psql "$U" -XAtc 'SELECT version()' | cut -d, -f1), $clients clients as app, $rounds rounds of ${seconds}s, interleaved"
echo "# by round: CPU us per transaction (tx1) and per transaction of ten (tx10); tps"
for t in "${tables[@]}"; do
  echo "t_$t tx1: ${CPU[$t.tx1]}| tx10: ${CPU[$t.tx10]}| tps tx1: ${TPS[$t.tx1]}| tps tx10: ${TPS[$t.tx10]}"
done
# Round by round, over t_none of the same round: per UPDATE in tx1 and in tx10, and F.
python3 - "$rounds" <<PY
import statistics as st
rounds = int("$rounds")
cpu = {}
$(for t in "${tables[@]}"; do echo "cpu['$t'] = ([float(x) for x in '${CPU[$t.tx1]}'.split()], [float(x) for x in '${CPU[$t.tx10]}'.split()])"; done)
none1, none10 = cpu['none']
def m(xs): return f"{st.median(xs):7.2f} ({min(xs):6.2f}, {max(xs):6.2f})"
print("# over t_none, by round, median (min, max): per UPDATE in tx1, per UPDATE in tx10, F per transaction")
F = {}
for t, (a, b) in cpu.items():
    if t == 'none': continue
    u1 = [x - y for x, y in zip(a, none1)]
    u10 = [(x - y) / 10 for x, y in zip(b, none10)]
    f = [(p - q) / 0.9 for p, q in zip(u1, u10)]
    F[t] = f
    print(f"t_{t:9s} tx1 {m(u1)}   tx10 {m(u10)}   F {m(f)}")
print("# per expression per transaction, F(t_int_N) - F(t_int_0) over N, by round: median (min, max)")
for n in (25, 50, 100, 200):
    s = [(x - y) / n for x, y in zip(F[f'int_{n}'], F['int_0'])]
    print(f"int, N = {n:3d}: {m(s)}")
s = [(x - y) / 100 for x, y in zip(F['text_100'], F['int_0'])]
print(f"text, N = 100: {m(s)}")
PY
