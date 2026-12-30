#!/usr/bin/env bash
# Builds the desktop client's .deb as /out/$1. build-linux-debs.sh runs this in
# the image of the Dockerfile beside it, with the sources in /src and a target
# directory that is kept from one build to the next in /build/target.
set -euxo pipefail

if [[ -n "${DEB_SOURCE_TIMES:-}" ]]; then
  # The sources' file times go with the target directory: cargo compiles again
  # only the crates that changed.
  cp -a /src/. .
  # libopus-prebuilt's build script downloads the library below CARGO_HOME, which
  # this container starts without, and runs again when it is gone or looks new, as
  # does the script's own checkout. The commit and the version fix what they hold.
  mkdir -p /build/target/libopus-prebuilt
  ln -s /build/target/libopus-prebuilt "$CARGO_HOME/libopus-prebuilt"
  # Its tar, run as root, would keep the archive's owners, whose files the machine
  # outside could then not delete.
  export TAR_OPTIONS=--no-same-owner
  cargo fetch --locked --target "$(rustc -vV | sed -n 's/^host: //p')"
  find "$CARGO_HOME/git/checkouts" /build/target/libopus-prebuilt -exec touch -h -d @1 {} +
else
  # Copied, and so newer than what an interrupted build of another checkout left
  # in the target directory: cargo compiles again only what is newer than that.
  cp -r /src/. .
fi

# cargo-deb writes the version as <version>-1, a prerelease's hyphen a tilde, so
# that 0.2.0~alpha.1 sorts before 0.2.0.
cargo build --release --locked -p s3player-desktop
cargo deb -p s3player-desktop --no-build --locked -o "/out/$1"

# Without those times only the dependencies are worth keeping: the project's own
# crates are compiled every time, and each version would leave its own behind.
if [[ -z "${DEB_SOURCE_TIMES:-}" ]]; then
  cargo clean --release --locked -p s3player-desktop -p s3player-core
fi
