#!/usr/bin/env bash
# Runs the example app against the local browser: a debug session reads the app's own page, a
# normal session reads https://example.com and may not load the debug server.
set -euo pipefail
cd "$(dirname "$0")/.."
target=${CARGO_TARGET_DIR:-target}
cargo build -q -p obelisknet-local
export BROWSER_URL=http://127.0.0.1:9195
# Shared, so the browser can report denials as system events.
export OBELISK_API_TOKEN=obelisknet-local-e2e-token-000000000000
"$target/debug/obelisknet-local" browser --app example/app.toml --server-config example/server.toml &
browser=$!
cd example
obelisk server run --dev --server-config server.toml --app-config app.toml --deployment deployment.toml &
server=$!
trap 'kill $server $browser 2>/dev/null; wait' EXIT

for _ in $(seq 1 60); do
    kill -0 $browser 2>/dev/null || { echo "The browser exited" >&2; exit 1; }
    kill -0 $server 2>/dev/null || { echo "Obelisk exited" >&2; exit 1; }
    curl -sf http://127.0.0.1:9092/ >/dev/null && break
    sleep 1
done

read_title() {
    curl -s --max-time 60 --get http://127.0.0.1:9090/read --data-urlencode "url=$1" --data-urlencode "debug=$2"
}
expect() {
    echo "$1: $2"
    [[ "$2" == *"$3"* ]] || { echo "expected $3" >&2; exit 1; }
}
expect debug "$(read_title http://127.0.0.1:9092/ true)" "Hello from Obelisk"
expect remote "$(read_title https://example.com/ false)" "Example Domain"
expect refused "$(read_title http://127.0.0.1:9092/ false)" "failed"
events=$(curl -sf -H "Authorization: Bearer $OBELISK_API_TOKEN" "http://127.0.0.1:5005/v1/admin/system-events")
expect event "$(grep -o 'ext.browser.request.denied' <<<"$events" | head -1)" "ext.browser.request.denied"
echo OK
