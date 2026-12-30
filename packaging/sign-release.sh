#!/usr/bin/env bash
# Signs every download in a folder: sign-release.sh VERSION FOLDER, with the
# secret key in UPDATE_SIGNING_KEY. Each signature is checked with the public
# key that is compiled into the app.
set -euo pipefail
version="${1:?which version?}"
folder="${2:?which folder?}"
public="$(cd "$(dirname "$0")" && pwd)/update-signing.pub"
if [ -z "${UPDATE_SIGNING_KEY:-}" ]; then
  echo "::error::The UPDATE_SIGNING_KEY secret is not set; refusing to publish unsigned updates."
  exit 1
fi
key="$(mktemp)"
trap 'rm -f "$key"' EXIT
printf '%s\n' "$UPDATE_SIGNING_KEY" > "$key"
unset UPDATE_SIGNING_KEY

signed=0
for file in "$folder"/*; do
  case "$file" in *.sha256|*.minisig) continue ;; esac
  [ -s "$file" ] || { echo "::error::$file is missing or empty"; exit 1; }
  # The updater accepts only exactly this file name and version.
  comment="reclaim-update file:$(basename "$file") version:$version"
  # The key has an empty password, so minisign gets an empty line.
  printf '\n' | minisign -S -s "$key" -m "$file" -t "$comment" > /dev/null
  [ "$(minisign -V -Q -p "$public" -m "$file")" = "$comment" ] || { echo "::error::$file has a wrong signature"; exit 1; }
  signed=$((signed + 1))
done
echo "Signed and checked $signed files."
