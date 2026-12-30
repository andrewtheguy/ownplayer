#!/usr/bin/env bash
# Builds the desktop client's .deb as /out/$1. build-linux-debs.sh runs this in
# the image of the Dockerfile beside it, with the sources in /src and a target
# directory that is kept from one build to the next in /build/target.
set -euxo pipefail

# Copied, and so newer than what an interrupted build of another checkout left
# in the target directory: cargo compiles again only what is newer than that.
cp -r /src/. .

# cargo-deb writes the version as <version>-1, a prerelease's hyphen a tilde, so
# that 0.2.0~alpha.1 sorts before 0.2.0.
cargo build --release --locked -p s3player-desktop
cargo deb -p s3player-desktop --no-build --locked -o "/out/$1"

# Only the dependencies are worth keeping: the project's own crates are compiled
# every time, and each version would leave its own behind.
cargo clean --release --locked -p s3player-desktop -p s3player-core
