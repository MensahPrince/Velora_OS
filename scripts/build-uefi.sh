#!/usr/bin/env bash
# Build Velora's UEFI loader, with the kernel in it: target/BOOTX64.EFI.
# On a FAT partition as \EFI\BOOT\BOOTX64.EFI, it's what a PC with UEFI
# starts. scripts/make-disk.sh puts it on the disks it makes.
#
# With --stick it's the one for a USB stick, target/STICK.EFI, which also
# reads the files into memory: scripts/make-stick.sh has the rest.
set -euo pipefail
cd "$(dirname "$0")/.."
out=target/BOOTX64.EFI
unset VELORA_STICK
if [ "${1:-}" = --stick ]; then
    export VELORA_STICK=1
    out=target/STICK.EFI
fi
cargo build
# Without the debug information, which is most of it.
strip -o target/kernel-stripped target/x86_64-velora_os/debug/velora_os
export VELORA_KERNEL=$PWD/target/kernel-stripped
(cd uefi && cargo build --release --target x86_64-unknown-uefi --target-dir ../target/uefi)
cp target/uefi/x86_64-unknown-uefi/release/velora_uefi.efi "$out"
echo "Made $out ($(du -h "$out" | cut -f1))."
