# check=skip=InvalidDefaultArgInFrom
# The desktop client's .deb, for the Debian or Ubuntu release of BASE_IMAGE:
# build-linux-debs.sh runs this, from the repository's root.
ARG BASE_IMAGE=debian:trixie
FROM ${BASE_IMAGE} AS build
ARG BASE_IMAGE
ARG TARGETARCH

ENV DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-euxo", "pipefail", "-c"]

# clang and mold are the linker of .cargo/config.toml. libclang is for the
# bindings to PipeWire, which its crate generates.
RUN apt-get update; \
    apt-get install -y --no-install-recommends \
        build-essential ca-certificates clang curl dpkg-dev mold pkg-config \
        libasound2-dev libclang-dev libfontconfig1-dev libpipewire-0.3-dev \
        libxkbcommon-dev; \
    rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable; \
    cargo install cargo-deb --version 3.8.0 --locked

WORKDIR /build
COPY . .

# cargo-deb writes the version as <version>-1, a prerelease's hyphen a tilde, so
# that 0.2.0~alpha.1 sorts before 0.2.0.
#
# The target directory is one for every checkout built on this machine, and cargo
# compiles again only what is newer than its last build. A checkout's files can be
# older than another's build, so they are touched: else its program goes out.
RUN --mount=type=cache,target=/usr/local/cargo/registry,id=desktop-deb-registry-${TARGETARCH} \
    --mount=type=cache,target=/build/target,id=desktop-deb-target-${BASE_IMAGE}-${TARGETARCH} \
    suite="$(. /etc/os-release; echo "${VERSION_CODENAME}")"; \
    find crates -type f -exec touch {} +; \
    cargo build --release --locked -p s3player-desktop; \
    mkdir /out; \
    cargo deb -p s3player-desktop --no-build --locked \
        -o "/out/s3player-desktop-client-${suite}-$(dpkg --print-architecture).deb"

# The package on a machine that has nothing else: it installs, and what it
# depends on, without what it only recommends, is every library the app links
# and every one the crates under its window load by name at run time, which
# dpkg-shlibdeps ($auto) cannot see. Both kinds have their names in the binary.
FROM ${BASE_IMAGE} AS check
SHELL ["/bin/bash", "-euxo", "pipefail", "-c"]
COPY --from=build /out /out
RUN apt-get update; \
    DEBIAN_FRONTEND=noninteractive apt-get install -y --no-install-recommends /out/*.deb; \
    app=/usr/bin/s3player-desktop; \
    ldconfig -p | awk '{ print $1 }' | sort -u > /installed; \
    grep -aoE 'lib[A-Za-z0-9_+-]+\.so\.[0-9]+' "$app" | sort -u > /named; \
    grep -qx libX11.so.6 /named; \
    missing="$(comm -13 /installed /named)"; \
    if [ -n "$missing" ]; then \
        echo "the package depends on nothing that brings:" $missing >&2; exit 1; \
    fi; \
    dpkg-deb --field /out/*.deb

FROM scratch
COPY --from=check /out /
