#!/usr/bin/env bash
# The Rust lint and tests of the workflows, with the same flags: on macOS those
# of desktop-macos.yml, on Linux those of ci.yml's `backend` and `desktop` jobs.
# When this file and a workflow disagree, the workflow is right and this is stale.
#
# It runs on whatever machine it is invoked on and installs nothing. For macvm,
# from this working tree and with the cargo target dir kept in restic:
#
#   ci/unix/remote.sh -H macvm
#
# Not here: the end-to-end suites (scripts/e2e.sh, scripts/desktop/e2e.sh), the
# frontend's checks, and packaging.
set -euo pipefail

cd "$(dirname "$0")/../.."
# A non-interactive ssh shell skips the profile that puts rustup's bin dir on PATH.
export PATH="$HOME/.cargo/bin:$PATH"

step() {
    local name=$1; shift
    echo ''
    echo "== $name =="
    echo "   cargo $*"
    cargo "$@"
}

echo '== toolchain =='
uname -sm
rustc --version
cargo --version
cargo clippy --version
[ -z "${CARGO_TARGET_DIR:-}" ] || echo "   CARGO_TARGET_DIR=$CARGO_TARGET_DIR"

if [ "$(uname -s)" != Darwin ]; then
    step 'Server: clippy' clippy --locked --all-targets -- -D warnings
    step 'Server: test' test --locked
fi
step 'Desktop client: clippy' clippy --locked -p 'ownplayer-desktop*' --all-targets --features test-driver -- -D warnings
step 'Desktop client: test' test --locked -p 'ownplayer-desktop*'

echo ''
echo 'all steps passed'
