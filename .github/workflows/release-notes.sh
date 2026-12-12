#!/usr/bin/env bash
# Prints the CHANGELOG.md section for a version (without its heading).
# Usage: release-notes.sh VERSION [CHANGELOG]
# Exits with an error if the section is missing or empty.
set -eu

VERSION=${1#v}
CHANGELOG=${2:-CHANGELOG.md}

NOTES=$(awk -v version="$VERSION" '
    index($0, "## [" version "]") == 1 {found = 1; next}
    found && /^## / {exit}
    found {print}
    ' "$CHANGELOG")

# Trim leading and trailing blank lines.
NOTES=$(printf '%s\n' "$NOTES" | sed -e '/./,$!d' | sed -e ':a' -e '/^\n*$/{$d;N;ba' -e '}')

if [ -z "$NOTES" ]; then
    echo "::error::No section for version $VERSION found in $CHANGELOG" >&2
    exit 1
fi

printf '%s\n' "$NOTES"
