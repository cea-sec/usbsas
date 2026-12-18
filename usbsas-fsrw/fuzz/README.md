# usbsas-fsrw fuzzing

Fuzz targets of the file system readers, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer). Each
target mounts the input as a file system and walks it like usbsas does: list
every directory, stat every entry, read every regular file (see `src/lib.rs`).

| target | reader |
|--------|--------|
| `ext4` | `ext4fs::Ext4` (ext4-view) |

## Setup

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
./gen_corpus.sh            # seed corpus in corpus/<target>/, needs e2fsprogs
```

## Run

From this directory (or from `usbsas-fsrw` with `--fuzz-dir fuzz`):

```sh
cargo +nightly fuzz run ext4 -- -max_len=98304 -timeout=10 -rss_limit_mb=2048
```

If ASan aborts with "Shadow memory range interleaves with an existing memory
mapping" (e.g. linux-hardened loads PIE executables at 4 GiB, inside ASan's
shadow), build a non-PIE executable:

```sh
RUSTFLAGS="-C relocation-model=static" cargo +nightly fuzz run ext4 -- ...
```

Crashes, timeouts and OOMs are saved in `artifacts/<target>/`. Timeouts and
OOMs count: a device that hangs or exhausts usbsas is a denial of service.
Reproduce one with:

```sh
cargo +nightly fuzz run ext4 artifacts/ext4/crash-...
```

Minimize the corpus after long runs with `cargo +nightly fuzz cmin ext4`.
