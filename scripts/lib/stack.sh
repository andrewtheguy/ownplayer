# shellcheck shell=bash
#
# Sourced by scripts/e2e.sh and scripts/dev-stack.sh: a Silo S3 server and a
# throwaway Postgres to run the real `ownplayer` binary against.
#
# Silo (https://github.com/pgsty/silo) is a MinIO fork: one binary, a data
# directory, and root credentials in the environment. Its configuration and
# health surfaces are still MinIO's, hence the `MINIO_*` variables and the
# `/minio/health/live` probe. It is downloaded once into tmp/tools and
# checksum-verified; SILO_BIN names an existing binary instead.
#
# Postgres is a `postgres:17-alpine` container (podman, else docker).
#
# The caller sets `stack_tag`, the prefix of its messages, before sourcing,
# and gets `stop_stack` as its EXIT trap.

stack_tag="${stack_tag:?set stack_tag before sourcing stack.sh}"

SILO_RELEASE="RELEASE.2026-09-16T00-00-00Z"
SILO_VERSION="20260916000000.0.0"
# SHA-256 of the official linux archives for the release above.
SILO_SHA256_AMD64="381e745510a8fb64323d7bb3207f95984b7f4ed826f4fcad318f97683c420c73"
SILO_SHA256_ARM64="6e697d3e1d70f2343fe829cd6820a0b840d4619f1dde546424de80e529636ed2"
SILO_REGION="us-east-1"
PG_IMAGE="docker.io/library/postgres:17-alpine"

project_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
silo_binary="${SILO_BIN:-${project_root}/tmp/tools/silo-${SILO_VERSION}}"

info() {
    printf '[%s] %s\n' "$stack_tag" "$*"
}

fail() {
    printf '[%s] ERROR: %s\n' "$stack_tag" "$*" >&2
    exit 1
}

check_ports() {
    local port
    for port in "$@"; do
        if ! [[ "$port" =~ ^[0-9]+$ ]] || (( port < 1 || port > 65535 )); then
            fail "ports must be integers from 1 through 65535"
        fi
    done
}

download_silo() {
    local arch expected_sha256 actual_sha256 archive
    [[ "$(uname -s)" == "Linux" ]] || fail "set SILO_BIN to a Silo ${SILO_RELEASE} binary"
    case "$(uname -m)" in
        x86_64) arch="amd64"; expected_sha256="$SILO_SHA256_AMD64" ;;
        aarch64 | arm64) arch="arm64"; expected_sha256="$SILO_SHA256_ARM64" ;;
        *) fail "set SILO_BIN to a Silo ${SILO_RELEASE} binary" ;;
    esac
    mkdir -p "$(dirname "$silo_binary")"
    archive="${silo_binary}.tar.gz"
    info "downloading Silo ${SILO_RELEASE} (linux/${arch})"
    curl --fail --location --silent --show-error --output "$archive" \
        "https://github.com/pgsty/silo/releases/download/${SILO_RELEASE}/silo_${SILO_VERSION}_linux_${arch}.tar.gz"
    actual_sha256="$(sha256sum "$archive" | awk '{ print $1 }')"
    if [[ "$actual_sha256" != "$expected_sha256" ]]; then
        rm -f "$archive"
        fail "Silo checksum mismatch: expected ${expected_sha256}, got ${actual_sha256}"
    fi
    # The archive carries the server as a bare `silo` at its root.
    tar -xzf "$archive" -O silo >"${silo_binary}.download"
    rm -f "$archive"
    chmod +x "${silo_binary}.download"
    mv "${silo_binary}.download" "$silo_binary"
}

wait_for() {
    local what="$1"
    shift
    for _ in $(seq 1 60); do
        if "$@" >/dev/null 2>&1; then
            return 0
        fi
        sleep 0.5
    done
    fail "${what} did not become ready"
}

silo_pid=""
container_runtime=""
pg_container=""

# start_silo RUNTIME_DIR PORT ACCESS_KEY SECRET_KEY: with a fresh data
# directory, RUNTIME_DIR/silo-data, and its log in RUNTIME_DIR/silo.log.
start_silo() {
    local runtime="$1" port="$2" access_key="$3" secret_key="$4"
    [[ -x "$silo_binary" ]] || download_silo
    rm -rf "${runtime}/silo-data"
    mkdir -p "${runtime}/silo-data"
    info "starting Silo on 127.0.0.1:${port} (log: ${runtime#"${project_root}/"}/silo.log)"
    MINIO_ROOT_USER="$access_key" \
        MINIO_ROOT_PASSWORD="$secret_key" \
        MINIO_REGION="$SILO_REGION" \
        "$silo_binary" server "${runtime}/silo-data" \
        --address "127.0.0.1:${port}" --quiet >"${runtime}/silo.log" 2>&1 &
    silo_pid=$!
    wait_for "Silo" curl --fail --silent --output /dev/null \
        "http://127.0.0.1:${port}/minio/health/live"
}

# start_postgres CONTAINER PORT PASSWORD: the server is then at
# postgres://postgres:PASSWORD@127.0.0.1:PORT/postgres.
start_postgres() {
    local port="$2" password="$3"
    if command -v podman >/dev/null 2>&1; then
        container_runtime="podman"
    elif command -v docker >/dev/null 2>&1; then
        container_runtime="docker"
    else
        fail "podman or docker is required for Postgres"
    fi
    pg_container="$1"
    info "starting Postgres (${PG_IMAGE}) on 127.0.0.1:${port} via ${container_runtime}"
    "$container_runtime" rm --force "$pg_container" >/dev/null 2>&1 || true
    "$container_runtime" run --detach --rm --name "$pg_container" \
        --env "POSTGRES_PASSWORD=${password}" \
        --publish "127.0.0.1:${port}:5432" \
        "$PG_IMAGE" >/dev/null
    # pg_isready over TCP: the image's init phase serves only the unix socket.
    wait_for "Postgres" "$container_runtime" exec "$pg_container" \
        pg_isready --host 127.0.0.1 --username postgres
}

stop_stack() {
    if [[ -n "$silo_pid" ]]; then
        kill "$silo_pid" 2>/dev/null || true
        wait "$silo_pid" 2>/dev/null || true
    fi
    if [[ -n "$pg_container" ]]; then
        "$container_runtime" rm --force "$pg_container" >/dev/null 2>&1 || true
    fi
}
