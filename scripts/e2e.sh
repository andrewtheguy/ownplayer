#!/usr/bin/env bash

# End-to-end tests: runs the real `ownplayer` binary (`index` and `server`)
# against a Silo S3 server and a throwaway Postgres, then tears both down.
#
#   ./scripts/e2e.sh                 # whole suite (crates/ownplayer-server/tests/e2e.rs)
#   ./scripts/e2e.sh player          # only tests whose name contains "player"
#   ./scripts/e2e.sh --coverage      # unit + e2e under cargo-llvm-cov, one report
#
# Silo and Postgres are started by scripts/lib/stack.sh, which says what
# they are and where Silo comes from.
#
# Postgres is the throwaway container, unless OWNPLAYER_E2E_DATABASE_URL
# already points at a server whose user may CREATE DATABASE: every test
# creates and drops its own database, and uses its own bucket, so tests run
# in parallel and leave nothing behind.
#
# Environment: SILO_S3_PORT (default 9400), E2E_PG_PORT (default 55432),
# SILO_BIN (an existing Silo binary), OWNPLAYER_E2E_DATABASE_URL.

set -euo pipefail

coverage=false
if [[ "${1:-}" == "--coverage" ]]; then
    coverage=true
    shift
    command -v cargo-llvm-cov >/dev/null 2>&1 ||
        { printf '[e2e] ERROR: cargo-llvm-cov is required for --coverage\n' >&2; exit 1; }
fi

stack_tag="e2e"
# shellcheck source=scripts/lib/stack.sh
source "$(dirname "${BASH_SOURCE[0]}")/lib/stack.sh"
trap stop_stack EXIT

SILO_ACCESS_KEY="ownplayer-e2e"
SILO_SECRET_KEY="ownplayer-e2e-secret"
SILO_S3_PORT="${SILO_S3_PORT:-9400}"
E2E_PG_PORT="${E2E_PG_PORT:-55432}"
check_ports "$SILO_S3_PORT" "$E2E_PG_PORT"

# This path is disposable, under tmp/.
start_silo "${project_root}/tmp/e2e" "$SILO_S3_PORT" "$SILO_ACCESS_KEY" "$SILO_SECRET_KEY"

database_url="${OWNPLAYER_E2E_DATABASE_URL:-}"
if [[ -z "$database_url" ]]; then
    start_postgres "ownplayer-e2e-$$" "$E2E_PG_PORT" e2e
    database_url="postgres://postgres:e2e@127.0.0.1:${E2E_PG_PORT}/postgres"
fi

export OWNPLAYER_E2E_S3_ENDPOINT="http://127.0.0.1:${SILO_S3_PORT}"
export OWNPLAYER_E2E_S3_ACCESS_KEY_ID="$SILO_ACCESS_KEY"
export OWNPLAYER_E2E_S3_SECRET_ACCESS_KEY="$SILO_SECRET_KEY"
export OWNPLAYER_E2E_S3_REGION="$SILO_REGION"
export OWNPLAYER_E2E_DATABASE_URL="$database_url"
cd "$project_root"

if [[ "$coverage" == true ]]; then
    # The e2e tests spawn the instrumented binary, so its runs count too.
    info "running unit and e2e tests under cargo-llvm-cov"
    cargo llvm-cov clean --workspace
    cargo llvm-cov --no-report
    cargo llvm-cov --no-report -p ownplayer-server --test e2e -- --ignored "$@"
    cargo llvm-cov report --summary-only
    cargo llvm-cov report --html --output-dir tmp/coverage
    info "HTML report: tmp/coverage/html/index.html"
else
    info "running crates/ownplayer-server/tests/e2e.rs"
    cargo test -p ownplayer-server --test e2e -- --ignored "$@"
fi
info "end-to-end tests passed"
