#!/bin/sh
# Generate the ext4 and ISO9660 images used by the unit tests of usbsas-fsrw
#
# Needs mke2fs and debugfs (e2fsprogs >= 1.47) and xorriso. Run from anywhere:
#   $ ./usbsas-fsrw/tests/resources/gen_images.sh
#
# Content (all timestamps are fixed, see the tests):
#   /hello.txt              "hello usbsas\n"                  1700000000
#   /empty.txt              empty                             1600000000
#   /dir/                                                     1650000000
#   /dir/big.bin            200 KiB, byte i is i % 251        1650000100
#   /dir/nested/             (dir)                            1650000300
#   /dir/nested/deep.txt    "deep\n"                          1650000200
#   /link -> hello.txt      ext4 only
#   /hard.txt               hardlink to /hello.txt, ext4 only
#   /dir/nested/big_hard.bin hardlink to /dir/big.bin, ext4 only
#   /bad\xff.txt            non UTF-8 name, ext4 only
#
# ext4_loop.img, a directory containing itself:
#   /loop/file.txt          "in the loop\n"
#   /loop/self              hard link to /loop
#
# iso9660_ce.iso, Rock Ridge, for a test that patches its continuation areas:
#   /many/f00 ... /many/f31 empty
#   /area.bin               1 MiB of zeros

set -eu

OUT=$(cd "$(dirname "$0")" && pwd)
TMP=$(mktemp -d)
trap 'rm -rf "$TMP"' EXIT
export TZ=UTC
# Times not set from the files (inode ctimes, volume dates...)
export SOURCE_DATE_EPOCH=1700000000

mktree() {
    root=$1
    mkdir -p "$root/dir/nested"
    printf 'hello usbsas\n' > "$root/hello.txt"
    : > "$root/empty.txt"
    printf 'deep\n' > "$root/dir/nested/deep.txt"
    python3 -c 'import sys; sys.stdout.buffer.write(bytes(i % 251 for i in range(200 * 1024)))' \
        > "$root/dir/big.bin"
    touch -d @1700000000 "$root/hello.txt"
    touch -d @1600000000 "$root/empty.txt"
    touch -d @1650000100 "$root/dir/big.bin"
    touch -d @1650000200 "$root/dir/nested/deep.txt"
    touch -d @1650000300 "$root/dir/nested"
    touch -d @1650000000 "$root/dir"
    touch -d @1700000000 "$root"
}

# ext4
mktree "$TMP/ext4"
ln -s hello.txt "$TMP/ext4/link"
ln "$TMP/ext4/hello.txt" "$TMP/ext4/hard.txt"
ln "$TMP/ext4/dir/big.bin" "$TMP/ext4/dir/nested/big_hard.bin"
touch -d @1650000300 "$TMP/ext4/dir/nested"
printf 'bad name\n' > "$TMP/ext4/$(printf 'bad\377.txt')"
touch -h -d @1700000000 "$TMP/ext4/link" "$TMP/ext4"/bad* "$TMP/ext4"
mke2fs -q -t ext4 -b 1024 -L usbsas \
    -U 0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809 -E hash_seed=0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809,root_owner=0:0 \
    -d "$TMP/ext4" "$TMP/ext4.img" 2M
gzip -n -9 -c "$TMP/ext4.img" > "$OUT/ext4.img.gz"

mkdir -p "$TMP/ext4_loop/loop"
printf 'in the loop\n' > "$TMP/ext4_loop/loop/file.txt"
touch -d @1700000000 "$TMP/ext4_loop/loop/file.txt" "$TMP/ext4_loop/loop" "$TMP/ext4_loop"
mke2fs -q -t ext4 -b 1024 -L usbsas \
    -U 0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809 -E hash_seed=0b3d4b5e-6f70-4a81-92a3-b4c5d6e7f809,root_owner=0:0 \
    -d "$TMP/ext4_loop" "$TMP/ext4_loop.img" 1M
# A hard link to a directory can't be made from the tree
debugfs -w -R "ln /loop /loop/self" "$TMP/ext4_loop.img"
gzip -n -9 -c "$TMP/ext4_loop.img" > "$OUT/ext4_loop.img.gz"

# ISO9660, names from: the Joliet records (joliet), the ISO9660 records
# (plain, "HELLO.TXT;1") or the Rock Ridge entries (rockridge). xorriso adds
# Rock Ridge unless --norock is given.
mktree "$TMP/iso"
for variant in joliet plain rockridge; do
    case $variant in
        joliet) opt="-J --norock" ;;
        plain) opt="--norock" ;;
        rockridge) opt="" ;;
    esac
    # shellcheck disable=SC2086
    xorriso -report_about SORRY -as mkisofs $opt -V USBSAS \
        -o "$TMP/$variant.iso" "$TMP/iso"
    gzip -n -9 -c "$TMP/$variant.iso" > "$OUT/iso9660_$variant.iso.gz"
done

mkdir -p "$TMP/iso_ce/many"
for i in $(seq -w 0 31); do
    : > "$TMP/iso_ce/many/f$i"
done
head -c 1048576 /dev/zero > "$TMP/iso_ce/area.bin"
touch -d @1700000000 "$TMP/iso_ce/many"/* "$TMP/iso_ce/many" "$TMP/iso_ce/area.bin" "$TMP/iso_ce"
xorriso -report_about SORRY -as mkisofs -V USBSAS -o "$TMP/ce.iso" "$TMP/iso_ce"
gzip -n -9 -c "$TMP/ce.iso" > "$OUT/iso9660_ce.iso.gz"
