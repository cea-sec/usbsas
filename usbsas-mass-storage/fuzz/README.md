# usbsas-mass-storage fuzzing

Fuzz targets of the USB code, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target        | code |
|---------------|------|
| `scsi`        | `usbsas_mass_storage::MassStorage` and `usbsas_scsi::ScsiUsb` |
| `descriptors` | USB descriptors: libusb (C), rusb and `MassStorage::from_opened_file` |

## `scsi`

The input is the script of an untrusted device: it is initialized, then sectors
are read and written like usbsas-dev2scsi and usbsas-fs2dev do. The device
answers correctly unless the script tells otherwise (data too short or too long,
stalls, USB errors, bad CSW...), see `src/device.rs`.

Besides panics, the target checks that commands sent to the device are valid,
that a successful read returns exactly what the device sent and that a successful
write sent exactly what was asked, see `src/lib.rs`.

libusb is not covered. Delays between polls of a device that isn't ready are disabled when fuzzing (`cfg(fuzzing)`): a slow
initialization isn't detected.

## `descriptors`

The input is the active configuration, then the content of the
`/dev/bus/usb/BBB/DDD` file: the device descriptor and its configurations. libusb
isn't modified: it reads a memfd, and its ioctls are simulated, see
`src/usbfs.rs`.

Everything is read from the descriptors with rusb, then the device is opened like
usbsas-dev2scsi does. The target checks that the interface claimed is a mass
storage. Claiming always fails, transfers are not covered. The code of
`hid-user` choosing an interface isn't called, but uses the same functions.

## Run

From this directory. No seeds are needed for `scsi`, an empty script is a working
device:

```sh
cargo test --lib                        # checks of the simulated devices
cargo run --example descriptors_corpus  # seeds, in corpus/descriptors/
cargo +nightly fuzz run scsi -- -max_len=1024 -timeout=10 -rss_limit_mb=2048
ASAN_OPTIONS=detect_leaks=0 CC=clang CFLAGS="-fsanitize=fuzzer-no-link,address" \
    cargo +nightly fuzz run descriptors -- -max_len=1024 -timeout=10 -rss_limit_mb=2048
```

`detect_leaks=0`: libusb leaks a few bytes on some invalid interfaces, and usbsas
only opens a device once per process.

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
