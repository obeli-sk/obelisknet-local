#!/usr/bin/env bash
# Vendors the browser crates from the `obelisknet-lightpanda` flake input, so one pin covers the
# crates and the Lightpanda binary.
set -euo pipefail
cd "$(dirname "$0")/.."
mode=update
if [[ "${1:-}" == --check ]]; then
    mode=check
    shift
fi
if [[ $# -gt 0 ]]; then
    echo "Usage: $0 [--check]" >&2
    exit 2
fi
source=$(nix eval --raw --impure --expr \
    '(builtins.fetchTree (builtins.fromJSON (builtins.readFile ./flake.lock)).nodes.obelisknet-lightpanda.locked).outPath')
if [[ "$mode" == check ]]; then
    diff -ru "$source/crates" vendor/obelisknet-lightpanda
else
    mkdir -p vendor
    rm -rf vendor/obelisknet-lightpanda
    cp -R "$source/crates" vendor/obelisknet-lightpanda
    chmod -R u+w vendor/obelisknet-lightpanda
fi
