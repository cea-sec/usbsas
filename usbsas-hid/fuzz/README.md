# usbsas-hid fuzzing

Fuzz target of usbsas-hid, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target   | code |
|----------|------|
| `report` | `usbsas_hid::report`: what `hid-user` does with the report descriptor and the reports of a device |

The input is a few reports followed by a report descriptor, see `src/lib.rs`.

Besides panics, the target checks that fields are inside their report and have
the same value as with a naive decoder, and that only events of a pointer,
declared by the virtual device, are sent.

The access to the device (libusb) and `/dev/uinput` are not covered.

## Run

From this directory:

```sh
cargo test --lib                   # checks of the seeds and of the target
cargo run --example report_corpus  # seeds, in corpus/report/
cargo +nightly fuzz run report -- -max_len=1024 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
