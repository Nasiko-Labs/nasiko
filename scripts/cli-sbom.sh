#!/usr/bin/env bash
# Writes the CycloneDX SBOM of the `nasiko` CLI for one release target: every crate compiled into
# that target's binary, resolved from this workspace's Cargo.lock (the lockfile the release builds
# from), and nothing that only another platform pulls in.
#
# Usage: oss/scripts/cli-sbom.sh <target-triple> <output-file>
#   e.g. oss/scripts/cli-sbom.sh aarch64-apple-darwin nasiko-v0.3.0-darwin-arm64.cdx.json
# Needs cargo-cyclonedx (0.5.x) and jq. Run from the repository root (or oss/ in the public repo).
set -euo pipefail

target="${1:?usage: cli-sbom.sh <target-triple> <output-file>}"
out="${2:?usage: cli-sbom.sh <target-triple> <output-file>}"
here="$(cd "$(dirname "$0")/.." && pwd)" # the oss/ directory (the public repo's root)

command -v jq >/dev/null || { echo "cli-sbom: jq is required" >&2; exit 1; }

# cargo-cyclonedx writes one file next to every workspace member's Cargo.toml, whichever manifest
# it is pointed at. Only the CLI's is wanted; the others are removed so the tree stays clean.
suffix="_${target}.cdx.json"
cleanup() { find "$here" -path "$here/target" -prune -o -type f -name "*${suffix}" -print0 | xargs -0 rm -f; }
trap cleanup EXIT

cargo cyclonedx --manifest-path "$here/cli/Cargo.toml" --format json --spec-version 1.5 \
    --target "$target" --target-in-filename >&2
mv "$here/cli/nasiko${suffix}" "$out"

# A file that names another component, or no target, is not this binary's SBOM.
jq -e --arg target "$target" '
    .metadata.component.name == "nasiko"
    and any(.metadata.properties[]?; .name == "cdx:rustc:sbom:target:triple" and .value == $target)
    and (.components | length) > 0' "$out" >/dev/null ||
    { echo "cli-sbom: $out is not the nasiko CLI's SBOM for $target" >&2; exit 1; }
echo "cli-sbom: $out ($(jq '.components | length' "$out") components)" >&2
