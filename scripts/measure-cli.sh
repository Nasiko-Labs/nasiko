#!/usr/bin/env bash
# Measures the `nasiko` CLI's memory, CPU and network use on macOS (NAS-1835): status, agents status,
# one chat turn, and the background import over a small and a large Claude Code history, then checks
# nothing is left running. Each runs in an isolated HOME against a stand-in server on 127.0.0.1, so
# the numbers are the CLI's own and the same on every run. Method and fields: measure-cli/measure.py.
#
# Usage: oss/scripts/measure-cli.sh <path/to/nasiko> > resources.json
# On Windows (NAS-2029) the same measurement is `python oss/scripts/measure-cli/measure.py <path\to\nasiko.exe>`,
# from an elevated shell on a throwaway machine: measure-cli/on_windows.py says why.
# Needs python3 (no packages). With passwordless sudo (CI's macOS runners) it also records every
# host the process talks to, from a packet capture filtered to it.
# Sizes: SMALL="20 10", LARGE="1000 40" (sessions, turns per session); REPEAT=5 runs per command.
set -euo pipefail
exec python3 "$(cd "$(dirname "$0")" && pwd)/measure-cli/measure.py" "$@"
