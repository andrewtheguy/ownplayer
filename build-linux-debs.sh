#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  [SUITES="trixie resolute"] ./build-linux-debs.sh [ARCH ...]

Builds the desktop client's .deb with Docker (or podman's docker command), for each
suite it is released for, Debian 13 (trixie) and Ubuntu 26.04 (resolute), into
dist/linux/s3player-desktop-client-<suite>-<arch>.deb. SUITES picks the suites,
both by default. ARCH is amd64 or arm64, this machine's by default; another
than this machine's needs QEMU's binfmt handlers, and is slow.

Each package is installed on a clean image of its suite before it is written,
to see that it depends on every library the app loads
(crates/s3player-desktop/linux/Dockerfile).
USAGE
}

die() { echo "error: $*" >&2; exit 1; }

ARCHES=()
for arg in "$@"; do
  case "$arg" in
    -h|--help)   usage; exit 0 ;;
    amd64|arm64) ARCHES+=("$arg") ;;
    *)           die "unexpected argument: $arg (see --help)" ;;
  esac
done
if [[ ${#ARCHES[@]} -eq 0 ]]; then
  case "$(uname -m)" in
    x86_64)        ARCHES=(amd64) ;;
    aarch64|arm64) ARCHES=(arm64) ;;
    *) die "no package for this machine's $(uname -m)" ;;
  esac
fi
read -r -a SUITES <<<"${SUITES:-trixie resolute}"

cd "$(dirname "${BASH_SOURCE[0]}")"

OUT_DIR="dist/linux"
mkdir -p "$OUT_DIR"
for suite in "${SUITES[@]}"; do
  case "$suite" in
    trixie)   image=docker.io/library/debian:trixie ;;
    resolute) image=docker.io/library/ubuntu:26.04 ;;
    *) die "unknown suite '$suite': trixie or resolute" ;;
  esac
  for arch in "${ARCHES[@]}"; do
    deb="$OUT_DIR/s3player-desktop-client-$suite-$arch.deb"
    rm -f "$deb"
    docker buildx build \
      --platform "linux/$arch" \
      --build-arg "BASE_IMAGE=$image" \
      --build-arg "SUITE=$suite" \
      --file crates/s3player-desktop/linux/Dockerfile \
      --output "type=local,dest=$OUT_DIR" \
      .
    [[ -f "$deb" ]] || die "the build wrote no $deb"
    echo "built $deb"
  done
done
