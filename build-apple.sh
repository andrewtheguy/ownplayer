#!/usr/bin/env bash
#
# Build the P2P client core (crates/ownplayer-core) for the iOS app: a static
# library for iOS devices and the iOS Simulator, both Apple Silicon only,
# bundled with its C header into dist/apple/libownplayer-app.xcframework.
#
# The sibling app (../ownplayer-ios) links it through its own Swift package: by
# default the copy a release of this repo publishes
# (libownplayer-apple.xcframework.zip), or this local build, reached through a
# committed symlink, when OWNPLAYER_LOCAL_XCFRAMEWORK=1. This script only
# writes dist/apple. It runs on a Mac: xcodebuild makes the bundle.
#
# Usage:
#   ./build-apple.sh            # release build (default)
#   ./build-apple.sh debug      # debug build (faster compile, huge .a)
#
set -euo pipefail

PROFILE="${1:-release}"
TARGETS=(aarch64-apple-ios aarch64-apple-ios-sim)
# The app's deployment target (../ownplayer-ios/project.yml). A library built
# for a newer OS than the app's makes the linker warn.
export IPHONEOS_DEPLOYMENT_TARGET="${IPHONEOS_DEPLOYMENT_TARGET:-18.4}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

case "$PROFILE" in
  release) CARGO_FLAGS="--release"; OUT_SUBDIR="release" ;;
  debug)   CARGO_FLAGS="";          OUT_SUBDIR="debug"   ;;
  *) echo "unknown profile '$PROFILE' (use 'release' or 'debug')" >&2; exit 1 ;;
esac

command -v xcodebuild >/dev/null || { echo "xcodebuild not found: this script needs a Mac with Xcode" >&2; exit 1; }

HEADERS="crates/ownplayer-core/apple"
# Where cargo puts the libraries: CARGO_TARGET_DIR when a CI driver moves the
# build cache out of the checkout, else ./target.
TARGET_DIR="${CARGO_TARGET_DIR:-$SCRIPT_DIR/target}"
DIST="$SCRIPT_DIR/dist/apple"
XCFRAMEWORK="$DIST/libownplayer-app.xcframework"

libraries=()
for target in "${TARGETS[@]}"; do
  if ! rustup target list --installed | grep -q "^${target}$"; then
    echo "Installing Rust target ${target}..."
    rustup target add "$target"
  fi
  echo "Building libownplayer_core.a [$PROFILE] for $target ..."
  # shellcheck disable=SC2086  # CARGO_FLAGS is empty or one word
  cargo rustc -p ownplayer-core --lib --crate-type staticlib --locked ${CARGO_FLAGS} --target "$target"
  libraries+=(-library "${TARGET_DIR}/${target}/${OUT_SUBDIR}/libownplayer_core.a" -headers "$HEADERS")
done

echo "Creating $(basename "$XCFRAMEWORK") ..."
mkdir -p "$DIST"
rm -rf "$XCFRAMEWORK"
xcodebuild -create-xcframework "${libraries[@]}" -output "$XCFRAMEWORK"

echo "Staged: $XCFRAMEWORK"
echo
echo "To build the app against it:"
echo "    cd ../ownplayer-ios"
echo "    OWNPLAYER_LOCAL_XCFRAMEWORK=1 xcodegen generate"
echo "    OWNPLAYER_LOCAL_XCFRAMEWORK=1 xcodebuild -project ownplayer-app.xcodeproj -scheme ownplayer-app ..."
