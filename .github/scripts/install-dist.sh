#!/usr/bin/env bash
# Installs the dist version of dist-workspace.toml for one host triple into
# ~/.cargo/bin, after checking the archive against a pinned SHA-256.
set -euo pipefail

version="0.34.0"
host="${1:?usage: install-dist.sh <host triple>}"
case "$host" in
  aarch64-unknown-linux-gnu) ext=tar.xz sha=58efb33edf01342875bfd0c3ce2befa9d73075579ca1b3e5dd75b98c88f92e83 ;;
  x86_64-apple-darwin) ext=tar.xz sha=6aa89bb1e7c18f51ae8b148ce2fc6ab00ac46ed8173d4f2ed9afa12101218773 ;;
  x86_64-pc-windows-msvc) ext=zip sha=7bb53fbc998321f77a3bbb044084a52747c8ed041cf6d6a604802aa57b9c80c6 ;;
  x86_64-unknown-linux-gnu) ext=tar.xz sha=7fee44ff3ff71ed0064b32d4ec62fee6b58bd37c5887b12a86aedddc5af0c7b5 ;;
  *) echo "install-dist.sh: no pinned checksum for '${host}'" >&2; exit 1 ;;
esac
if ! grep -Fxq "cargo-dist-version = \"${version}\"" dist-workspace.toml; then
  echo "install-dist.sh pins dist ${version}, dist-workspace.toml names another version" >&2
  exit 1
fi

work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
archive="cargo-dist-${host}.${ext}"
curl --proto '=https' --tlsv1.2 -LsSf --retry 5 --retry-delay 5 --retry-all-errors -o "$work/$archive" \
  "https://github.com/axodotdev/cargo-dist/releases/download/v${version}/${archive}"
if command -v sha256sum >/dev/null; then
  actual="$(sha256sum < "$work/$archive" | cut -d' ' -f1)"
else
  actual="$(shasum -a 256 < "$work/$archive" | cut -d' ' -f1)"
fi
if [[ "$actual" != "$sha" ]]; then
  echo "install-dist.sh: SHA-256 mismatch for ${archive}: ${actual}" >&2
  exit 1
fi
if [[ "$ext" = zip ]]; then
  unzip -q "$work/$archive" -d "$work/out"
else
  mkdir "$work/out"
  tar -xJf "$work/$archive" -C "$work/out"
fi
mkdir -p "$HOME/.cargo/bin"
find "$work/out" -type f \( -name dist -o -name dist.exe \) -exec cp {} "$HOME/.cargo/bin/" \;
"$HOME/.cargo/bin/dist" --version
