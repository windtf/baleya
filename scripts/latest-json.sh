#!/usr/bin/env bash
# Writes latest.json for a release: for each platform, where its update is
# and the update's signature. Installed copies of Baleya read this file to
# find updates (see crates/app/src/update.rs).
#
#   scripts/latest-json.sh <folder with the signed installers> <version>
set -euo pipefail

dir=$1
version=$2
repo=${GITHUB_REPOSITORY:-windtf/baleya}
base="https://github.com/$repo/releases/download/v$version"

# One platform: its key, the file's pattern, and the update format.
entry() {
  local key=$1 pattern=$2 format=$3 file
  file=$(cd "$dir" && compgen -G "$pattern" | head -n 1) || true
  if [ -z "$file" ]; then
    echo "No $pattern in $dir" >&2
    exit 1
  fi
  if [ ! -f "$dir/$file.sig" ]; then
    echo "$file is not signed" >&2
    exit 1
  fi
  jq -n --arg key "$key" --arg url "$base/$file" --arg format "$format" \
    --rawfile signature "$dir/$file.sig" \
    '{($key): {url: $url, signature: ($signature | gsub("\\s"; "")), format: $format}}'
}

{
  entry windows-x86_64 '*-setup.exe' nsis
  entry macos-aarch64 '*.app.tar.gz' app
  entry linux-x86_64 '*.AppImage' appimage
} | jq -s --arg version "$version" --arg date "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
  '{version: $version, pub_date: $date, platforms: add}'
