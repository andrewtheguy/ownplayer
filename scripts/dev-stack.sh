#!/usr/bin/env bash

# A real server to point a client at: the `ownplayer` binary built from this
# working tree, against a Silo S3 server and a throwaway Postgres, with a few
# short playable episodes indexed, and an empty bucket for uploads. For trying the web UI or the Apple app
# (../ownplayer-ios) by hand, where the e2e suite's own servers are gone as
# soon as it ends.
#
#   ./scripts/dev-stack.sh           # HTTP on 127.0.0.1:8010
#   ./scripts/dev-stack.sh --p2p     # and over iroh; prints the endpoint ID
#
# It prints how to sign in and serves until Ctrl-C (or SIGTERM), then stops
# everything. The data is new on every run. The P2P key is not: it is kept in
# tmp/dev-stack/p2p.key, so the endpoint ID survives restarts.
#
# Silo and Postgres are started by scripts/lib/stack.sh, which says what they
# are and where Silo comes from. The episodes are tones made with ffmpeg.
#
# Environment: DEV_STACK_PORT (default 8010; 8000 is where the frontend's
# `bun run dev` proxies to), DEV_STACK_S3_PORT (default 9410),
# DEV_STACK_PG_PORT (default 55433), SILO_BIN (an existing Silo binary).

set -euo pipefail

p2p=false
case "${1:-}" in
    "") ;;
    --p2p) p2p=true ;;
    *) printf 'usage: %s [--p2p]\n' "$0" >&2; exit 1 ;;
esac

stack_tag="dev-stack"
# shellcheck source=scripts/lib/stack.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib/stack.sh"

SERVER_PORT="${DEV_STACK_PORT:-8010}"
S3_PORT="${DEV_STACK_S3_PORT:-9410}"
PG_PORT="${DEV_STACK_PG_PORT:-55433}"
check_ports "$SERVER_PORT" "$S3_PORT" "$PG_PORT"
ACCESS_KEY="ownplayer-dev"
SECRET_KEY="ownplayer-dev-secret"
BUCKET="dev"
UPLOADS_BUCKET="dev-uploads"
PASSWORD="dev-stack"
runtime="${project_root}/tmp/dev-stack"

command -v ffmpeg >/dev/null 2>&1 || fail "ffmpeg is required to make the episodes' audio"

server_pid=""
cleanup() {
    if [[ -n "$server_pid" ]]; then
        kill "$server_pid" 2>/dev/null || true
        wait "$server_pid" 2>/dev/null || true
    fi
    stop_stack
}
trap cleanup EXIT
trap 'exit 0' INT TERM

info "building ownplayer"
(cd "$project_root" && cargo build -p ownplayer-server)
binary="${CARGO_TARGET_DIR:-${project_root}/target}/debug/ownplayer"

mkdir -p "${runtime}/audio"
start_silo "$runtime" "$S3_PORT" "$ACCESS_KEY" "$SECRET_KEY"
start_postgres "ownplayer-dev-stack" "$PG_PORT" dev

# s3 METHOD PATH [FILE], PATH being BUCKET[/KEY]: no S3 client is assumed, so the requests are curl's.
s3() {
    local method="$1" path="$2" file="${3:-}"
    local args=(--fail --silent --show-error --output /dev/null
        --aws-sigv4 "aws:amz:${SILO_REGION}:s3" --user "${ACCESS_KEY}:${SECRET_KEY}"
        --request "$method")
    [[ -z "$file" ]] || args+=(--data-binary "@${file}")
    curl "${args[@]}" "http://127.0.0.1:${S3_PORT}/${path}"
}

# episode STATION DATE FILE SHOW TITLE START END HZ SECONDS [CHAPTERS]: a tone of
# its own pitch, so episodes can be told apart by ear, and the sidecar the
# indexer reads; an empty TITLE is an episode without one. An `.m4a` is AAC and an `.ogg` is Opus, the two the library
# holds. The audio is kept between runs.
episode() {
    local station="$1" date="$2" file="$3" show="$4" title="$5" start="$6" end="$7" hz="$8" seconds="$9"
    local chapters="${10:-}"
    local audio="${runtime}/audio/${station}-${date}-${file}"
    local key="shows/${station}/${date:0:4}/${date:5:2}/${date:8:2}/${file}"
    local codec=(-c:a aac -b:a 64k)
    [[ "$file" == *.ogg ]] && codec=(-c:a libopus -b:a 16k)
    [[ -f "$audio" ]] || ffmpeg -loglevel error -y -f lavfi \
        -i "sine=frequency=${hz}:duration=${seconds}" "${codec[@]}" "$audio"
    printf '{"type":"show","show":{"name":"%s","title":"%s","date":"%s","start":"%s","end":"%s"}%s}' \
        "$show" "$title" "$date" "$start" "$end" "${chapters:+,\"chapters\":${chapters}}" \
        >"${runtime}/metadata.json"
    s3 PUT "${BUCKET}/${key}" "$audio"
    s3 PUT "${BUCKET}/${key}.metadata.json" "${runtime}/metadata.json"
}

info "seeding the buckets"
s3 PUT "$BUCKET"
s3 PUT "$UPLOADS_BUCKET"
chapters='[{"index":0,"title":"Opening","start_ms_in_show":0,"end_ms_in_show":60000},{"index":1,"title":"Middle","start_ms_in_show":60000,"end_ms_in_show":120000},{"index":2,"title":"Closing","start_ms_in_show":120000,"end_ms_in_show":180000}]'
episode rthk-radio1 2026-12-20 morning.m4a Morning "Winter solstice special" 06:00 07:00 440 180 "$chapters"
episode rthk-radio1 2026-12-21 morning.m4a Morning "" 06:00 07:00 523 180
episode rthk-radio1 2026-12-22 morning.m4a Morning "A long conversation about the year behind us, the one ahead, and what the listeners asked to hear again" 06:00 07:00 587 180
episode rthk-radio1 2026-12-22 evening.m4a Evening "" 18:00 19:00 659 120
episode rthk-radio2 2026-12-23 talk.m4a Talk "Trains and timetables" 09:00 10:00 330 120
# What the real library is like: a Chinese name, and Opus.
chapters='[{"index":0,"title":"開場","start_ms_in_show":0,"end_ms_in_show":60000},{"index":1,"title":"粵曲選段","start_ms_in_show":60000,"end_ms_in_show":120000},{"index":2,"title":"結語","start_ms_in_show":120000,"end_ms_in_show":180000}]'
episode rthk-radio5 2026-12-23 opera.ogg 戲曲天地 "帝女花選段賞析" 20:00 21:00 392 180 "$chapters"

export S3_ENDPOINT="http://127.0.0.1:${S3_PORT}" S3_BUCKET="$BUCKET" S3_REGION="$SILO_REGION"
export S3_ACCESS_KEY_ID="$ACCESS_KEY" S3_SECRET_ACCESS_KEY="$SECRET_KEY"
export UPLOADS_S3_ENDPOINT="$S3_ENDPOINT" UPLOADS_S3_BUCKET="$UPLOADS_BUCKET" UPLOADS_S3_REGION="$SILO_REGION"
export UPLOADS_S3_ACCESS_KEY_ID="$ACCESS_KEY" UPLOADS_S3_SECRET_ACCESS_KEY="$SECRET_KEY"
export DATABASE_URL="postgres://postgres:dev@127.0.0.1:${PG_PORT}/postgres"
export SITE_PASSWORD="$PASSWORD" SERVER_HOST=127.0.0.1 SERVER_PORT

# Not the project root: a `.env` there must not reach this server.
cd "$runtime"
info "indexing"
"$binary" index

if [[ "$p2p" == true ]]; then
    # Two lines: a comment with the endpoint ID, and the key.
    [[ -f p2p.key ]] || (umask 077 && "$binary" p2p-keygen >p2p.key)
    P2P_SECRET_KEY="$(sed -n 's/^P2P_SECRET_KEY=//p' p2p.key)"
    export P2P_ENABLED=true P2P_SECRET_KEY
fi

info "serving on http://127.0.0.1:${SERVER_PORT}, site password: ${PASSWORD}"
[[ "$p2p" == false ]] || info "P2P endpoint ID: $(sed -n '1s/.*: //p' p2p.key)"
info "Ctrl-C stops everything"
"$binary" server &
server_pid=$!
wait "$server_pid"
