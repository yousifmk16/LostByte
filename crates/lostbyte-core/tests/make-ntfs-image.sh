#!/bin/sh
# Builds a small NTFS image for the MFT scanner tests. Linux, needs mkntfs and ntfs-3g (FUSE), root.
set -eu
img="${1:-ntfs-test.img}"
mnt="$(mktemp -d)"
rm -f "$img"
truncate -s 16M "$img"
mkntfs -F -Q -q -L lostbyte-test "$img" >/dev/null 2>&1
ntfs-3g -o streams_interface=windows "$img" "$mnt"
trap 'umount "$mnt"; rmdir "$mnt"' EXIT
mkdir -p "$mnt/docs/deep/deeper" "$mnt/empty" "$mnt/links"
head -c 1000 /dev/zero > "$mnt/root.txt"
head -c 5000 /dev/zero > "$mnt/docs/a.bin"
head -c 300 /dev/zero > "$mnt/docs/deep/deeper/tiny.txt"
head -c 2000000 /dev/zero > "$mnt/docs/deep/big.dat"
head -c 70000 /dev/zero > "$mnt/links/shared.bin"
ln "$mnt/links/shared.bin" "$mnt/docs/shared-hardlink.bin"
head -c 100 /dev/zero > "$mnt/ads.txt"
head -c 50000 /dev/zero > "$mnt/ads.txt:hidden"
