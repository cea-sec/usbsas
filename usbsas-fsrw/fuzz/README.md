# usbsas-fsrw fuzzing

Fuzz targets of usbsas-fsrw, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

Reader targets mount the input as a file system and walk it like usbsas does:
list every directory, stat every entry, read every regular file (see
`src/lib.rs`).

Writer targets create a new file system, then directories and files like
usbsas-files2fs does, from names, timestamps and contents chosen by the
fuzzer (they come from the source device). The result is read back and must
contain exactly what was successfully written.

| target       | kind   | code |
|--------------|--------|------|
| `ext4`       | reader | `ext4fs::Ext4` (ext4-view) |
| `fat`        | reader | `fat::FatReader` (fatfs, Rust) |
| `fat_writer` | writer | `fat::FatWriter` (fatfs), checked with `fat::FatReader` and a small fsck |
| `fatfs`      | reader | `ff::ExFatFsReader` (FatFs, C) |
| `iso9660`    | reader | `iso9660::Iso9660` (hadris-iso) |
| `ntfs`       | reader | `ntfs::NTFS` (ntfs) |
| `ntfs3g`     | writer | `ntfs::NTFS3G` (ntfs-3g, C), checked with `ntfs::NTFS` |

Besides single directories and files, `ntfs3g` creates names differing only by
case (non-ASCII and outside the BMP included), thousands of entries in a
directory (index B+tree splits) and fragmented files on nearly full volumes
(see `src/ntfs3g.rs`).

`fat_writer` runs the same operations on FAT12, FAT16 and FAT32 volumes. As the
reader uses fatfs too, the structure of the file system is also checked without
it (see `src/fat_writer.rs`).

`fatfs` is ChaN's FatFs C library (the `ff` crate).
It reads exFAT, but also FAT volumes. After each mutation, the name hashes and
checksums of exFAT directory entries are updated, or FatFs would reject most
inputs (see `src/fatfs.rs`).

The seeds of `iso9660` are plain ISO9660, Joliet, Rock Ridge and ISO 9660:1999
images, and one with a file of several extents.

## Tests

The writer targets have tests checking that their operations do what they
claim (e.g. that the fragmented file really is), and that the read-back check
notices a mistake:

```sh
cargo test --lib
```

## Setup

```sh
rustup toolchain install nightly
cargo install cargo-fuzz
./gen_corpus.sh            # seed corpus in corpus/<target>/, needs e2fsprogs,
                           # xorriso and python3
```

The smallest NTFS volume is over 1 MiB: the seeds of `ntfs` are written with
ntfs-3g, then the clusters the reader doesn't need are removed (see
`examples/ntfs_corpus.rs`). Likewise the seeds of `fat` (FAT12, FAT16 and FAT32)
are written with fatfs, then the unused end of the FAT and of the volume is
removed (see `examples/fat_corpus.rs`). FatFs wants the whole FAT, at least
256 KiB for FAT32: `fatfs` only has FAT12 and FAT16 seeds, and exFAT ones written
by hand, with each sector size (see `examples/exfat_corpus.rs`).

## Run

From this directory (or from `usbsas-fsrw` with `--fuzz-dir fuzz`):

```sh
cargo +nightly fuzz run ext4 -- -max_len=98304 -timeout=10 -rss_limit_mb=2048
cargo +nightly fuzz run fat -- -max_len=32768 -timeout=10 -rss_limit_mb=2048
cargo +nightly fuzz run fat_writer -- -max_len=8192 -len_control=0 -timeout=10 -rss_limit_mb=2048
CFLAGS="-fsanitize=fuzzer-no-link,address" \
    cargo +nightly fuzz run fatfs -- -max_len=49152 -timeout=10 -rss_limit_mb=2048 -close_fd_mask=2
cargo +nightly fuzz run iso9660 -- -max_len=98304 -timeout=10 -rss_limit_mb=2048
cargo +nightly fuzz run ntfs -- -max_len=98304 -timeout=10 -rss_limit_mb=2048
CFLAGS="-fsanitize=fuzzer-no-link,address" \
    cargo +nightly fuzz run ntfs3g -- -max_len=8192 -len_control=0 -rss_limit_mb=2048
```

`cargo fuzz` only instruments Rust code: set `CFLAGS` as above for targets
whose code is in C (ntfs-3g, FatFs), or libFuzzer gets no coverage from it and ASan
doesn't check it. clang and rustc must use the same LLVM major version.

`-close_fd_mask=2` hides the errors `ff` prints for each read past the end of
the image, and panic messages too: run the artifact without it to see them.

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
