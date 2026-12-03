# Build environment of the Debian packages (make -C debian/packages) and of
# the integration tests.

# Pinned by digest (multi-arch index), updated by Dependabot
FROM rust:slim-trixie@sha256:391b75c3f92c9be38199a8c5b93a4e05394f1b33e288aac99f327706f918a578

# Enable reproducible builds for debian packages (--build-arg REPRODUCIBLE=1)
ARG REPRODUCIBLE=

RUN set -eux; \
    if [ -n "$REPRODUCIBLE" ]; then \
        src=/etc/apt/sources.list.d/debian.sources; \
        sed -i -e '/^URIs: /d' \
            -e 's|^# \(http://snapshot\.debian\.org/archive/[a-z-]*/[0-9]\{8\}T[0-9]\{6\}Z\)$|URIs: \1|' \
            "$src"; \
        test "$(grep -c '^URIs: http://snapshot\.debian\.org/' "$src")" -eq "$(grep -c '^Types:' "$src")"; \
        echo 'Acquire::Check-Valid-Until "false";' > /etc/apt/apt.conf.d/99snapshot; \
    fi; \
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
    dpkg-dev \
    clamav-daemon && \
    rm -rf /var/lib/apt/lists/* && \
    cargo install cargo-deb --version 3.8.0 --locked

# Install the toolchain pinned in rust-toolchain.toml
COPY rust-toolchain.toml /tmp/toolchain/
RUN cd /tmp/toolchain && rustup toolchain install && rm -rf /tmp/toolchain

ENV CARGO_HOME=/SRC/target/.cargo

WORKDIR /SRC
