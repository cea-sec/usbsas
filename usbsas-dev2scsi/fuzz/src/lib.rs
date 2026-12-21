//! Fuzz target of the partition table parsing and file system detection of
//! usbsas-dev2scsi.
//!
//! Besides panics, it checks that partitions returned are in the partition
//! table, and that file systems detected are on the device.

pub mod gpt;
pub mod seeds;

use positioned_io2::ReadAt;
use std::io;
use usbsas_dev2scsi::partitions;
use usbsas_proto::common::PartitionInfo;

/// Sector sizes of mass storage devices.
pub const BLOCK_SIZES: [u32; 4] = [512, 1024, 2048, 4096];

/// Most bytes read at once: the largest GPT table, and the end of its sector.
const MAX_READ: usize = 1024 * 1024 + 4096;

/// Little endian integer of at most 8 bytes.
fn le(bytes: &[u8]) -> u64 {
    bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b))
}

/// Device holding an image, followed by zeros up to `size`. Like
/// `MassStorage`, it only reads whole sectors.
struct Device<'a> {
    image: &'a [u8],
    size: u64,
    block_size: u64,
}

impl Device<'_> {
    /// `len` bytes at `pos`, zeros after the image.
    fn get(&self, pos: u64, len: usize) -> Vec<u8> {
        let start = usize::try_from(pos).map_or(self.image.len(), |pos| pos.min(self.image.len()));
        let end = start.saturating_add(len).min(self.image.len());
        let mut data = self.image[start..end].to_vec();
        data.resize(len, 0);
        data
    }
}

impl ReadAt for Device<'_> {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_exact_at(pos, buf)?;
        Ok(buf.len())
    }

    fn read_exact_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        assert!(pos.is_multiple_of(self.block_size), "unaligned position");
        assert!((buf.len() as u64).is_multiple_of(self.block_size), "size");
        assert!(buf.len() <= MAX_READ, "large read");
        if pos
            .checked_add(buf.len() as u64)
            .is_none_or(|end| end > self.size)
        {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        buf.copy_from_slice(&self.get(pos, buf.len()));
        Ok(())
    }
}

/// List the partitions of an image with each sector size, on a device of its
/// size and on the largest one. Returns what was found.
pub fn run(image: &[u8]) -> Vec<Vec<PartitionInfo>> {
    let mut found = vec![];
    for block_size in BLOCK_SIZES {
        let bs = u64::from(block_size);
        // The size of a device with 2^64 sectors is u64::MAX, see
        // `usbsas_scsi::Capacity`
        for size in [image.len() as u64 / bs * bs, u64::MAX] {
            let dev = Device {
                image,
                size,
                block_size: bs,
            };
            if let Ok(partitions) = partitions::list(&dev, block_size, size) {
                check(&dev, &partitions);
                found.push(partitions);
            }
        }
    }
    found
}

fn check(dev: &Device, partitions: &[PartitionInfo]) {
    assert!(!partitions.is_empty());
    let table = table(dev);
    for part in partitions {
        assert!(
            table.contains(&(part.start, part.size)) || (part.start, part.size) == (0, dev.size),
            "not in the partition table: {part:?}"
        );
        assert!(!part.name_str.is_empty());
        assert_eq!(part.name_str, part.name_str.trim());

        let magics: &[(u64, &[u8])] = match part.type_str.as_str() {
            "FAT" => &[(0x36, b"FAT"), (0x52, b"FAT")],
            "EXFAT" => &[(3, b"EXF")],
            "NTFS" => &[(3, b"NTFS")],
            "Linux/Ext" => &[(0x438, &[0x53, 0xef])],
            "ISO9660" => &[(0x8001, b"CD001"), (0x8801, b"CD001")],
            "Unknown" => continue,
            fs => panic!("unknown file system {fs}"),
        };
        assert_ne!(part.ptype, 0, "supported file system without type");
        let start = part.start.checked_mul(dev.block_size).unwrap();
        assert!(
            magics.iter().any(|(offset, magic)| {
                let pos = start.checked_add(*offset).unwrap();
                pos < dev.size && dev.get(pos, magic.len()) == *magic
            }),
            "no such file system: {part:?}"
        );
    }
}

/// First sector and size in bytes of everything looking like an entry of the
/// MBR or of the GPT, valid or not.
fn table(dev: &Device) -> Vec<(u64, u64)> {
    let bs = dev.block_size;
    let mut entries: Vec<_> = dev
        .get(446, 64)
        .chunks(16)
        .map(|entry| (le(&entry[8..12]), le(&entry[12..16]) * bs))
        .collect();

    let header = dev.get(bs, 512);
    if header.starts_with(b"EFI PART") {
        let count = le(&header[0x50..0x54]) as usize;
        let size = le(&header[0x54..0x58]) as usize;
        if size >= 0x30 && count.saturating_mul(size) <= MAX_READ {
            entries.extend(
                dev.get(2 * bs, count * size)
                    .chunks(size)
                    .filter_map(|entry| {
                        let first = le(&entry[0x20..0x28]);
                        let last = le(&entry[0x28..0x30]);
                        let sectors = last.checked_sub(first)?.checked_add(1)?;
                        Some((first, sectors.checked_mul(bs)?))
                    }),
            );
        }
    }
    entries
}

#[cfg(test)]
mod tests {
    use super::*;
    use seeds::{FILESYSTEMS, GPT_FIRST, GPT_FULL};

    fn list(image: &[u8], block_size: u32, size: u64) -> Vec<PartitionInfo> {
        let dev = Device {
            image,
            size,
            block_size: block_size.into(),
        };
        partitions::list(&dev, block_size, size).unwrap()
    }

    #[test]
    fn whole_device_seeds() {
        for (name, fs, write_fs) in FILESYSTEMS {
            let found = run(&seeds::whole_device(write_fs));
            assert_eq!(found.len(), 8, "{name}");
            assert!(found.iter().flatten().all(|p| p.type_str == fs), "{name}");
        }
    }

    #[test]
    fn mbr_seeds() {
        for block_size in BLOCK_SIZES {
            let image = seeds::mbr_partitions(block_size as usize);
            run(&image);
            let parts = list(&image, block_size, image.len() as u64);
            let types: Vec<_> = parts.iter().map(|p| p.type_str.as_str()).collect();
            assert_eq!(types, ["FAT", "FAT", "NTFS", "Linux/Ext"], "{block_size}");
        }
    }

    #[test]
    fn gpt_seeds() {
        for block_size in BLOCK_SIZES {
            for (name, fs, write_fs) in FILESYSTEMS {
                // Only tried if there is a single partition
                let fs = if name == "iso9660" { "Unknown" } else { fs };
                let image = seeds::gpt_partitions(block_size as usize, write_fs);
                run(&image);
                let parts = list(&image, block_size, u64::MAX);
                assert_eq!(parts.len(), 2);
                assert_eq!(parts[0].start, GPT_FIRST);
                assert_eq!(parts[0].type_str, fs, "{block_size} {name}");
                assert_eq!(parts[1].start, (1 << 40) - 100);
                assert_eq!(parts[1].name_str, "name");
            }
        }
    }

    #[test]
    fn gpt_full_seed() {
        let image = seeds::gpt_full();
        run(&image);
        // The partitions are in the image: the size of the device is its own
        let parts = list(&image, 512, image.len() as u64);
        assert_eq!(parts.len(), GPT_FULL);
        for (i, part) in parts.iter().enumerate() {
            assert_eq!(part.type_str, FILESYSTEMS[i % 5].1, "{i}");
        }
    }

    #[test]
    fn checksums_updated() {
        let mut image = seeds::gpt_partitions(512, FILESYSTEMS[0].2);
        // Name of the second partition
        image[1024 + 128 + 0x38] = b'N';
        let is_gpt = |image: &[u8]| list(image, 512, u64::MAX).len() == 2;
        assert!(
            partitions::list(
                &Device {
                    image: &image,
                    size: u64::MAX,
                    block_size: 512
                },
                512,
                u64::MAX
            )
            .is_err()
        );
        gpt::update_checksums(&mut image);
        assert!(is_gpt(&image));
    }

    #[test]
    #[should_panic(expected = "not in the partition table")]
    fn wrong_start_is_noticed() {
        let image = seeds::mbr_partitions(512);
        let dev = Device {
            image: &image,
            size: image.len() as u64,
            block_size: 512,
        };
        let mut parts = list(&image, 512, dev.size);
        parts[1].start += 1;
        check(&dev, &parts);
    }

    #[test]
    #[should_panic(expected = "no such file system")]
    fn wrong_file_system_is_noticed() {
        let image = seeds::mbr_partitions(512);
        let dev = Device {
            image: &image,
            size: image.len() as u64,
            block_size: 512,
        };
        let mut parts = list(&image, 512, dev.size);
        parts[1].type_str = "NTFS".into();
        check(&dev, &parts);
    }
}
