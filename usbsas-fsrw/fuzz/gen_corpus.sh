#!/bin/sh
# Generate the seed corpus of the fuzz targets of usbsas-fsrw in fuzz/corpus/
#
# Needs mke2fs and debugfs (e2fsprogs >= 1.47), and cargo. Run from anywhere:
#   $ ./usbsas-fsrw/fuzz/gen_corpus.sh
#
# The ext4 images are small (96 KiB, about the least mke2fs allows for 64 inodes):
# libFuzzer mutates whole inputs, a few MiB image would mostly have its zeros
# mutated. Most images are without metadata_csum, or almost every mutation
# would only fail a checksum. NTFS ones are written with ntfs-3g and shrunk, see
# examples/ntfs_corpus.rs. FAT ones are written with fatfs and shrunk too, see
# examples/fat_corpus.rs. exFAT ones are written by hand, see
# examples/exfat_corpus.rs.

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
