#!/bin/sh
# Generate the seed corpus of the fuzz targets of usbsas-fsrw in fuzz/corpus/
#
# Needs mke2fs and debugfs (e2fsprogs >= 1.47), xorriso, python3 and
# cargo. Run from anywhere:
#   $ ./usbsas-fsrw/fuzz/gen_corpus.sh
#
# The ext4 images are small (96 KiB, about the least mke2fs allows for 64 inodes):
# libFuzzer mutates whole inputs, a few MiB image would mostly have its zeros
# mutated. Most images are without metadata_csum, or almost every mutation
# would only fail a checksum. NTFS ones are written with ntfs-3g and shrunk, see
# examples/ntfs_corpus.rs. FAT ones are written with fatfs and shrunk too, see
# examples/fat_corpus.rs. exFAT ones are written by hand, see
# examples/exfat_corpus.rs. ISO9660 ones are written with xorriso, without
# padding.

set -eu

FUZZ=$(cd "$(dirname "$0")" && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
export TZ=UTC
export SOURCE_DATE_EPOCH=1700000000

## ext4
OUT="$FUZZ/corpus/ext4"
mkdir -p "$OUT"

root="$TMP/ext4"
mkdir -p "$root/dir/nested" "$root/many"
printf 'hello usbsas\n' > "$root/hello.txt"
: > "$root/empty.txt"
printf 'deep\n' > "$root/dir/nested/deep.txt"
# More than one block, mapped by extents or block pointers
head -c 6000 /dev/urandom > "$root/dir/blocks.bin"
ln -s hello.txt "$root/link"
ln "$root/hello.txt" "$root/dir/hard.txt"
printf 'bad name\n' > "$root/$(printf 'bad\377.txt')"
# A directory of more than one block, indexed (htree) with dir_index
for i in $(seq -w 0 39); do
    : > "$root/many/a_rather_long_file_name_to_fill_blocks_$i"
done

mkext4() {
    name=$1
    shift
    mke2fs -q -F -t ext4 -b 1024 -N 64 -L usbsas \
        -U 0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809 \
        -E hash_seed=0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809,root_owner=0:0 \
        "$@" -d "$root" "$TMP/$name.img" 96K
    # mke2fs -d writes linear directories, -D indexes them if dir_index is set
    e2fsck -fyD "$TMP/$name.img" > /dev/null 2>&1 || [ $? -le 1 ]
    cp "$TMP/$name.img" "$OUT/$name"
}

mkext4 extents -O ^has_journal,^metadata_csum
mkext4 csum -O ^has_journal
mkext4 inline -O ^has_journal,^metadata_csum,inline_data
mkext4 blockmap -O ^has_journal,^metadata_csum,^extent,^64bit,^flex_bg
mkext4 nohtree -O ^has_journal,^metadata_csum,^dir_index

# A directory containing itself
cp "$TMP/extents.img" "$TMP/loop.img"
debugfs -w -R "ln /dir /dir/nested/self" "$TMP/loop.img" 2> /dev/null
cp "$TMP/loop.img" "$OUT/loop"

ls -l "$OUT"

## ntfs
OUT="$FUZZ/corpus/ntfs"
mkdir -p "$OUT"
(cd "$FUZZ" && cargo run --quiet --example ntfs_corpus -- "$OUT")

ls -l "$OUT"

## fat, fatfs
OUT="$FUZZ/corpus/fat"
OUT_FATFS="$FUZZ/corpus/fatfs"
mkdir -p "$OUT" "$OUT_FATFS"
(cd "$FUZZ" && cargo run --quiet --example fat_corpus -- "$OUT" "$OUT_FATFS")
(cd "$FUZZ" && cargo run --quiet --example exfat_corpus -- "$OUT_FATFS")

ls -l "$OUT" "$OUT_FATFS"

## iso9660
OUT="$FUZZ/corpus/iso9660"
mkdir -p "$OUT"

root="$TMP/iso9660"
mkdir -p "$root/dir/nested"
printf 'hello usbsas\n' > "$root/hello.txt"
: > "$root/empty.txt"
printf 'deep\n' > "$root/dir/nested/deep.txt"
# More than one sector
head -c 3000 /dev/urandom > "$root/dir/sectors.bin"
# Same length names, made a single file with two extents below
printf 'extent 1\n' > "$root/multi1.bin"
printf 'extent 2\n' > "$root/multi2.bin"

# Rock Ridge only: symbolic link, name continued out of the directory record
# (CE), directories too deep for ISO9660, relocated (CL, PL and RE)
rr="$TMP/iso9660_rr"
cp -R "$root" "$rr"
ln -s ../hello.txt "$rr/dir/link"
: > "$rr/$(printf 'long_%0200d' 0)"
mkdir -p "$rr/1/2/3/4/5/6/7/8"
printf 'relocated\n' > "$rr/1/2/3/4/5/6/7/8/file.txt"

mkiso() {
    name=$1
    tree=$2
    shift 2
    xorriso -report_about SORRY -as mkisofs "$@" -no-pad -V USBSAS \
        -o "$TMP/$name.iso" "$tree" 2> /dev/null
    cp "$TMP/$name.iso" "$OUT/$name"
}

mkiso plain "$root" --norock
mkiso joliet "$root" --norock -J
mkiso enhanced "$root" --norock -iso-level 4
mkiso rockridge "$rr" -R -rr_reloc_dir /reloc

# Files of several extents are over 4 GiB: make one of two small files. The
# first record gets the "not final" flag, the second one the same name.
python3 - "$OUT/plain" "$OUT/multi_extent" << 'EOF'
import sys

image = bytearray(open(sys.argv[1], "rb").read())
first, second = (image.index(b"MULTI%d.BIN;1" % i) for i in (1, 2))
image[first - 33 + 25] |= 0x80
image[second : second + 12] = image[first : first + 12]
open(sys.argv[2], "wb").write(image)
EOF

ls -l "$OUT"
