# check=skip=InvalidDefaultArgInFrom
# What the desktop client's .deb is built with, for the Debian or Ubuntu release
# of BASE_IMAGE. build-linux-debs.sh makes this image and runs build-deb.sh in it.
ARG BASE_IMAGE=debian:trixie
FROM ${BASE_IMAGE}

ENV DEBIAN_FRONTEND=noninteractive
SHELL ["/bin/bash", "-euxo", "pipefail", "-c"]

# clang and mold are the linker of .cargo/config.toml. libclang is for the
# bindings to PipeWire and FFmpeg, which their crates generate.
RUN apt-get update; \
    apt-get install -y --no-install-recommends \
        build-essential ca-certificates clang curl dpkg-dev mold pkg-config \
        libasound2-dev libavcodec-dev libclang-dev libfontconfig1-dev \
        libpipewire-0.3-dev libxkbcommon-dev; \
    rm -rf /var/lib/apt/lists/*
ENV RUSTUP_HOME=/usr/local/rustup CARGO_HOME=/usr/local/cargo PATH=/usr/local/cargo/bin:$PATH
RUN curl -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal --default-toolchain stable; \
    cargo install cargo-deb --version 3.8.0 --locked

WORKDIR /build
