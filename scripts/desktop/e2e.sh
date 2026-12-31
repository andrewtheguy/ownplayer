#!/usr/bin/env bash

# The desktop client's end-to-end scenarios (scripts/desktop/scenario.py) on this
# machine, Linux or macOS: the app's real window against the dev stack
# (scripts/dev-stack.sh), signing in by URL and over P2P.
#
#   ./scripts/desktop/e2e.sh            # by URL, then over P2P
#   ./scripts/desktop/e2e.sh url|p2p    # one of them
#
# It builds the app with its test driver, starts the dev stack, runs the
# scenarios and stops everything. What a run leaves (the app's log, its data,
# the sound it played, screenshots) is in tmp/desktop-e2e/<mode>.
#
# On Linux without a display it brings up Xvfb for the run (it must be
# installed: the `xvfb` package). Needs python3, and what the dev stack
# needs: podman or docker, and ffmpeg.
#
# On Windows there is no dev stack: start one elsewhere with `--p2p` and run
# scenario.py there against it (see its header), with the stack's port
# forwarded for --api.
#
# The dev stack is the one and only: a run fails at once while another dev
# stack is up (its ports are taken), and the scenarios delete every saved
# position, favorite and upload on theirs.
#
# Environment: the dev stack's (DEV_STACK_PORT, …), and
# DESKTOP_E2E_DRIVER_PORT (the app's test driver, default 9316).

set -euo pipefail

modes=(url p2p)
case "${1:-}" in
    "") ;;
    url | p2p) modes=("$1") ;;
    *) printf 'usage: %s [url|p2p]\n' "$0" >&2; exit 1 ;;
esac

project_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$project_root"
out="${project_root}/tmp/desktop-e2e"
port="${DEV_STACK_PORT:-8010}"
driver_port="${DESKTOP_E2E_DRIVER_PORT:-9316}"

info() { printf '[desktop-e2e] %s\n' "$*"; }
fail() { printf '[desktop-e2e] %s\n' "$*" >&2; exit 1; }

command -v python3 >/dev/null 2>&1 || fail "python3 is required"

stack_pid=""
xvfb_pid=""
cleanup() {
    if [[ -n "$stack_pid" ]]; then
        kill "$stack_pid" 2>/dev/null || true
        wait "$stack_pid" 2>/dev/null || true
    fi
    [[ -z "$xvfb_pid" ]] || kill "$xvfb_pid" 2>/dev/null || true
}
trap cleanup EXIT

info "building the app"
cargo build -p ownplayer-desktop --features test-driver
app="${CARGO_TARGET_DIR:-${project_root}/target}/debug/ownplayer-desktop"

mkdir -p "$out"
info "starting the dev stack on port ${port}"
./scripts/dev-stack.sh --p2p >"${out}/dev-stack.log" 2>&1 &
stack_pid=$!
for _ in $(seq 1 600); do
    grep -q "listening on http://" "${out}/dev-stack.log" && break
    kill -0 "$stack_pid" 2>/dev/null || { tail -20 "${out}/dev-stack.log" >&2; fail "the dev stack stopped"; }
    sleep 1
done
grep -q "listening on http://" "${out}/dev-stack.log" || fail "the dev stack did not start: ${out}/dev-stack.log"
server_id="$(sed -n 's/.*P2P endpoint ID: //p' "${out}/dev-stack.log")"
[[ -n "$server_id" ]] || fail "the dev stack printed no endpoint ID"

if [[ "$(uname -s)" == Linux && -z "${DISPLAY:-}" && -z "${WAYLAND_DISPLAY:-}" ]]; then
    command -v Xvfb >/dev/null 2>&1 || fail "no display, and no Xvfb to make one (install the xvfb package)"
    display=":$((90 + RANDOM % 9))"
    info "no display: starting Xvfb on ${display}"
    Xvfb "$display" -screen 0 1280x900x24 >"${out}/xvfb.log" 2>&1 &
    xvfb_pid=$!
    sleep 1
    kill -0 "$xvfb_pid" 2>/dev/null || fail "Xvfb did not start: ${out}/xvfb.log"
    # Xvfb has no GPU: the software renderer.
    export DISPLAY="$display" SLINT_BACKEND="${SLINT_BACKEND:-winit-software}"
fi

# The episode to play is one the dev stack gives chapters and a title, so that
# the chapter list and its scrubber are driven too.
for mode in "${modes[@]}"; do
    python3 scripts/desktop/scenario.py all --app "$app" --api "http://127.0.0.1:${port}" \
        --mode "$mode" --server-id "$server_id" --port "$driver_port" --out "${out}/${mode}" \
        --show Morning --day 2026-12-20 --chapters
done
info "passed: ${modes[*]}"
