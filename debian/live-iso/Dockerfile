# Build environment of the live ISO (make -C debian/live-iso), with
# live-build only. The usbsas packages are built beforehand with the image of
# debian/packages and taken from target/debian.

FROM debian:trixie-slim

RUN apt-get update && \
    apt-get install -y --no-install-recommends \
    ca-certificates \
    live-build \
    make && \
    rm -rf /var/lib/apt/lists/*

WORKDIR /SRC
