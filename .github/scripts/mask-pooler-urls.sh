#!/usr/bin/env bash
# Run by .github/workflows/poolers-cloud.yml. Fails when ADMIN_URL or APP_URL is empty, and masks
# in the job log the parts of both that identify the project: the host, the password and the
# project reference that Supabase puts in the user name (`postgres.<ref>`). GitHub already masks
# each whole secret.
set -euo pipefail

for name in ADMIN_URL APP_URL; do
  url=${!name:-}
  if [ -z "$url" ]; then
    echo "::error::$name is empty: set it in the cloud-poolers environment (bench/poolers/README.md)"
    exit 1
  fi
  rest=${url#*://}
  userinfo=${rest%%@*}
  user=${userinfo%%:*}
  password=${userinfo#*:}
  hostport=${rest#*@}
  host=${hostport%%[:/?]*}
  [ "$password" != "$userinfo" ] && [ -n "$password" ] && echo "::add-mask::$password"
  [ -n "$host" ] && echo "::add-mask::$host"
  [ "$user" != "${user#*.}" ] && echo "::add-mask::${user#*.}"
done
echo "ADMIN_URL and APP_URL are set."
