# usbsas-mass-storage fuzzing

Fuzz target of the SCSI over USB code, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target | code |
|--------|------|
| `scsi` | `usbsas_mass_storage::MassStorage` and `usbsas_scsi::ScsiUsb` |

The input is the script of an untrusted device: it is initialized, then sectors
are read and written like usbsas-dev2scsi and usbsas-fs2dev do. The device
answers correctly unless the script tells otherwise (data too short or too long,
stalls, USB errors, bad CSW...), see `src/device.rs`.

Besides panics, the target checks that commands sent to the device are valid,
that a successful read returns exactly what the device sent and that a successful
write sent exactly what was asked, see `src/lib.rs`.

libusb and the parsing of USB descriptors are not covered. Delays between polls
of a device that isn't ready are disabled when fuzzing (`cfg(fuzzing)`): a slow
initialization isn't detected.

## Run

From this directory. No seeds are needed, an empty script is a working device:

```sh
cargo test --lib           # checks of the simulated device
cargo +nightly fuzz run scsi -- -max_len=1024 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
