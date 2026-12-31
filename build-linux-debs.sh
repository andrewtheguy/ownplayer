#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'USAGE'
Usage:
  [SUITES="trixie resolute"] ./build-linux-debs.sh [ARCH ...]

Builds the desktop client's .deb with Docker (or podman's docker command), for each
suite it is released for, Debian 13 (trixie) and Ubuntu 26.04 (resolute), into
dist/linux/ownplayer-desktop-client-<suite>-<arch>.deb. SUITES picks the suites,
both by default. ARCH is amd64 or arm64, this machine's by default; another
than this machine's needs QEMU's binfmt handlers, and is slow.

Each package is installed on a clean image of its suite before it is written,
to see that it depends on every library the app loads
(crates/ownplayer-desktop/linux/check-deb.sh).

The compiled dependencies are kept for the next build in a Docker volume for each
suite and architecture, or in the directory DEB_TARGET_DIR (an absolute path),
which is for one suite and architecture. With DEB_TARGET_DIR no volume is made at
all: the crates are downloaded anew.
The project's own crates are compiled every time, unless DEB_SOURCE_TIMES is set: it
says that the sources' file times go with DEB_TARGET_DIR, as devtools' build cache
makes them, so that only the crates that changed are compiled.

With DEB_IMAGE_DIR (an absolute path) the image a suite is built in is kept there
as an archive, for a cache to hold, and not in Docker: it is loaded from there, or
built and saved when the Dockerfile or stable Rust has changed, and removed after
the build.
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

LINUX_DIR="crates/ownplayer-desktop/linux"
OUT_DIR="dist/linux"
mkdir -p "$OUT_DIR"
# In it, so that a finished package only has to be renamed.
work="$(mktemp -d "$PWD/$OUT_DIR/.build-XXXXXX")"
trap 'rm -rf "$work"' EXIT

[[ -z "${DEB_TARGET_DIR:-}" ]] || mkdir -p "$DEB_TARGET_DIR"
[[ -z "${DEB_IMAGE_DIR:-}" ]] || mkdir -p "$DEB_IMAGE_DIR"

# build_image: $name for $arch from $image, or its archive in DEB_IMAGE_DIR.
build_image() {
  local rust key archive=""
  if [[ -n "${DEB_IMAGE_DIR:-}" ]]; then
    rust="$(curl -fsSL https://static.rust-lang.org/dist/channel-rust-stable.toml.sha256 | cut -c1-64)"
    key="$({ cat "$LINUX_DIR/Dockerfile"; echo "$image $rust"; } | sha256sum | cut -c1-16)"
    archive="$DEB_IMAGE_DIR/$name-$key.tar"
    if [[ -f "$archive" ]]; then
      echo "loading $name from $archive"
      docker load -i "$archive"
      return
    fi
  fi
  docker build \
    --platform "linux/$arch" \
    --build-arg "BASE_IMAGE=$image" \
    --tag "$name" \
    "$LINUX_DIR"
  if [[ -n "$archive" ]]; then
    rm -f "$DEB_IMAGE_DIR/$name-"*.tar
    docker save -o "$archive" "$name"
  fi
}

# Only what the build needs: not .env, for one, which the dependencies' build
# scripts could read.
sources=()
for path in .cargo Cargo.lock Cargo.toml crates; do
  sources+=(--volume "$PWD/$path:/src/$path:ro")
done

for suite in "${SUITES[@]}"; do
  case "$suite" in
    trixie)   image=docker.io/library/debian:trixie ;;
    resolute) image=docker.io/library/ubuntu:26.04 ;;
    *) die "unknown suite '$suite': trixie or resolute" ;;
  esac
  for arch in "${ARCHES[@]}"; do
    name="ownplayer-desktop-deb-$suite-$arch"
    deb="ownplayer-desktop-client-$suite-$arch.deb"
    build_image
    if [[ -n "${DEB_TARGET_DIR:-}" ]]; then
      caches=(--volume "$DEB_TARGET_DIR:/build/target")
    else
      caches=(--volume "$name-target:/build/target" --volume "$name-registry:/usr/local/cargo/registry")
    fi
    docker run --rm --platform "linux/$arch" \
      "${sources[@]}" \
      --env DEB_SOURCE_TIMES="${DEB_SOURCE_TIMES:-}" \
      --volume "$PWD/$LINUX_DIR/build-deb.sh:/build-deb.sh:ro" \
      "${caches[@]}" \
      --volume "$work:/out" \
      "$name" /build-deb.sh "$deb"
    docker run --rm --platform "linux/$arch" \
      --volume "$PWD/$LINUX_DIR/check-deb.sh:/check-deb.sh:ro" \
      --volume "$work/$deb:/out/$deb:ro" \
      "$image" /check-deb.sh
    [[ -z "${DEB_IMAGE_DIR:-}" ]] || docker rmi "$name"
    mv "$work/$deb" "$OUT_DIR/$deb"
    echo "built $OUT_DIR/$deb"
  done
done
