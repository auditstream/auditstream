#!/usr/bin/env bash
# Starts a fresh PostgreSQL in a container and prints its URL.
# Usage: lib/server.sh <name> <port> <memory|disk> [major]
#   The server runs on the CPUs in CAPTURE_COST_SERVER_CPUS (default 4-7), apart from pgbench (lib/measure.sh).
#   The memory server's tmpfs holds CAPTURE_COST_TMPFS (default 10g). CAPTURE_COST_IMAGE replaces the image.
#   memory: data on tmpfs, fsync, synchronous_commit and full_page_writes off: commits are cheap, the CPU is the limit.
#   disk:   data on a Docker volume with the defaults: commits wait for the disk.
set -euo pipefail
name=${1:?}; port=${2:?}; mode=${3:?}; major=${4:-19}
docker rm -f "$name" >/dev/null 2>&1 || true
docker volume rm "$name" >/dev/null 2>&1 || true
common=(-c shared_buffers=1GB -c max_wal_size=8GB -c jit=off)
# Extra server settings for one experiment, such as "-c wal_level=logical".
read -r -a extra <<<"${CAPTURE_COST_PG_ARGS:-}"
common+=("${extra[@]}")
cpus=(--cpuset-cpus "${CAPTURE_COST_SERVER_CPUS:-4-7}")
case $mode in
  memory) docker run -d --rm "${cpus[@]}" --name "$name" --tmpfs "/var/lib/postgresql:rw,size=${CAPTURE_COST_TMPFS:-10g}" --shm-size 1g -e POSTGRES_PASSWORD=pg -p "$port:5432" \
            "${CAPTURE_COST_IMAGE:-postgres:$major}" "${common[@]}" -c fsync=off -c synchronous_commit=off -c full_page_writes=off >/dev/null ;;
  disk)   docker run -d --rm "${cpus[@]}" --name "$name" -v "$name:/var/lib/postgresql" --shm-size 1g -e POSTGRES_PASSWORD=pg -p "$port:5432" \
            "${CAPTURE_COST_IMAGE:-postgres:$major}" "${common[@]}" >/dev/null ;;
  *) echo "mode must be memory or disk" >&2; exit 2 ;;
esac
url="postgres://postgres:pg@127.0.0.1:$port/postgres"
for _ in $(seq 120); do psql "$url" -qXc 'SELECT 1' >/dev/null 2>&1 && break; perl -e 'select(undef,undef,undef,0.5)'; done
perl -e 'select(undef,undef,undef,2)'
psql "$url" -qXc 'SELECT 1' >/dev/null
echo "$url"
