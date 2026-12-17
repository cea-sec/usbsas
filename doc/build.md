# usbsas build

* [Requirements](#requirements)
* [Building on Debian](#debian)
* [Build options](#options)
* [Building with Docker](#docker)
* [Debian packages](#packages)
* [Reproducible Debian packages](#rpackages)
* [Live ISO](#liveiso)
* [Tests](#tests)

## <a name="requirements">Requirements</a>

usbsas is built with `cargo`, which fetches the Rust dependencies. It also
needs a few system libraries and tools:

| Dependency | Used by |
|------------|---------|
| Rust toolchain (`rustc`, `cargo`), recent stable, edition 2024 | everything |
| `pkgconf`, `clang`, `cmake`, `make` | building the vendored C libraries (FatFs, ntfs-3g) and the bindings |
| `protobuf-compiler` (`protoc`) | generating the protocol code (`usbsas-proto`) |
| `libseccomp` | sandboxing |
| `libusb-1.0`, `libudev` | accessing USB devices |
| `libssl`, `libkrb5` | network processes (TLS, Kerberos authentication) |
| `libdbus-1` | graphical client |
| `libfuse3` | `usbsas-fuse-mount` tool |
| `clamav-daemon`, `clamav-freshclam` | analyzer server (and integration tests) |

The vendored C libraries are already in the repository:

* [FatFs](http://elm-chan.org/fsw/ff/00index_e.html), to read and write exFAT
  (patched sources in `usbsas-fsrw/ff/src/ff`),
* [ntfs-3g](https://github.com/tuxera/ntfs-3g), to write NTFS (patched sources in
  `usbsas-fsrw/ntfs3g/src/ntfs-3g`).

## <a name="debian">Building on Debian</a>

These instructions target Debian 13 (trixie), the distribution used to build
the official packages. Other distributions work too, with their own package
names.

Install the dependencies:

```shell
$ sudo apt install -y --no-install-recommends \
      curl git make pkgconf clang cmake protobuf-compiler dpkg-dev \
      libseccomp-dev libusb-1.0-0-dev libudev-dev libssl-dev libkrb5-dev \
      libdbus-1-dev libfuse3-dev
```

usbsas uses recent Rust features: if the `rustc` packaged by the distribution
is too old, install the toolchain with [rustup](https://rustup.rs/) instead:

```shell
$ curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Then build everything:

```shell
$ git clone https://github.com/cea-sec/usbsas.git
$ cd usbsas
$ cargo build --release --all
```

The programs are in `target/release`. When running them from there, usbsas
looks for its processes in the same directory (see `USBSAS_BIN_PATH` below).

Without `--all`, only the default workspace members are built: the server, its
processes and the client (not the HID driver, the analyzer server nor the
tools). A single component can be built with `-p`:

```shell
$ cargo build --release
$ cargo build --release -p usbsas-hid
```

To try usbsas from the build directory, see [Running from the build
directory](./configuration.md#devrun) in the configuration documentation.

## <a name="options">Build options</a>

### Environment variables

Two paths are set at build time:

| Variable | Default | Description |
|----------|---------|-------------|
| `USBSAS_BIN_PATH` | the cargo target directory (e.g. `target/release`) | Where processes look for the executables of their children. Packages use `/usr/libexec`. |
| `USBSAS_CONFIG` | `/etc/usbsas/config.toml` | Default path of the configuration file. |

```shell
$ USBSAS_BIN_PATH=/usr/libexec USBSAS_CONFIG=/etc/usbsas/config.toml cargo build --release --all
```

### Features

| Feature | Crate | Default | Description |
|---------|-------|---------|-------------|
| `authkrb` | `usbsas-net` | no | Kerberos authentication with remote servers |
| `native-tls` | `usbsas-net` | yes | Use the system TLS library |
| `rustls` | `usbsas-net` | no | Use rustls instead of the system TLS library (the default `native-tls` feature must be disabled) |
| `landlock-best-effort` | `usbsas-sandbox` | no | Apply landlock rules as much as the kernel supports (a warning is logged) instead of failing when they can't all be enforced. Only for kernels without landlock ABI 4 (Linux 6.7), it weakens the sandbox. |
| `log-json` | `usbsas-utils` | no | Write logs as JSON objects (one per line), with the session id |
| `mock` | several | no | Replace real USB devices with files, see [Tests](#tests) |
| `integration-tests` | `usbsas` | no | Deterministic reports (fixed date and hostname) for the integration tests |
| `allow-http` | `usbsas-net` | no | Allow plain HTTP and TLS < 1.3 (by default, only HTTPS with TLS >= 1.3 is allowed), for the integration tests |

Features of a dependency crate are enabled with its name, for example:

```shell
$ cargo build --release --all --features usbsas-utils/log-json
```

`mock`, `integration-tests` and `allow-http` are for tests only and must never be enabled in
a production build.

## <a name="docker">Building with Docker</a>

`debian/packages/Dockerfile` describes the build environment used by the
continuous integration and for releases (Debian trixie with all the build
dependencies, `cargo-deb`, and `clamd` for the integration tests).

```shell
$ docker build -t usbsas-builder:debian -f debian/packages/Dockerfile .
$ docker run -t -u $(id -u):$(id -g) -v $(pwd):/SRC \
      usbsas-builder:debian \
      cargo build --release --all
```

## <a name="packages">Debian packages</a>

Packages are built with [cargo-deb](https://github.com/kornelski/cargo-deb):

```shell
$ cargo install cargo-deb
```

Build all the packages with the Makefile (it builds with
`USBSAS_BIN_PATH=/usr/libexec`):

```shell
$ make -C debian/packages
```

or in the Docker container:

```shell
$ docker run -t -u $(id -u):$(id -g) -v $(pwd):/SRC \
      usbsas-builder:debian \
      make -C debian/packages
```

Packages are written in `target/debian`:

| Package | Crate | Content |
|---------|-------|---------|
| `usbsas-server` | `usbsas` | server and its processes, configuration file, systemd service, udev rule, modprobe configuration disabling `usb_storage`, `uas` and the drivers of unneeded USB devices, Wi-Fi and Bluetooth, kernel hardening sysctls |
| `usbsas-kiosk` | `usbsas-client` | graphical client and its systemd service (in the `cage` kiosk compositor) |
| `usbsas-hid` | `usbsas-hid` | user space HID driver, its service, udev rule, modprobe configuration disabling the kernel HID drivers |
| `usbsas-analyzer-server` | `usbsas-analyzer-server` | demo analyzer server and its service, AppArmor rules letting `clamd` read its working directory |
| `usbsas-tools` | `usbsas-tools` | standalone tools |

A single package can also be built with `cargo-deb`, but make sure to set
`USBSAS_BIN_PATH` when building the binaries:

```shell
$ USBSAS_BIN_PATH=/usr/libexec cargo build --release --all
$ cargo-deb --no-build -p usbsas
```

What each package installs is described in the [kiosk
documentation](./kiosk.md#packages).

## <a name="rpackages">Reproducible Debian packages</a>

A specific Docker image and the Makefile must be used to build reproducible
Debian packages.

By default the Docker image installs its Debian packages from the live archive. Release
builds pass `--build-arg REPRODUCIBLE=1`, which installs them from
[snapshot.debian.org](https://snapshot.debian.org) at the date the base image was
built from, so that the build environment can be rebuilt with the same packages:

```shell
$ docker build --build-arg REPRODUCIBLE=1 -t usbsas-builder:debian -f debian/packages/Dockerfile .
```

```shell
$ docker run -t -u $(id -u):$(id -g) -v $(pwd):/SRC \
      usbsas-builder:debian \
      make -C debian/packages
```

Building in this container gives the same result as the official packages,
without installing anything on the host.


## <a name="liveiso">Live ISO</a>

The usbsas live ISO is a live Debian system with the usbsas packages
installed. It boots from a USB drive or a CD-ROM and runs from memory, so the
boot medium can be removed once booted.

**It is only meant to try usbsas, not for production**: it uses the demo
analyzer server and the system isn't hardened.

The demo analyzer server is served over HTTPS (`https://127.0.0.1:8042`) with a
certificate generated at each boot (`usbsas-live-cert.service`), so no private
key is shipped in the ISO. It is signed by a throwaway CA, added to the system
trust store, whose key is deleted once used.

It can be downloaded from the [release
page](https://github.com/cea-sec/usbsas/releases/latest) or
built from the [packages](#packages) in `target/debian`, which must be built
first:

```shell
$ make -C debian/packages
$ sudo apt install live-build
$ make -C debian/live-iso
```

The image is `debian/live-iso/usbsas-X.Y.Z-amd64.hybrid.iso`. `live-build`
needs root privileges (the Makefile uses `sudo`).

`debian/live-iso/Dockerfile` describes a separate build environment with
`live-build` only (the ISO installs the current Debian packages, it isn't
reproducible). It needs a privileged container:

```shell
$ docker build -t usbsas-live-iso:debian -f debian/live-iso/Dockerfile .
$ docker run -t --privileged -v $(pwd):/SRC \
      usbsas-live-iso:debian \
      make SU= -C debian/live-iso
```


Write it to a USB drive (with `dd`) or burn it on a
CD-ROM, then boot from it.

Since it runs from memory, a machine with at least 4 GB of RAM is recommended:
half of it is used for `/tmp`, and each transfer needs about 3 times its size
in `/tmp`.


## <a name="tests">Tests</a>

Format and lint checks run by the continuous integration:

```shell
$ cargo fmt --all --check
$ cargo clippy --all
```

Unit tests:

```shell
$ cargo test --all --exclude usbsas
```

### Integration tests

The integration tests (`usbsas/tests`) run complete sessions: USB to
USB, USB to network, network to USB and USB to command transfers, wipe,
maximum depth... They use the `mock` feature, which replaces real USB devices
with files, and start a local analyzer server, so `clamd` is needed. With
the `integration-tests` feature, the analyzer server writes its own test
database (EICAR signatures only), no ClamAV database is needed.

```shell
$ cargo build --release --all --features mock,integration-tests,usbsas-net/allow-http
$ cargo test --release -p usbsas --features integration-tests
```

### Using files as devices

With the `mock` feature, usbsas lists two fake devices backed by files instead
of the plugged USB devices. This is useful for development, or to read a disk
image dumped from a device:

```shell
$ cargo build --release --all --features mock
$ export USBSAS_MOCK_IN_DEV=/path/to/source_image.img
$ export USBSAS_MOCK_OUT_DEV=/path/to/destination_image.img
$ ./target/release/usbsas -s
```
