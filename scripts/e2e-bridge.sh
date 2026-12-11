#!/usr/bin/env bash
# End-to-end checks of the extension bridge (SURF_BRIDGE) against an isolated headless browser.
# Branded Chrome ignores --load-extension, so this needs Chrome for Testing or Chromium:
#   npx @puppeteer/browsers install chrome@stable
# Usage: scripts/e2e-bridge.sh [path/to/surf]   env: SURF_E2E_CHROME (required)
set -euo pipefail

repo=$(cd "$(dirname "$0")/.." && pwd)
surf=${1:-$repo/target/debug/surf}
chrome=${SURF_E2E_CHROME:?set SURF_E2E_CHROME to a Chrome for Testing binary}
fixtures="file://$repo/tests/e2e"
home=$(mktemp -d /tmp/surf-e2eb.XXXXXX)
profile=$home/profile
browser_pid=

export SURF_HOME=$home SURF_BRIDGE=auto
unset SURF_SESSION

cleanup() {
    if [[ -n $browser_pid ]]; then
        kill "$browser_pid" 2>/dev/null || true
        wait "$browser_pid" 2>/dev/null || true
    fi
    rm -rf "$home" 2>/dev/null || echo "warning: could not remove $home"
}
trap cleanup EXIT

source "$repo/scripts/e2e-lib.sh"

live_socket() { compgen -G "$home/bridge/*.sock" >/dev/null; }

out=$(run status)
check "no bridge names the fix" "$out" "surf extension install"

run extension install --host-dir "$profile/NativeMessagingHosts" >/dev/null
"$chrome" --headless=new --user-data-dir="$profile" --load-extension="$home/extension" \
    --no-first-run --no-default-browser-check about:blank >"$home/browser.log" 2>&1 &
browser_pid=$!

# Receipts: socket up 2.5s after launch (M-series mac, CfT 159); cold ubuntu runners booted
# Chrome in up to 26.2s (PR #36). 60s is the same tripwire as BROWSER_BOOT_TIMEOUT.
for _ in $(seq 600); do
    live_socket && break
    sleep 0.1
done
if ! live_socket; then
    echo "FAIL bridge socket did not appear within 60s; browser log:"
    sed 's/^/     | /' "$home/browser.log"
    exit 1
fi

out=$(run status)
check "status shows bridge transport" "$out" "transport: bridge"
check "status shows extension version" "$out" "extension v"

# A spare tab keeps a window open: closing the last one drops the native host.
run --session spare tab new "$fixtures/next.html" >/dev/null

out=$(run open "$fixtures/form.html")
check "open lists inputs" "$out" '@1 [input:text] "Search"'

out=$(run fill-label Search "rust cdp")
check "fill-label echoes DOM value" "$out" 'filled "Search" val="rust cdp"'

out=$(run click-label Go)
check "click diff shows new element" "$out" '+ @4 [btn] "Undo"'

out=$(run --timing run "fill-label Search xyz" "click-label Go")
check "batch final diff" "$out" 'val="xyz"'

out=$(run run "open $fixtures/next.html" "click-label Next")
check "batch with navigation returns full snapshot" "$out" "title: page two"

out=$(run wait "label:Done")
check "wait label" "$out" 'found label: "Done"'

out=$(run eval "document.title")
check "eval" "$out" "page two"

out=$(run tab new "$fixtures/form.html")
check "tab new opens url" "$out" "title: form"
out=$(run tabs)
check "tabs lists the new tab" "$out" "form"
out=$(run tab close)
check "tab close closes the session tab" "$out" "closed tab form"

out=$(run --session fresh tab close)
check "tab close never guesses a user tab" "$out" "pass an index"

run --session a open "$fixtures/form.html" >/dev/null &
session_a=$!
run --session b open "$fixtures/next.html" >/dev/null &
wait "$session_a" "$!"
out=$(run --session a eval "document.title")
check "session a keeps its own tab" "$out" "form"
out=$(run --session b eval "document.title")
check "session b keeps its own tab" "$out" "page two"

out=$(run --session internal tab new chrome://version)
check "internal page names the block" "$out" "cannot debug tab"
out=$(run --session internal open "$fixtures/form.html")
check "open navigates away from an internal page" "$out" "title: form"

out=$(run stop)
check "stop never closes the user's browser" "$out" "surf never closes your browser"

kill "$browser_pid"
wait "$browser_pid" 2>/dev/null || true
browser_pid=
for _ in $(seq 100); do
    live_socket || break
    sleep 0.1
done
out=$(run status)
check "host removes its socket when the browser exits" "$out" "no extension bridge connected"

finish
