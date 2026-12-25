#!/usr/bin/env bash
# Make what a USB stick needs to start Velora on a real PC with UEFI. It
# runs from memory: the PC's own disks aren't touched, and what's saved is
# gone when it stops. See stick.md.
#
#   scripts/make-stick.sh [-s SIZE] [-n] [-k SIZE | -u DIRECTORY]
#
#   -s SIZE   how big the volume in memory is, such as 1G (default: 256M)
#   -k SIZE   a second partition of that size, which keeps the files: Velora
#             runs from it, and only falls back on memory if it can't be
#             reached. It's only in target/stick.img, which
#             scripts/write-stick.py writes to a stick. SIZE can be the stick
#             (/dev/sdX): then it's all that fits.
#   -u DIR    a newer Velora for a stick made with -k, whose first partition
#             is at DIR: copy target/stick there. What's saved on the stick
#             stays, and Velora's own files there are brought up to date
#             when it next starts.
#   -n        leave USB alone: for a PC that has only a USB keyboard, if
#             Velora's driver fails there; the firmware may help with it
#
# It makes two things, for either way of getting it on a stick:
#
#   target/stick/      copy what's in here to a stick that has a FAT32
#                      partition: nothing else on it changes
#   target/stick.img   write this over a whole stick
#
# This only makes files. It never writes to a stick or any other device.
#
# Needs sfdisk, mtools, python3, and for -s and -n e2fsprogs.
set -euo pipefail

fail() { echo "make-stick.sh: $*" >&2; exit 1; }

size= no_usb= keep= update=
# The first partition of a stick that keeps files, in MiB: newer versions of
# Velora have to fit there.
ROOM=256
while [ $# -gt 0 ]; do
    case $1 in
        -s) [ $# -ge 2 ] || fail "-s needs a size"; size=$2; shift ;;
        -n) no_usb=1 ;;
        -k) [ $# -ge 2 ] || fail "-k needs a size"; keep=$2; shift ;;
        -u) [ $# -ge 2 ] || fail "-u needs the directory where the stick is"; update=$2; shift ;;
        -h | --help) sed -n '2,/^set /{/^set /d;s/^# \{0,1\}//;p}' "$0"; exit ;;
        *) fail "no such option: $1" ;;
    esac
    shift
done
[ -z "$keep" ] || [ -z "$no_usb" ] || fail "-k needs USB, so it can't go with -n"
[ -z "$update" ] || [ -z "$no_usb$keep" ] || fail "-u can't go with -k or -n"
if [ "$update" ]; then
    uuid=$(cat "$update/VELORA/VOLUME" 2>/dev/null) || fail "$update isn't a stick that keeps files: there's no VELORA/VOLUME"
    [[ $uuid =~ ^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$ ]] || fail "$update/VELORA/VOLUME is damaged"
fi
cd "$(dirname "$0")/.."
for tool in sfdisk mformat python3; do
    command -v $tool >/dev/null || fail "needs $tool"
done

scripts/build-uefi.sh --stick
files=target/fs-fresh.img
[ -f $files ] || fail "$files isn't there: 'touch build.rs' and try again"
work=$(mktemp -d target/.make-stick.XXXXXX)
trap 'rm -rf "$work"' EXIT
cp --reflink=auto --sparse=always $files "$work/files"
if [ "$size" ]; then
    bytes=$(numfmt --from=iec "$size")
    [ "$bytes" -ge "$(stat -c %s "$work/files")" ] || fail "-s has to be at least $(stat -c %s $files | numfmt --to=iec)"
    truncate -s "$bytes" "$work/files"
    resize2fs "$work/files" >/dev/null 2>&1 || fail "resize2fs failed"
fi
if [ "$no_usb" ]; then
    debugfs -w -R "write /dev/null /etc/no-usb" "$work/files" >/dev/null 2>&1
    debugfs -R "stat /etc/no-usb" "$work/files" 2>/dev/null | grep -q Inode || fail "debugfs failed"
fi
if [ "$keep" ]; then
    if [ -b "$keep" ]; then
        bytes=$(lsblk -bdno SIZE "$keep")
        [ "$bytes" -gt $((1 << 30)) ] || fail "$keep is too small"
        bytes=$((((bytes >> 20) - 1 - ROOM) << 20))
    else
        bytes=$(($(numfmt --from=iec "$keep") >> 20 << 20))
    fi
    [ "$bytes" -ge "$(stat -c %s $files)" ] || fail "-k has to be at least $(stat -c %s $files | numfmt --to=iec)"
    # The same files, in a volume of its own number, which those in memory
    # know it by.
    uuid=$(python3 -c 'import uuid; print(uuid.uuid4())')
    cp --reflink=auto --sparse=always $files "$work/kept"
    truncate -s "$bytes" "$work/kept"
    { e2fsck -fy "$work/kept"; resize2fs "$work/kept"; tune2fs -U "$uuid" "$work/kept"; } >/dev/null 2>&1 || true
    e2fsck -fn "$work/kept" >/dev/null 2>&1 || fail "the volume for the files can't be made"
fi
if [ "$keep$update" ]; then
    echo "$uuid" >"$work/uuid"
    debugfs -w -R "write $work/uuid /etc/velora-volume" "$work/files" >/dev/null 2>&1
    debugfs -R "cat /etc/velora-volume" "$work/files" 2>/dev/null | grep -q "$uuid" || fail "debugfs failed"
fi
e2fsck -fn "$work/files" >/dev/null 2>&1 || fail "the files' volume is damaged: $files"

mkdir -p "$work/stick/EFI/BOOT" "$work/stick/VELORA"
cp target/STICK.EFI "$work/stick/EFI/BOOT/BOOTX64.EFI"
[ -z "$keep$update" ] || cp "$work/uuid" "$work/stick/VELORA/VOLUME"
# Only the parts that aren't zeros, as `load_files` in uefi/src/main.rs
# reads them.
python3 - "$work/files" "$work/stick/VELORA/FILES.PAK" <<'PYTHON'
import struct, sys, zlib
CHUNK = 64 << 10
volume = open(sys.argv[1], 'rb').read()
parts = []
for at in range(0, len(volume), CHUNK):
    chunk = volume[at:at + CHUNK]
    if chunk.count(0) == len(chunk):
        continue
    if parts and sum(parts[-1]) == at:
        parts[-1][1] += len(chunk)
    else:
        parts.append([at, len(chunk)])
start = struct.pack('<IQ', len(parts), len(volume)) + b''.join(struct.pack('<QQ', *part) for part in parts)
checksum = zlib.crc32(start)
for at, length in parts:
    checksum = zlib.crc32(volume[at:at + length], checksum)
with open(sys.argv[2], 'wb') as out:
    out.write(b'VELORA FILES v01' + struct.pack('<I', checksum) + start)
    for at, length in parts:
        out.write(volume[at:at + length])
PYTHON

# A FAT32 partition from 1 MiB on, with room to spare.
start=1 room=$(($(du -sm "$work/stick" | cut -f1) + 64))
if [ "$keep" ]; then
    [ $room -le $ROOM ] || fail "Velora has become too big for the stick's first partition: see ROOM"
    room=$ROOM
fi
truncate -s ${room}M "$work/partition"
mformat -i "$work/partition" -F -v VELORA ::
mcopy -s -i "$work/partition" "$work/stick/EFI" "$work/stick/VELORA" ::
truncate -s $((start + room))M "$work/image"
{
    echo "start=$((start * 2048)), size=$((room * 2048)), type=c, bootable"
    [ -z "$keep" ] || echo "start=$(((start + room) * 2048)), size=$((bytes / 512)), type=83"
} >"$work/table"
[ -z "$keep" ] || truncate -s $((start + room + (bytes >> 20)))M "$work/image"
sfdisk -q --label dos "$work/image" <"$work/table"
[ -z "$keep" ] || dd if="$work/kept" of="$work/image" bs=1M seek=$((start + room)) conv=notrunc,sparse status=none
dd if="$work/partition" of="$work/image" bs=1M seek=$start conv=notrunc status=none

rm -rf target/stick target/stick.img
mv "$work/stick" target/stick
# (That would take the place of the files on the stick.)
[ "$update" ] || mv "$work/image" target/stick.img
# To make sense of the addresses on a crash screen, later.
cp target/x86_64-velora_os/debug/velora_os target/stick-kernel
if [ "$update" ]; then
    echo "Made target/stick ($(du -sh target/stick | cut -f1)), an update for the stick at $update: copy what's in it there."
else
    echo "Made target/stick ($(du -sh target/stick | cut -f1)) and target/stick.img."
fi
