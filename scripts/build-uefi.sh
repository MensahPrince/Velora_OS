#!/usr/bin/env bash
# Build Velora's UEFI loader, with the kernel in it: target/BOOTX64.EFI.
# On a FAT partition as \EFI\BOOT\BOOTX64.EFI, it's what a PC with UEFI
# starts. scripts/make-disk.sh puts it on the disks it makes.
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build
# Without the debug information, which is most of it.
strip -o target/kernel-stripped target/x86_64-velora_os/debug/velora_os
export VELORA_KERNEL=$PWD/target/kernel-stripped
(cd uefi && cargo build --release --target x86_64-unknown-uefi --target-dir ../target/uefi)
cp target/uefi/x86_64-unknown-uefi/release/velora_uefi.efi target/BOOTX64.EFI
echo "Made target/BOOTX64.EFI ($(du -h target/BOOTX64.EFI | cut -f1))."
