#!/usr/bin/env bash
# Runs the docker-compose.yml quickstart and checks its output. AUDITSTREAM_IMAGE
# selects the CLI image; without it, compose uses the released one.
set -euo pipefail

out_log="$(mktemp)"
trap 'rm -f "$out_log"' EXIT
docker compose up --abort-on-container-exit --exit-code-from quickstart --no-color | tee "$out_log"

grep -Fq "ok: no findings" "$out_log"
events="$(sed -n 's/^.*quickstart-1[[:space:]]*| //p' "$out_log" | grep '^{' || true)"
[[ "$(printf '%s\n' "$events" | wc -l | tr -d '[:space:]')" -eq 2 ]]
printf '%s\n' "$events" | jq -se '
  length == 2
  and any(.[]; .op == "INSERT" and .actor.type == "user" and .actor.id == "usr_42" and .actor_source == "comment")
  and any(.[]; .op == "UPDATE" and .actor.type == "ai_agent" and .actor.id == "billing-agent" and .actor.onBehalfOf.id == "usr_42" and .actor_source == "comment")
' >/dev/null
[[ "$(grep -c 'ERROR:  42501' "$out_log")" -eq 3 ]]
if printf '%s\n' "$events" | grep -Eq 'password_hash|hash_initial|hash_rotated'; then
  echo "FAIL: excluded password_hash leaked into quickstart history output" >&2
  exit 1
fi
