#!/usr/bin/env bash
# Prints what a pooler run used: the commit and the release it describes, the date, the client
# tools and the server. Needs ADMIN_URL, with psql and pgbench on PATH.
set -euo pipefail
DIR=$(cd "$(dirname "$0")" && pwd)

echo "commit: $(git -C "$DIR" rev-parse --short HEAD) ($(git -C "$DIR" describe --tags --always 2>/dev/null || echo 'no tag'))"
echo "date: $(date -u +%Y-%m-%dT%H:%MZ)"
echo "client: $(psql --version), $(pgbench --version)"
echo "server: PostgreSQL $(psql "$ADMIN_URL" -Atc 'SHOW server_version')"
