#!/usr/bin/env bash
# Prints the state of the machine and of the server, for the record of a run.
# Usage: lib/env.sh <database url> [auditstream binary]
set -uo pipefail
url=${1:?database url}; bin=${2:-}
echo "date: $(date -u +%Y-%m-%dT%H:%M:%SZ)"
echo "host: $(uname -sm), $(nproc) CPUs"
echo "load average: $(cut -d' ' -f1-3 /proc/loadavg)"
echo "memory available: $(awk '/MemAvailable/ {printf "%.1f GiB", $2/1048576}' /proc/meminfo)"
# Other load, without naming it: processes whose CPU share over their lifetime is above 10%.
echo "processes over 10% of a CPU: $(ps -eo pcpu= | awk '$1 > 10' | wc -l)"
# Uncommitted changes to the scripts, not to the results being written.
here=$(dirname "$0")
echo "git: $(git -C "$here" rev-parse --short HEAD 2>/dev/null)$(git -C "$here/.." diff --quiet HEAD -- . ':(exclude)*/results/*' 2>/dev/null || echo ' (uncommitted changes to the scripts)')"
[ -n "$bin" ] && echo "cli: $("$bin" --version) ($(sha256sum "$bin" | cut -c1-16))"
psql "$url" -XAtc "SELECT 'server: ' || version()"
psql "$url" -XAt -c "SELECT 'settings: ' || string_agg(name || '=' || setting, ' ' ORDER BY name) FROM pg_settings WHERE name IN ('fsync','synchronous_commit','full_page_writes','shared_buffers','max_wal_size','jit','wal_level','track_functions')"
