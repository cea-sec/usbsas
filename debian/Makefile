ISO_VER=$(shell grep '^ISO_VER=' live-iso/Makefile | head -1 | cut -d= -f2)

PKG_DIR=../target/debian

export USBSAS_ISO_VER=$(ISO_VER)
export USBSAS_BIN_PATH=/usr/libexec

SRV_VER := $(shell grep '^version = ' ../usbsas/Cargo.toml | cut -d'"' -f2)-1
ASRV_VER := $(shell grep '^version = ' ../usbsas-analyzer-server/Cargo.toml | cut -d'"' -f2)-1
HID_VER := $(shell grep '^version = ' ../usbsas-hid/Cargo.toml | cut -d'"' -f2)-1
KIOSK_VER := $(shell grep '^version = ' ../usbsas-client/Cargo.toml | cut -d'"' -f2)-1
TOOLS_VER := $(shell grep '^version = ' ../usbsas-tools/Cargo.toml | cut -d'"' -f2)-1

# Timestamp of the files in the packages: the date of the last commit, so that
# two builds of the same commit give the same packages.
SOURCE_DATE_EPOCH ?= $(shell git -c safe.directory='*' log -1 --format=%ct 2>/dev/null)
CARGO_DEB = SOURCE_DATE_EPOCH=$(SOURCE_DATE_EPOCH) cargo-deb --no-build

.PHONY: all pkgs check-epoch clean distclean

all: live-iso/usbsas-$(ISO_VER)-amd64.hybrid.iso

pkgs: $(PKG_DIR)/usbsas-kiosk_$(KIOSK_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-server_$(SRV_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-analyzer-server_$(ASRV_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-tools_$(TOOLS_VER)_amd64.deb \
	$(PKG_DIR)/usbsas-hid_$(HID_VER)_amd64.deb

$(PKG_DIR)/usbsas-kiosk_$(KIOSK_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=../usbsas-client/Cargo.toml
	$(CARGO_DEB) --manifest-path=../usbsas-client/Cargo.toml

$(PKG_DIR)/usbsas-server_$(SRV_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=../Cargo.toml
	$(CARGO_DEB) --manifest-path=../usbsas/Cargo.toml

$(PKG_DIR)/usbsas-analyzer-server_$(ASRV_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=../usbsas-analyzer-server/Cargo.toml
	$(CARGO_DEB) --manifest-path=../usbsas-analyzer-server/Cargo.toml

$(PKG_DIR)/usbsas-hid_$(HID_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=../usbsas-hid/Cargo.toml
	$(CARGO_DEB) --manifest-path=../usbsas-hid/Cargo.toml

$(PKG_DIR)/usbsas-tools_$(TOOLS_VER)_amd64.deb: | check-epoch
	cargo build --release --locked --manifest-path=../usbsas-tools/Cargo.toml
	$(CARGO_DEB) --manifest-path=../usbsas-tools/Cargo.toml

check-epoch:
	@test -n "$(SOURCE_DATE_EPOCH)" || \
		{ echo "SOURCE_DATE_EPOCH is empty: no git history, set it in the environment" >&2; exit 1; }

live-iso/usbsas-$(ISO_VER)-amd64.hybrid.iso: pkgs
	make -C live-iso

clean:
	make -C live-iso clean

distclean: clean
	make -C live-iso distclean
	cargo clean --manifest-path=../Cargo.toml
