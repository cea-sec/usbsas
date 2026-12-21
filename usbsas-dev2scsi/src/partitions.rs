//! Partition table parsing and file system detection. The device is untrusted.

use crate::{Error, Result, check_read};
use byteorder::{ByteOrder, LittleEndian};
use log::warn;
use positioned_io2::ReadAt;
use std::{io, str};
use usbsas_proto::common::PartitionInfo;

// Max we need to read for ext4 check (other fs need less)
/// Bytes to read at the start of a partition to detect its file system
const MAX_LEN_PART_HEADER: u64 = 0x488;
/// Offset of the ISO9660 volume descriptors in a partition
const ISO_DESCRIPTORS_OFFSET: u64 = 0x8000;
/// Bytes to read from `ISO_DESCRIPTORS_OFFSET` to detect an ISO9660 image
/// ('CD001' in the first or second descriptor)
const LEN_ISO_HEADER: u64 = 0x806;
/// Max bytes bootsector may read at once (the GPT entries table is 16KiB
/// usually, its size comes from the device)
pub(crate) const MAX_PARTITION_TABLE_READ: u64 = 1024 * 1024;
/// Sector size bootsector assumes for MBR entries
const MBR_SECTOR_SIZE: u64 = 512;

/// Read `count` sectors at sector `offset`, see [`check_read`].
fn read_sectors(
    dev: &impl ReadAt,
    block_size: u64,
    dev_size: u64,
    offset: u64,
    count: u64,
) -> Result<Vec<u8>> {
    check_read(offset, count, block_size, dev_size)?;
    let mut data = vec![0; (count * block_size) as usize];
    dev.read_exact_at(offset * block_size, &mut data)?;
    Ok(data)
}

/// `ReadAt` for bootsector: the device only reads whole sectors, but
/// bootsector reads 512 bytes for the MBR (less than a sector on devices with
/// larger ones) and the GPT table may not be a multiple of the sector size.
pub(crate) struct SectorReader<'a, D> {
    pub(crate) dev: &'a D,
    pub(crate) block_size: u64,
}

impl<D: ReadAt> ReadAt for SectorReader<'_, D> {
    fn read_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<usize> {
        self.read_exact_at(pos, buf)?;
        Ok(buf.len())
    }

    fn read_exact_at(&self, pos: u64, buf: &mut [u8]) -> io::Result<()> {
        if buf.len() as u64 > MAX_PARTITION_TABLE_READ {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "partition table too large",
            ));
        }
        let skip = pos % self.block_size;
        let len = (skip + buf.len() as u64).div_ceil(self.block_size) * self.block_size;
        let mut data = vec![0; len as usize];
        self.dev.read_exact_at(pos - skip, &mut data)?;
        buf.copy_from_slice(&data[skip as usize..skip as usize + buf.len()]);
        Ok(())
    }
}

/// MBR partition type, `0` if unsupported.
fn mbr_ptype(type_code: u8) -> u32 {
    match type_code {
        0x1 | // FAT12
        0x4 | // FAT16 <32M
        0x6 | // FAT16
        0x7 | // NTFS / EXFAT
        0xb | // W95 FAT32
        0xc | // W95 FAT32 (LBA)
        0xe | // W95 FAT16 (LBA)
        0xf | // W95 Ext'd (LBA)
        0x83  // Linux
            => u32::from(type_code),
        _ => {
            warn!("Unsupported partition type: {type_code}");
            0
        }
    }
}

/// Detect the file system of `part` from `data`, its first
/// `MAX_LEN_PART_HEADER` bytes, and read its label.
fn detect_fs(part: &mut PartitionInfo, data: &[u8]) {
    // FAT12 / FAT16
    if let Ok("FAT") = str::from_utf8(&data[0x36..0x39]) {
        part.type_str = "FAT".into();
        if let Ok(name) = str::from_utf8(&data[0x2B..0x36]) {
            part.name_str = name.into();
        };
        if part.ptype == 0 {
            part.ptype = 0x6;
        }
    }
    // FAT32
    else if let Ok("FAT") = str::from_utf8(&data[0x52..0x55]) {
        part.type_str = "FAT".into();
        if let Ok(name) = str::from_utf8(&data[0x47..0x52]) {
            part.name_str = name.into();
        };
        if part.ptype == 0 {
            part.ptype = 0xb;
        }
    }
    // EXFAT
    else if let Ok("EXF") = str::from_utf8(&data[0x3..0x6]) {
        part.type_str = "EXFAT".into();
        if part.ptype == 0 {
            part.ptype = 0x7;
        }
    }
    // NTFS
    else if let Ok("NTFS") = str::from_utf8(&data[0x3..0x7]) {
        part.type_str = "NTFS".into();
        // Reading NTFS volume name requires to parse the fs, we're not
        // doing this here.
        if part.ptype == 0 {
            part.ptype = 0x7;
        }
    }
    // Linux/Ext
    else if let [0x53, 0xEF] = data[0x438..0x43A] {
        // ext4 check (as the unix 'file' cmd does)
        if LittleEndian::read_u32(&data[0x460..0x464]) > 63 {
            part.type_str = "Linux/Ext".into();
            // Ext4 Volume Label
            if let Ok(name) = str::from_utf8(&data[1024 + 0x78..1024 + 0x88]) {
                part.name_str = name.into();
            };
            if part.ptype == 0 {
                part.ptype = 0x83;
            }
        }
        // ext2 & 3 not supported
        else {
            part.ptype = 0;
        }
    }
}

/// Partitions of the partition table (MBR or GPT), empty if there is no
/// (valid) table.
fn partition_table(dev: &impl ReadAt, block_size: u64) -> Result<Vec<PartitionInfo>> {
    let options = bootsector::Options {
        sector_size: bootsector::SectorSize::Known(u16::try_from(block_size)?),
        ..Default::default()
    };
    let reader = SectorReader { dev, block_size };

    let bootsec_parts = match bootsector::list_partitions(reader, &options) {
        Ok(parts) => parts,
        Err(err) => {
            warn!("error listing partitions (maybe no mbr ?): {err}");
            return Ok(vec![]);
        }
    };

    let mut partitions = vec![];
    for part in bootsec_parts.iter() {
        let (first_byte, len, ptype, name_str) = match &part.attributes {
            bootsector::Attributes::GPT { name, .. } => {
                (part.first_byte, part.len, 0, name.clone())
            }
            // bootsector assumes 512 bytes sectors for MBR entries, they
            // are in sectors of the device
            bootsector::Attributes::MBR { type_code, .. } => (
                part.first_byte / MBR_SECTOR_SIZE * block_size,
                part.len / MBR_SECTOR_SIZE * block_size,
                mbr_ptype(*type_code),
                "Unknown".into(),
            ),
        };
        if first_byte % block_size != 0 {
            return Err(Error::Partition("part start % block_size != 0".to_string()));
        }
        if len % block_size != 0 {
            return Err(Error::Partition("part len % block_size != 0".to_string()));
        }
        partitions.push(PartitionInfo {
            ptype,
            start: first_byte / block_size,
            size: len,
            name_str,
            type_str: "Unknown".into(),
        });
    }
    Ok(partitions)
}

/// Whether the partition starting at sector `start` is an ISO9660 image.
fn is_iso9660(dev: &impl ReadAt, block_size: u64, dev_size: u64, start: u64) -> bool {
    let Some(pos) = start
        .checked_mul(block_size)
        .and_then(|pos| pos.checked_add(ISO_DESCRIPTORS_OFFSET))
    else {
        return false;
    };
    let skip = pos % block_size;
    let count = (skip + LEN_ISO_HEADER).div_ceil(block_size);
    let data = match read_sectors(dev, block_size, dev_size, pos / block_size, count) {
        Ok(data) => data,
        Err(err) => {
            warn!("couldn't read iso9660 header: {err}");
            return false;
        }
    };
    let data = &data[skip as usize..];
    const ISO_MAGIC: &[u8] = b"CD001";
    ISO_MAGIC == &data[0x1..0x6] || ISO_MAGIC == &data[0x801..0x806]
}

/// List partitions (MBR or GPT) and detect their file system and label. A
/// device without partition table is a single partition. Returns an error
/// if no supported file system is found.
///
/// `dev` is a device of `dev_size` bytes that only reads whole sectors of
/// `block_size` bytes.
pub fn list(dev: &impl ReadAt, block_size: u32, dev_size: u64) -> Result<Vec<PartitionInfo>> {
    let block_size = u64::from(block_size);
    let mut partitions = partition_table(dev, block_size)?;

    // If bootsector didn't return any partition, a filesystem may be written directly on the
    // device without partition table, try to find it below
    if partitions.is_empty() {
        partitions.push(PartitionInfo {
            ptype: 0,
            start: 0,
            size: dev_size,
            name_str: "Unknown".into(),
            type_str: "Unknown".into(),
        });
    }

    // Try to find name and also fs type if no bootsector was found
    let sectors_to_read = MAX_LEN_PART_HEADER.div_ceil(block_size);
    for part in partitions.iter_mut() {
        // A partition that can't be read (e.g. beyond the end of the
        // device) is listed with an unknown file system
        match read_sectors(dev, block_size, dev_size, part.start, sectors_to_read) {
            Ok(data) => detect_fs(part, &data),
            Err(err) => warn!("couldn't read partition at sector {}: {err}", part.start),
        }
        // Trim 0 and leading / trailing whitespaces
        part.name_str = part.name_str.trim_end_matches(char::from(0)).trim().into();
        if part.name_str.is_empty() {
            part.name_str = "Unknown".into();
        }
    }

    // If we didn't find anything supported, last try with ISO9660 which requires different
    // sectors to read
    if partitions.len() == 1 && partitions[0].ptype == 0 {
        if is_iso9660(dev, block_size, dev_size, partitions[0].start) {
            partitions[0].type_str = "ISO9660".into();
            // use this ptype since there isn't any for iso and we
            // should never support this one
            partitions[0].ptype = 0xFF;
        } else {
            return Err(Error::Partition(
                "No supported filesystem found".to_string(),
            ));
        }
    }

    Ok(partitions)
}
