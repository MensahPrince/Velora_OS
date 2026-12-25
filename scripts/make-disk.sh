#!/usr/bin/env bash
# Make one disk with all of Velora on it, to give to a virtual machine
# (VirtualBox, VMware, QEMU): the boot loader and kernel, once for an old
# BIOS and once for UEFI, then a partition with the files. The name's ending says what kind: .vdi (VirtualBox),
# .vmdk (VMware), .qcow2 (QEMU), or .img (plain, as on a real disk).
#
#   scripts/make-disk.sh [-s SIZE] [--mine] [FILE]     (default: velora.vdi)
#
#   -s SIZE   how big the partition is, such as 20G (default: 4G, of which the
#             file only takes what's in use; 256M for .img)
#   --mine    with the files as they are now in fs.img, the disk `cargo run`
#             uses, instead of new ones. Whoever gets the disk then gets
#             everything you left there, keys and passwords included. Shut
#             that Velora down first.
#
# Needs qemu-img (except for .img), sfdisk, mtools, and for -s e2fsprogs.
set -euo pipefail

fail() { echo "make-disk.sh: $*" >&2; exit 1; }

size= mine= file=
while [ $# -gt 0 ]; do
    case $1 in
        -s) [ $# -ge 2 ] || fail "-s needs a size"; size=$2; shift ;;
        --mine) mine=1 ;;
        -h | --help) sed -n '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "$0"; exit ;;
        -*) fail "no such option: $1" ;;
        *) [ -z "$file" ] || fail "one file at a time"; file=$1 ;;
    esac
    shift
done
repo=$(cd "$(dirname "$0")/.." && pwd)
file=${file:-$repo/velora.vdi}
case $file in
    *.vdi) format=vdi options= ;;
    *.vmdk) format=vmdk options=adapter_type=ide ;;
    *.qcow2) format=qcow2 options= ;;
    *.img) format=raw options= ;;
    *) fail "the name has to end in .vdi, .vmdk, .qcow2 or .img" ;;
esac
[ ! -b "$file" ] || fail "$file is a real disk; this only makes files"
[ $format = raw ] || [ "$mine" ] || size=${size:-4G}
[ $format = raw ] || command -v qemu-img >/dev/null || fail "needs qemu-img (Fedora: dnf install qemu-img)"
command -v sfdisk >/dev/null || fail "needs sfdisk (util-linux)"

command -v mformat >/dev/null || fail "needs mtools (Fedora: dnf install mtools)"

(cd "$repo" && cargo bootimage && scripts/build-uefi.sh)
boot=$repo/target/x86_64-velora_os/debug/bootimage-velora_os.bin
if [ "$mine" ]; then files=$repo/fs.img; else files=$repo/target/fs-fresh.img; fi
[ -f "$files" ] || fail "$files isn't there: 'touch build.rs' and try again"

work=$(mktemp -d "$(dirname "$file")/.make-disk.XXXXXX")
trap 'rm -rf "$work"' EXIT
cp --reflink=auto --sparse=always "$files" "$work/files"
check() { # 1: it found something and mended it
    e2fsck -fp "$work/files" >/dev/null || [ $? -eq 1 ] || fail "the files' volume is damaged: $files"
}
check
if [ "$size" ]; then
    # Only ever bigger.
    [ "$(numfmt --from=iec "$size")" -ge "$(stat -c %s "$work/files")" ] || fail "-s has to be at least $(stat -c %s "$files" | numfmt --to=iec)"
    [ "$(numfmt --from=iec "$size")" -le "$(numfmt --from=iec 120G)" ] || fail "-s can be 120G at most"
    truncate -s "$size" "$work/files"
    resize2fs "$work/files" >/dev/null 2>&1 || fail "resize2fs failed"
    check
fi

# A BIOS's boot loader and kernel come first. UEFI's are in a FAT partition
# 8 MiB in, and the files start at 16 MiB: far past them, and they can grow.
uefi=8 start=16
[ "$(stat -c %s "$boot")" -le $((uefi << 20)) ] || fail "the kernel no longer fits before the partitions"
truncate -s $(((start - uefi) << 20)) "$work/uefi"
mformat -i "$work/uefi" -v VELORA ::
mmd -i "$work/uefi" ::/EFI ::/EFI/BOOT
mcopy -i "$work/uefi" "$repo/target/BOOTX64.EFI" ::/EFI/BOOT/BOOTX64.EFI || fail "UEFI's loader no longer fits in its partition"
disk=$work/disk
cp "$boot" "$disk"
truncate -s $(((start << 20) + $(stat -c %s "$work/files"))) "$disk"
# Its boot code stays as it is: only the partition table, after it, is new.
printf '%s\n' "start=$((start * 2048)), type=83, bootable" "start=$((uefi * 2048)), size=$(((start - uefi) * 2048)), type=ef" | sfdisk -q --no-reread --wipe never --label dos "$disk"
cmp -n 440 "$boot" "$disk" || fail "sfdisk changed the boot code"
dd if="$work/uefi" of="$disk" bs=1M seek=$uefi conv=notrunc status=none
dd if="$work/files" of="$disk" bs=1M seek=$start conv=notrunc,sparse status=none

if [ $format = raw ]; then
    mv "$disk" "$file"
else
    qemu-img convert -f raw -O $format ${options:+-o $options} "$disk" "$work/converted"
    mv "$work/converted" "$file"
fi
echo "Made $file ($(du -h "$file" | cut -f1))."
echo "In the virtual machine: 64-bit, 256 MB of memory or more, EFI on or off, this disk on a SATA (AHCI) controller, and an Intel PRO/1000 network card."
