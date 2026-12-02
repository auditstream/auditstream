#!/usr/bin/env bash
# Runs one experiment on a fresh server and keeps everything it printed, with the state of the
# machine before and after, in <experiment>/results/<UTC time>-<label>.txt.
# Usage: lib/run.sh <experiment dir> <label> <memory|disk> <command> [args...]
#   The command gets DATABASE_URL (the fresh server), CAPTURE_COST_CONTAINER (its container, for
#   lib/measure.sh) and AUDITSTREAM_BIN (from the environment).
set -uo pipefail
dir=${1:?}; label=${2:?}; mode=${3:?}; shift 3
lib=$(cd "$(dirname "$0")" && pwd)
mkdir -p "$dir/results"
out="$dir/results/$(date -u +%Y%m%dT%H%M%SZ)-$label.txt"
name="capture-cost-$$"
url=$("$lib/server.sh" "$name" 55600 "$mode")
{
  echo "## experiment: $(basename "$dir") / $label, server: $mode"
  cmd="$*"; echo "## command: ${cmd//$HOME/~}"
  echo "## before"
  "$lib/env.sh" "$url" "${AUDITSTREAM_BIN:-}"
  echo "## output"
} >"$out"
DATABASE_URL=$url CAPTURE_COST_CONTAINER=$name "$@" >>"$out" 2>&1
status=$?
{
  echo "## exit status: $status"
  echo "## after"
  "$lib/env.sh" "$url" "${AUDITSTREAM_BIN:-}"
} >>"$out"
docker rm -f "$name" >/dev/null 2>&1; docker volume rm "$name" >/dev/null 2>&1
echo "$out"
exit $status
