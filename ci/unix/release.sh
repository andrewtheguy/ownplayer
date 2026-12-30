#!/usr/bin/env bash
# What each target of a release made without GitHub Actions builds
# (scripts/publish-release.sh; the contract is at the top of
# ../devtools/release/publish-release.sh). It makes what
# .github/workflows/release.yml makes: change the two together. The Windows
# installer is ci/windows/ci.ps1 -Package.
#
# The macOS disk image is notarized with a notarytool keychain profile on the Mac,
# s3player-notary unless S3PLAYER_NOTARY_PROFILE names another (docs/desktop.md).
# A build that is not published is signed only.
set -euo pipefail

cd "$(dirname "$0")/../.."
target_dir="${CARGO_TARGET_DIR:-target}"
notary_profile="${S3PLAYER_NOTARY_PROFILE:-s3player-notary}"

# server ASSET — the server's binary, gzipped as tmp/release/ASSET.gz.
server() {
  local got
  # The server alone: the workspace's default members also hold the crate shared
  # with the apps.
  S3PLAYER_PREBUILT_FRONTEND=frontend/dist cargo build --release --locked -p s3player-server
  got="$("$target_dir/release/s3player" --version)"
  [ "$got" = "s3player $RELEASE_VERSION" ] || { echo "expected s3player $RELEASE_VERSION, built: $got" >&2; exit 1; }
  gzip -c "$target_dir/release/s3player" > "tmp/release/$1.gz"
}

case "$*" in
  prepare)
    # Built once and embedded by every server.
    cd frontend
    bun install --frozen-lockfile
    bun run build
    rm -rf node_modules
    ;;

  'check macos-arm64')
    ./build-macos-dmg.sh --check --notary-profile "$notary_profile"
    ;;

  linux-amd64 | linux-arm64)
    arch=${1#linux-}
    server "s3player-server-linux-$arch"
    cp "$target_dir/release/s3player" tmp/image/s3player
    # Debian's and Ubuntu's packages, each built in its suite's own image. Their
    # target dirs and those images go below the server's target dir, which the build
    # cache keeps, so none of it stays on the machine.
    for suite in trixie resolute; do
      SUITES=$suite DEB_TARGET_DIR="$target_dir/deb-$suite" DEB_IMAGE_DIR="$target_dir/images" \
        ./build-linux-debs.sh "$arch"
    done
    cp dist/linux/*.deb tmp/release/
    ;;

  macos-arm64)
    server s3player-server-macos-arm64
    ./build-apple.sh release
    (cd dist/apple && zip -qr ../../tmp/release/libs3player-apple.xcframework.zip libs3player-app.xcframework)
    if [ "$RELEASE_PUBLISH" = true ]; then
      notarize=(--notary-profile "$notary_profile")
    else
      notarize=(--skip-notarize)
    fi
    # CI=true: no Finder layout, as in the workflow.
    CI=true ./build-macos-dmg.sh "${notarize[@]}" aarch64-apple-darwin
    cp dist/macos/*.dmg tmp/release/
    ;;

  *) echo "no target $*" >&2; exit 2 ;;
esac
