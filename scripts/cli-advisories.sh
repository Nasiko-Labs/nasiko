#!/usr/bin/env bash
# Writes the CLI's known-advisories snapshot for one release: every RustSec advisory that matches the
# CLI's dependency tree, with whether it is open (the release gate fails on those) or ignored, and the
# reviewed reason from oss/cli/deny.toml. The CLI security page shows it as "known vulnerabilities".
#
# Usage: oss/scripts/cli-advisories.sh <version> > advisories.json
# Needs cargo-deny and jq. Run from the repository root (or oss/ in the public repo).
set -euo pipefail

version="${1:?usage: cli-advisories.sh <version>}"
here="$(cd "$(dirname "$0")/.." && pwd)" # the oss/ directory (the public repo's root)

command -v jq >/dev/null || { echo "cli-advisories: jq is required" >&2; exit 1; }

# cargo-deny exits non-zero when an advisory is open; the snapshot must still be written, and the
# release gate is a separate step, so that exit status is not this script's to judge. A run that never
# got as far as checking (bad flags, no advisory database) is: an empty snapshot would read as "no
# known vulnerabilities", so it fails unless cargo-deny printed its summary.
diagnostics="$(cargo deny --manifest-path "$here/cli/Cargo.toml" --config "$here/cli/deny.toml" \
    --format json --log-level info check advisories 2>&1 || true)"
if ! printf '%s\n' "$diagnostics" | grep -q '"type":"summary"'; then
    printf '%s\n' "$diagnostics" >&2
    echo "cli-advisories: cargo-deny did not complete the advisories check" >&2
    exit 1
fi

lockfile_sha256="$( (sha256sum "$here/Cargo.lock" 2>/dev/null || shasum -a 256 "$here/Cargo.lock") | cut -d' ' -f1)"

printf '%s\n' "$diagnostics" | grep '^{' | jq -s \
    --arg version "$version" \
    --arg generated_at "$(date -u +%Y-%m-%dT%H:%M:%SZ)" \
    --arg lockfile_sha256 "$lockfile_sha256" '
    # Each matching advisory is one diagnostic carrying the advisory (severity "error" when it fails
    # the gate, "note" when deny.toml ignores it); an ignored one also has an "advisory-ignored" note
    # whose labels hold the ignore entry and its reason, joined to it by ID.
    [ .[] | select(.type == "diagnostic") | .fields ] as $diagnostics
    | ( [ $diagnostics[]
          | select(.code == "advisory-ignored")
          | (.labels // []) as $labels
          | { key: (first($labels[] | select(.message == "advisory ignored here") | .span)),
              value: (first($labels[] | select(.message == "ignore reason") | .span) // "") } ]
        | from_entries ) as $reasons
    | [ $diagnostics[]
        | select(.advisory != null)
        | .advisory.id as $id
        | {
            id: $id,
            crate: .graphs[0].Krate.name,
            crate_version: .graphs[0].Krate.version,
            kind: .code,
            title: .advisory.title,
            status: (if .severity == "error" then "open" else "ignored" end),
            reason: (if .severity == "error" then null else ($reasons[$id] // null) end),
            url: ("https://rustsec.org/advisories/" + $id)
          }
      ] as $advisories
    | {
        cli_version: $version,
        generated_at: $generated_at,
        lockfile_sha256: $lockfile_sha256,
        source: "RustSec advisory database, via cargo-deny",
        open: ($advisories | map(select(.status == "open")) | length),
        advisories: ($advisories | sort_by(.id))
      }'
