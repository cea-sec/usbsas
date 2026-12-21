//! Generate the exFAT seeds of the `fatfs` target in the directory given as
//! argument (see `gen_corpus.sh`).
//!
//! FatFs doesn't create volumes under 2 MiB, with clusters of 4 KiB: these ones
//! are written by hand, with clusters of one sector. The volume is larger than
//! the image, which ends after the last used cluster. There is no up-case table,
//! FatFs has its own.
//!
//! There are seeds with each sector size of mass storage devices. Volumes with
//! sectors larger than 512 bytes have fewer files, to keep the image small.

use std::{io::Cursor, path::Path};
use usbsas_fsrw::{FSRead, ff::ExFatFsReader};
use usbsas_fsrw_fuzz::fatfs::{SECTOR_SIZES, update_entry_set};
use usbsas_proto::common::FileType;

/// The least FatFs mounts
const CLUSTERS: u32 = 256;
const FAT_SECTOR: u32 = 1;
const BITMAP_CLUSTER: u32 = 2;
const END_OF_CHAIN: u32 = 0xffff_ffff;
/// 2023-11-14 22:13:20, as FAT date and time
const TIMESTAMP: u32 = 0x576e_b1aa;
const UNIX_TIMESTAMP: i64 = 1_700_000_000;

/// How the clusters of files and directories are allocated
#[derive(Clone, Copy, PartialEq)]
enum Layout {
    /// Contiguous, the FAT is not used
    Contiguous,
    /// A free cluster after each one, chained in the FAT
    Fragmented,
}

enum Node {
    File(Vec<u8>),
    Dir(Vec<(String, Node)>),
}

/// Path, type, size and content
type File = (String, FileType, u64, Vec<u8>);

struct Volume {
    sector_size: usize,
    layout: Layout,
    fat: Vec<u32>,
    data: Vec<u8>,
}

impl Volume {
    /// Store `content`, returns its first cluster
    fn store(&mut self, content: &[u8], layout: Layout) -> u32 {
        let mut first = 0;
        for chunk in content.chunks(self.sector_size) {
            let cluster = self.fat.len() as u32;
            if first == 0 {
                first = cluster;
            } else if layout == Layout::Fragmented {
                *self.fat.iter_mut().rfind(|c| **c != 0).unwrap() = cluster;
            }
            self.data.extend(chunk);
            self.data.resize((self.fat.len() - 1) * self.sector_size, 0);
            if layout == Layout::Fragmented {
                self.fat.extend([END_OF_CHAIN, 0]);
                self.data.resize(self.data.len() + self.sector_size, 0);
            } else {
                self.fat.push(0);
            }
        }
        first
    }

    /// Store the content of a directory, returns its entries
    fn entries(&mut self, nodes: &[(String, Node)]) -> Vec<u8> {
        let mut entries = Vec::new();
        for (name, node) in nodes {
            let (attributes, content) = match node {
                Node::File(content) => (0x20u16, content.clone()),
                Node::Dir(children) => {
                    let mut content = self.entries(children);
                    let len = content.len().max(1).next_multiple_of(self.sector_size);
                    content.resize(len, 0);
                    (0x10, content)
                }
            };
            let cluster = self.store(&content, self.layout);
            entries.extend(self.entry_set(name, attributes, cluster, content.len() as u64));
        }
        entries
    }

    fn entry_set(&self, name: &str, attributes: u16, cluster: u32, size: u64) -> Vec<u8> {
        let name: Vec<u16> = name.encode_utf16().collect();
        let name_entries = name.len().div_ceil(15);
        let mut set = vec![0; (2 + name_entries) * 32];
        set[0] = 0x85;
        set[1] = 1 + name_entries as u8;
        set[4..6].copy_from_slice(&attributes.to_le_bytes());
        for off in [8, 12, 16] {
            set[off..off + 4].copy_from_slice(&TIMESTAMP.to_le_bytes());
        }
        set[32] = 0xc0;
        // Allocation possible, and NoFatChain
        set[33] = match (cluster, self.layout) {
            (1.., Layout::Contiguous) => 3,
            _ => 1,
        };
        set[35] = name.len() as u8;
        set[40..48].copy_from_slice(&size.to_le_bytes());
        set[52..56].copy_from_slice(&cluster.to_le_bytes());
        set[56..64].copy_from_slice(&size.to_le_bytes());
        for (entry, chars) in set[64..].chunks_mut(32).zip(name.chunks(15)) {
            entry[0] = 0xc1;
            for (dst, c) in entry[2..].chunks_mut(2).zip(chars) {
                dst.copy_from_slice(&c.to_le_bytes());
            }
        }
        update_entry_set(&mut set);
        set
    }
}

fn build(root: &[(String, Node)], layout: Layout, sector_size: usize) -> Vec<u8> {
    let fat_sectors = ((CLUSTERS + 2) * 4).div_ceil(sector_size as u32);
    let data_sector = FAT_SECTOR + fat_sectors;
    let mut volume = Volume {
        sector_size,
        layout,
        fat: vec![0xffff_fff8, END_OF_CHAIN],
        data: Vec::new(),
    };
    // Every cluster is marked as used: only the writer looks at the bitmap
    let bitmap = [0xff; CLUSTERS as usize / 8];
    assert_eq!(volume.store(&bitmap, Layout::Contiguous), BITMAP_CLUSTER);
    volume.fat[BITMAP_CLUSTER as usize] = END_OF_CHAIN;

    let mut entries = vec![0; 64];
    // Volume label
    entries[..2].copy_from_slice(&[0x83, 6]);
    for (dst, c) in entries[2..].chunks_mut(2).zip("usbsas".encode_utf16()) {
        dst.copy_from_slice(&c.to_le_bytes());
    }
    entries[32] = 0x81;
    entries[32 + 20..32 + 24].copy_from_slice(&BITMAP_CLUSTER.to_le_bytes());
    entries[32 + 24..32 + 32].copy_from_slice(&(bitmap.len() as u64).to_le_bytes());
    entries.extend(volume.entries(root));
    // A deleted file: the "in use" bit of its entries is cleared
    let mut deleted = volume.entry_set("deleted file.txt", 0x20, 0, 0);
    deleted.iter_mut().step_by(32).for_each(|b| *b &= 0x7f);
    entries.extend(deleted);
    // The root directory always uses the FAT
    let root_cluster = volume.store(&entries, Layout::Fragmented);
    assert!(volume.fat.len() <= CLUSTERS as usize + 2);

    let mut image = vec![0; data_sector as usize * sector_size];
    image[..11].copy_from_slice(b"\xeb\x76\x90EXFAT   ");
    image[72..80].copy_from_slice(&u64::from(data_sector + CLUSTERS).to_le_bytes());
    for (off, value) in [
        (80, FAT_SECTOR),
        (84, fat_sectors),
        (88, data_sector),
        (92, CLUSTERS),
        (96, root_cluster),
        (100, 0x7562_7361), // serial number
    ] {
        image[off..off + 4].copy_from_slice(&value.to_le_bytes());
    }
    // Version 1.0, sectors of 1 << shift bytes, clusters of 1 << 0 sector, 1 FAT
    image[104..106].copy_from_slice(&0x100u16.to_le_bytes());
    image[108..112].copy_from_slice(&[sector_size.ilog2() as u8, 0, 1, 0x80]);
    image[510..512].copy_from_slice(&[0x55, 0xaa]);
    let fat = &mut image[FAT_SECTOR as usize * sector_size..];
    for (dst, entry) in fat.chunks_mut(4).zip(&volume.fat) {
        dst.copy_from_slice(&entry.to_le_bytes());
    }
    image.extend(volume.data);
    image
}

fn tree(sector_size: usize) -> Vec<(String, Node)> {
    let file = |name: &str, content: &[u8]| (name.to_owned(), Node::File(content.to_vec()));
    let dir = |name: &str, children| (name.to_owned(), Node::Dir(children));
    if sector_size > 512 {
        return vec![
            file("empty.txt", b""),
            dir(
                "dir",
                vec![file("clusters.bin", &vec![b'a'; sector_size + 10])],
            ),
        ];
    }
    let many = (0..12)
        .map(|i| file(&format!("a rather long file name {i}"), b""))
        .collect();
    vec![
        file("hello.txt", b"hello usbsas\n"),
        file("empty.txt", b""),
        file(
            "a long n\u{e0}me \u{4f60}\u{597d} \u{1f980}.txt",
            b"unicode\n",
        ),
        dir(
            "dir",
            vec![
                dir("nested", vec![file("deep.txt", b"deep\n")]),
                dir("empty", vec![]),
                file("clusters.bin", &vec![b'a'; 3 * sector_size + 10]),
            ],
        ),
        // A directory of several clusters
        dir("many", many),
    ]
}

fn expected(nodes: &[(String, Node)], parent: &str, files: &mut Vec<File>) {
    for (name, node) in nodes {
        let path = format!("{parent}/{name}");
        match node {
            Node::File(content) => files.push((
                path,
                FileType::Regular,
                content.len() as u64,
                content.clone(),
            )),
            Node::Dir(children) => {
                expected(children, &path, files);
                // FatFs reports no size for directories
                files.push((path, FileType::Directory, 0, Vec::new()));
            }
        }
    }
}

fn list(image: &[u8], sector_size: usize) -> Vec<File> {
    let mut fs = ExFatFsReader::new(Cursor::new(image), sector_size as u32).unwrap();
    let mut files = Vec::new();
    let mut dirs = vec!["/".to_owned()];
    while let Some(dir) = dirs.pop() {
        for entry in fs.read_dir(&dir).unwrap() {
            let (ftype, size, timestamp) = fs.get_attr(&entry.path).unwrap();
            assert_eq!(timestamp, UNIX_TIMESTAMP, "{}", entry.path);
            let mut content = Vec::new();
            if ftype == FileType::Directory {
                dirs.push(entry.path.clone());
            } else {
                content.resize(size as usize, 0);
                let read = fs.read_file(&entry.path, &mut content, 0, size).unwrap();
                assert_eq!(read, size, "{}", entry.path);
            }
            files.push((entry.path, ftype, size, content));
        }
    }
    files
}

fn main() {
    let out = std::env::args()
        .nth(1)
        .expect("usage: exfat_corpus OUT_DIR");
    for sector_size in SECTOR_SIZES {
        let sector_size = sector_size as usize;
        let tree = tree(sector_size);
        let mut files = Vec::new();
        expected(&tree, "", &mut files);
        files.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, layout) in [
            ("exfat", Layout::Contiguous),
            ("exfat_fragmented", Layout::Fragmented),
        ] {
            let name = format!("{name}_{sector_size}");
            let image = build(&tree, layout, sector_size);
            let mut found = list(&image, sector_size);
            found.sort_by(|a, b| a.0.cmp(&b.0));
            assert_eq!(found, files, "{name}");
            std::fs::write(Path::new(&out).join(name), image).unwrap();
        }
    }
}
