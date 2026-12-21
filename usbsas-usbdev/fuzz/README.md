# usbsas-usbdev fuzzing

Fuzz target of usbsas-usbdev, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target  | code |
|---------|------|
| `props` | `usbsas_usbdev::device`: a device from its udev properties (ports, identifiers, strings of the device) |

The input is the properties, a `NAME=value` per line, see `src/lib.rs`.

Besides panics, the target checks that strings encoded like udev does are decoded
to the ones of the device, that devices are refused on other ports than the ones
of `usb_port_accesses`, and that optical disk readers are never destinations.

udev itself, the kernel, and libudev are not covered.

## Run

From this directory, with the headers of libudev installed:

```sh
cargo test --lib                  # checks of the seeds and of the target
cargo run --example props_corpus  # seeds, in corpus/props/
cargo +nightly fuzz run props -- -max_len=1024 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
