# usbsas-scsi2files

usbsas process reading files from the source USB device.

It spawns `usbsas-dev2scsi` (the only process accessing the device) and parses
the file system of the selected partition from the sectors it reads, with the
readers of `usbsas-fsrw`: `FAT`, `exFAT`, `NTFS`, `ext4` and `ISO9660`.

This way the code parsing untrusted file systems has no access to the device,
and the code accessing the device doesn't parse file systems.

## Usage

`usbsas-scsi2files` takes no argument, it's spawned by `usbsas`.

## Protocol

`files.proto3`, requester: `usbsas`.

1. `OpenDevice { busnum, devnum }`: unlock dev2scsi with this device. The
   sector size and device size it answers are checked before being forwarded.
2. `Partitions`: list partitions (`ReadSectors` can also be used here to read
   raw sectors, for disk images). Once listed, `Partitions` answers the same
   list again.
3. `OpenPartition { index }`: mount the file system of a partition.
4. `GetAttr`, `ReadDir`, `ReadFile` until `End`.

A failed or unexpected request is answered with an error and the process stays
in the same state, except when the device can't be opened or the file system
can't be mounted: the process then answers errors until `End`. `End` is
forwarded to dev2scsi before exiting, after an error too.

## Tests

`cargo test -p usbsas-scsi2files`: the process runs in a thread, driven over
pipes as usbsas does, with a fake dev2scsi serving `mock_in_dev.img` of the
integration tests (NTFS, FAT and ext4 partitions). The fake dev2scsi can fail
or misbehave (wrong device geometry, wrong read sizes, unreadable partitions).

## Sandbox

seccomp, applied right after spawning dev2scsi: the process can only talk to
its parent and to dev2scsi.
