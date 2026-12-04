SRC_DIR=../..
PKG_DIR=$(SRC_DIR)/target/debian

export USBSAS_BIN_PATH=/usr/libexec

SRV_VER := $(shell grep -A3 "^\[workspace.package\]" $(SRC_DIR)/Cargo.toml | grep "^version = " | cut -d'"' -f2)-1
ASRV_VER := $(shell grep -A3 "^\[workspace.package\]" $(SRC_DIR)/Cargo.toml | grep "^version = " | cut -d'"' -f2)-1
HID_VER := $(shell grep '^version = ' $(SRC_DIR)/usbsas-hid/Cargo.toml | cut -d'"' -f2)-1
KIOSK_VER := $(shell grep -A3 "^\[workspace.package\]" $(SRC_DIR)/Cargo.toml | grep "^version = " | cut -d'"' -f2)-1
TOOLS_VER := $(shell grep -A3 "^\[workspace.package\]" $(SRC_DIR)/Cargo.toml | grep "^version = " | cut -d'"' -f2)-1

# Timestamp of the files in the packages: the date of the last commit, so that
# two builds of the same commit give the same packages.
SOURCE_DATE_EPOCH ?= $(shell git -c safe.directory='*' log -1 --format=%ct 2>/dev/null)
CARGO_DEB = SOURCE_DATE_EPOCH=$(SOURCE_DATE_EPOCH) cargo-deb --no-build

.PHONY: all check-epoch clean

all: $(PKG_DIR)/usbsas-kiosk_$(KIOSK_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-server_$(SRV_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-analyzer-server_$(ASRV_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-tools_$(TOOLS_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-hid_$(HID_VER)_amd64.deb

$(PKG_DIR)/usbsas-kiosk_$(KIOSK_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=$(SRC_DIR)/usbsas-client/Cargo.toml
	$(CARGO_DEB) --manifest-path=$(SRC_DIR)/usbsas-client/Cargo.toml

$(PKG_DIR)/usbsas-server_$(SRV_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=$(SRC_DIR)/Cargo.toml
	$(CARGO_DEB) --manifest-path=$(SRC_DIR)/usbsas/Cargo.toml

$(PKG_DIR)/usbsas-analyzer-server_$(ASRV_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=$(SRC_DIR)/usbsas-analyzer-server/Cargo.toml
	$(CARGO_DEB) --manifest-path=$(SRC_DIR)/usbsas-analyzer-server/Cargo.toml

$(PKG_DIR)/usbsas-hid_$(HID_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=$(SRC_DIR)/usbsas-hid/Cargo.toml
	$(CARGO_DEB) --manifest-path=$(SRC_DIR)/usbsas-hid/Cargo.toml

$(PKG_DIR)/usbsas-tools_$(TOOLS_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=$(SRC_DIR)/usbsas-tools/Cargo.toml
	$(CARGO_DEB) --manifest-path=$(SRC_DIR)/usbsas-tools/Cargo.toml

check-epoch:
	@test -n "$(SOURCE_DATE_EPOCH)" || \
		{ echo "SOURCE_DATE_EPOCH is empty: no git history, set it in the environment" >&2; exit 1; }

clean:
	rm -f $(PKG_DIR)/usbsas-*.deb
