# usbsas-files2tar fuzzing

Fuzz targets of the session tar, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target       | code |
|--------------|------|
| `tar`        | `usbsas_files2tar::tarwriter` and `usbsas_tar2files::reader`: files of a device written in the session tar, then read back |
| `tar_reader` | `usbsas_tar2files::reader`: archive not written by usbsas (network source) |

## `tar`

The input is a list of files (path, type, timestamp, size), see `src/lib.rs`.

Besides panics, the target checks that the files read are the ones written, that
nothing is written outside `data/` but the report, and that refused and aborted
files leave nothing in the archive.

## `tar_reader`

The input is a tar. Some mutations are done on the fields of a header, and the
checksums are fixed after most of them, see `src/reader.rs`.

Besides panics, the target checks that the files exposed (paths, types, sizes and
contents) are the ones in `data/` according to the tar crate.

The processes and their protocol are not covered by these targets.

## Run

From this directory:

```sh
cargo test --lib                       # checks of the seeds and of the targets
cargo +nightly fuzz run tar -- -max_len=2048 -timeout=10 -rss_limit_mb=2048

cargo run --example tar_reader_corpus  # seeds, in corpus/tar_reader/
cargo +nightly fuzz run tar_reader -- -max_len=8192 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
