#!/bin/sh
# Print CHANGELOG.md's section for a release: release-notes.sh v0.0.14
# Fails if there is none, or it is empty.
set -eu
version=${1#v}
notes=$(awk -v v="$version" '
  /^## / { on = ($2 == v); next }
  on { print }
' "$(dirname "$0")/../CHANGELOG.md" | tr -d '\r')
if [ -z "$(printf %s "$notes" | tr -d '[:space:]')" ]; then
  echo "CHANGELOG.md has no section \"## $version\"" >&2
  exit 1
fi
printf '%s\n' "$notes" | sed '/./,$!d'
