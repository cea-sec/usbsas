FROM rust:slim-trixie

RUN set -eux; \
    apt-get update && \
    apt-get install -y --no-install-recommends \
    pkgconf \
    clang \
    make \
    cmake \
    curl \
    git \
    protobuf-compiler \
    libfuse3-dev \
    libssl-dev \
    libkrb5-dev \
    libdbus-1-dev \
    libudev-dev \
    libseccomp-dev \
    live-build \
    dpkg-dev \
    clamav-daemon \
    clamav-freshclam && \
    cargo install cargo-deb --version 3.8.0 --locked && \
    freshclam

# Install the toolchain pinned in rust-toolchain.toml
COPY rust-toolchain.toml /tmp/toolchain/
RUN cd /tmp/toolchain && rustup toolchain install && rm -rf /tmp/toolchain

ENV CARGO_HOME=/SRC/target/.cargo

WORKDIR /SRC
