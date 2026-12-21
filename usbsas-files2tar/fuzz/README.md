# usbsas-files2tar fuzzing

Fuzz target of the session tar, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target | code |
|--------|------|
| `tar`  | `usbsas_files2tar::tarwriter` and `usbsas_tar2files::reader`: files of a device written in the session tar, then read back |

The input is a list of files (path, type, timestamp, size), see `src/lib.rs`.

Besides panics, the target checks that the files read are the ones written, that
nothing is written outside `data/` but the report, and that refused and aborted
files leave nothing in the archive.

Archives not written by usbsas (network source), the processes and their
protocol are not covered.

## Run

From this directory:

```sh
cargo test --lib  # checks of the target
cargo +nightly fuzz run tar -- -max_len=2048 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
