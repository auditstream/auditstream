#!/usr/bin/env bash
# Source it. measure <pgbench script> <seconds> [clients] prints "<tps> <server CPU us per transaction> <transactions>".
# The server CPU is the usage of the server's container (cgroup cpu.stat) during the run: it counts every
# backend and background process, and is less sensitive to other load on the machine than tps.
# pgbench runs on the CPUs in CAPTURE_COST_CLIENT_CPUS (default 2-3), apart from the server.
container_usec() {
  local id
  id=$(docker inspect -f '{{.Id}}' "${CAPTURE_COST_CONTAINER:?set by lib/run.sh}")
  awk '/^usage_usec/ {print $2}' "/sys/fs/cgroup/system.slice/docker-$id.scope/cpu.stat"
}
measure() {
  local script=$1 seconds=$2 clients=${3:-4} before after out tx tps
  before=$(container_usec)
  out=$(taskset -c "${CAPTURE_COST_CLIENT_CPUS:-2-3}" pgbench -n -M prepared -c "$clients" -j 2 -T "$seconds" -f "$script" "$DATABASE_URL" 2>&1) || true
  after=$(container_usec)
  tx=$(grep -o 'number of transactions actually processed: [0-9]*' <<<"$out" | grep -o '[0-9]*$' || true)
  tps=$(grep -o 'tps = [0-9.]*' <<<"$out" | cut -d' ' -f3 || true)
  if [ -z "$tx" ] || [ "$tx" = 0 ] || grep -q 'number of failed transactions: [1-9]' <<<"$out"; then
    # The caller reads our output with read; print the reason where the run's record keeps it.
    echo "pgbench failed on $script: $out" >&2; return 1
  fi
  awk -v t="$tps" -v b="$before" -v a="$after" -v n="$tx" 'BEGIN {printf "%.0f %.2f %d\n", t, (a - b) / n, n}'
}
