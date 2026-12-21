# usbsas-dev2scsi fuzzing

Fuzz target of usbsas-dev2scsi, with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer).

| target       | code |
|--------------|------|
| `partitions` | `partitions::list`: MBR and GPT (bootsector), file system detection |

The input is the start of a disk image. Its partitions are listed with each
sector size, on a device of the size of the image and on the largest possible
one (full of zeros after the image).

Besides panics, the target checks that partitions returned are in the partition
table and that file systems detected are on the device, see `src/lib.rs`. After
most mutations, the checksums of the GPT are updated, or it would be rejected
(see `src/gpt.rs`).

SCSI commands are fuzzed in `usbsas-mass-storage/fuzz`, and file systems in
`usbsas-fsrw/fuzz`.

## Run

From this directory:

```sh
cargo test --lib                       # checks of the seeds and of the target
cargo run --example partitions_corpus  # seeds, in corpus/partitions/
cargo +nightly fuzz run partitions -- -max_len=40960 -timeout=10 -rss_limit_mb=2048
```

See `usbsas-fsrw/fuzz/README.md` for the setup, and if ASan aborts with "Shadow
memory range interleaves with an existing memory mapping".
