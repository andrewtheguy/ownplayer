#!/usr/bin/env bash
#
# Build the P2P client core (crates/s3player-p2p) for the Apple app: a static
# library for iOS devices, the iOS Simulator (Apple Silicon hosts) and macOS
# (universal: the Mac app is released for Apple Silicon and Intel), bundled
# with its C header into dist/apple/libs3player-app.xcframework.
#
# The sibling app (../s3player-app) links it through its own Swift package: by
# default the copy a release of this repo publishes
# (libs3player-apple.xcframework.zip), or this local build, reached through a
# committed symlink, when S3PLAYER_LOCAL_XCFRAMEWORK=1. This script only
# writes dist/apple. It runs on a Mac: xcodebuild makes the bundle.
#
# Usage:
#   ./build-apple.sh            # release build (default)
#   ./build-apple.sh debug      # debug build (faster compile, huge .a)
#
set -euo pipefail

PROFILE="${1:-release}"
# One xcframework slice each, except the two macOS targets, which are joined
# into one universal library: a slice is a platform, not an architecture.
IOS_TARGETS=(aarch64-apple-ios aarch64-apple-ios-sim)
MACOS_TARGETS=(aarch64-apple-darwin x86_64-apple-darwin)
# The app's deployment targets (../s3player-app/project.yml). A library built
# for a newer OS than the app's makes the linker warn.
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-18.4}"
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-15.4}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

case "$PROFILE" in
  release) CARGO_FLAGS="--release"; OUT_SUBDIR="release" ;;
  debug)   CARGO_FLAGS="";          OUT_SUBDIR="debug"   ;;
  *) echo "unknown profile '$PROFILE' (use 'release' or 'debug')" >&2; exit 1 ;;
esac

command -v xcodebuild >/dev/null || { echo "xcodebuild not found: this script needs a Mac with Xcode" >&2; exit 1; }

HEADERS="crates/s3player-p2p/apple"
# Where cargo puts the libraries: CARGO_TARGET_DIR when a CI driver moves the
# build cache out of the checkout, else ./target.
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
DIST="$SCRIPT_DIR/dist/apple"
XCFRAMEWORK="$DIST/libs3player-app.xcframework"

build() {
  local target=$1
  if ! rustup target list --installed | grep -q "^${target}$"; then
    echo "Installing Rust target ${target}..."
    rustup target add "$target"
  fi
  echo "Building libs3player_p2p.a [$PROFILE] for $target ..."
  # shellcheck disable=SC2086  # CARGO_FLAGS is empty or one word
  cargo build -p s3player-p2p --lib --locked ${CARGO_FLAGS} --target "$target"
}

libraries=()
for target in "${IOS_TARGETS[@]}"; do
  build "$target"
  libraries+=(-library "${TARGET_DIR}/${target}/${OUT_SUBDIR}/libs3player_p2p.a" -headers "$HEADERS")
done

macos_libraries=()
for target in "${MACOS_TARGETS[@]}"; do
  build "$target"
  macos_libraries+=("${TARGET_DIR}/${target}/${OUT_SUBDIR}/libs3player_p2p.a")
done
MACOS_UNIVERSAL="${TARGET_DIR}/apple-macos-universal/${OUT_SUBDIR}/libs3player_p2p.a"
mkdir -p "$(dirname "$MACOS_UNIVERSAL")"
lipo -create "${macos_libraries[@]}" -output "$MACOS_UNIVERSAL"
libraries+=(-library "$MACOS_UNIVERSAL" -headers "$HEADERS")

echo "Creating $(basename "$XCFRAMEWORK") ..."
mkdir -p "$DIST"
rm -rf "$XCFRAMEWORK"
xcodebuild -create-xcframework "${libraries[@]}" -output "$XCFRAMEWORK"

echo "Staged: $XCFRAMEWORK"
echo
echo "To build the app against it:"
echo "    cd ../s3player-app"
echo "    S3PLAYER_LOCAL_XCFRAMEWORK=1 xcodegen generate"
echo "    S3PLAYER_LOCAL_XCFRAMEWORK=1 xcodebuild -project s3player-app.xcodeproj -scheme s3player-app ..."
