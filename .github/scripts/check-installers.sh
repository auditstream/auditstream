#!/usr/bin/env bash
# Installs from the artifacts of a release build and checks that the npm package and the shell
# installer refuse a replaced archive. The Windows job of release-builds.yml checks the PowerShell
# installer.
#
# Usage: check-installers.sh <distrib directory> <version>
set -euo pipefail

distrib="$(cd "$1" && pwd)"
version="$2"
archive="auditstream-x86_64-unknown-linux-gnu.tar.xz"
work="$(mktemp -d)"
trap 'kill "${server:-}" 2>/dev/null || true; rm -rf "$work"' EXIT

# The archives as built, and the same with a program that must never run.
mkdir -p "$work/good" "$work/bad" "$work/evil/${archive%.tar.xz}"
cp "$distrib"/*.tar.xz "$work/good/"
printf '#!/bin/sh\necho REPLACED BINARY\n' > "$work/evil/${archive%.tar.xz}/auditstream"
chmod 0755 "$work/evil/${archive%.tar.xz}/auditstream"
tar -cJf "$work/bad/$archive" -C "$work/evil" "${archive%.tar.xz}"
port=8391
python3 -I -m http.server "$port" --bind 127.0.0.1 --directory "$work" > /dev/null 2>&1 &
server=$!
for _ in $(seq 50); do
  curl -sf "http://127.0.0.1:${port}/" > /dev/null && break
  sleep 0.1
done

# npm_package <good|bad> <file>: the npm package, downloading from the local server.
npm_package() {
  rm -rf "$work/unpacked"
  mkdir "$work/unpacked"
  tar -xzf "$distrib/auditstream-npm-package.tar.gz" -C "$work/unpacked"
  jq --arg url "http://127.0.0.1:${port}/$1" '.artifactDownloadUrls = [$url]' \
    "$work/unpacked/package/package.json" > "$work/package.json"
  mv "$work/package.json" "$work/unpacked/package/package.json"
  tar -czf "$2" -C "$work/unpacked" package
}

# install <good|bad> [npm options]: installs in a new project and prints its directory.
install() {
  local kind="$1"
  shift
  local project
  project="$(mktemp -d -p "$work")"
  npm_package "$kind" "$project/auditstream.tgz"
  echo '{"name":"t","private":true}' > "$project/package.json"
  (cd "$project" && npm install --no-audit --no-fund "$@" ./auditstream.tgz > npm.log 2>&1) || echo failed > "$project/failed"
  echo "$project"
}

fail() {
  echo "FAIL: $1" >&2
  exit 1
}

p="$(install good)"
[[ ! -e "$p/failed" ]] || { cat "$p/npm.log" >&2; fail "npm install of the real archive failed"; }
[[ "$("$p/node_modules/.bin/auditstream" --version)" = "auditstream $version" ]] || fail "npm: wrong version"
p="$(install good --ignore-scripts)"
[[ "$("$p/node_modules/.bin/auditstream" --version)" = "auditstream $version" ]] || fail "npm --ignore-scripts: wrong version"

p="$(install bad)"
[[ -e "$p/failed" ]] || fail "npm installed a replaced archive"
grep -q "SHA-256 mismatch for $archive" "$p/npm.log" || { cat "$p/npm.log" >&2; fail "npm: no mismatch reported"; }
p="$(install bad --ignore-scripts)"
for attempt in 1 2; do
  if out="$("$p/node_modules/.bin/auditstream" --version 2>&1)"; then
    fail "npm --ignore-scripts ran a replaced archive (attempt $attempt): $out"
  fi
  case "$out" in
    *"REPLACED BINARY"*) fail "npm --ignore-scripts ran a replaced archive" ;;
    *"SHA-256 mismatch for $archive"*) ;;
    *) fail "npm --ignore-scripts: unexpected output: $out" ;;
  esac
done

export HOME="$work/home" CARGO_HOME="$work/home/.cargo" AUDITSTREAM_NO_MODIFY_PATH=1
mkdir -p "$HOME"
AUDITSTREAM_DOWNLOAD_URL="http://127.0.0.1:${port}/good" sh "$distrib/auditstream-installer.sh" > "$work/sh.log" 2>&1 \
  || { cat "$work/sh.log" >&2; fail "shell installer of the real archive failed"; }
[[ "$("$CARGO_HOME/bin/auditstream" --version)" = "auditstream $version" ]] || fail "shell: wrong version"
rm -rf "$HOME/.cargo"
if AUDITSTREAM_DOWNLOAD_URL="http://127.0.0.1:${port}/bad" sh "$distrib/auditstream-installer.sh" > "$work/sh.log" 2>&1; then
  fail "shell installer accepted a replaced archive"
fi
[[ ! -e "$CARGO_HOME/bin/auditstream" ]] || fail "shell installer installed a replaced archive"

(cd "$distrib" && sha256sum --check --quiet --ignore-missing sha256.sum) || fail "sha256.sum does not match"
echo "npm and shell installers: the real archives install, replaced ones are refused."
