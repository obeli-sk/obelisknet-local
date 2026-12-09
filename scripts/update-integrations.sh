#!/usr/bin/env bash
# Vendors the integration crates from the `obelisknet-integrations` flake input, so one pin covers
# the crates and the Lightpanda binary, or from a checkout passed as SOURCE.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=update
if [[ "${1:-}" == --check ]]; then
    mode=check
    shift
fi
if [[ $# -gt 1 ]]; then
    echo "Usage: $0 [--check] [SOURCE]" >&2
    exit 2
fi
if [[ $# -eq 1 ]]; then
    source=$1
else
    source=$(nix eval --raw --impure --expr \
        '(builtins.fetchTree (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.obelisknet-integrations.locked).outPath')
fi
if [[ "$mode" == check ]]; then
    diff -ru "$source/crates" vendor/obelisknet-integrations
else
    mkdir -p vendor
    rm -rf vendor/obelisknet-integrations
    cp -R "$source/crates" vendor/obelisknet-integrations
    chmod -R u+w vendor/obelisknet-integrations
fi
