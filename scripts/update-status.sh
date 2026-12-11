#!/usr/bin/env bash
# Regenerate the generated blocks of docs/STATUS.md and the CLI help
# snapshots (ROADMAP goal 19). The counts come from the source tree, never
# from hand edits; CI fails (status_page_counts_are_current) when stale.
set -euo pipefail
cd "$(dirname "$0")/.."
PLEDGE_UPDATE_SNAPSHOTS=1 cargo test -p pledgepack-cli --test cli_help_docs -j 2 -- \
  status_page_counts_are_current help_output_matches_snapshots
