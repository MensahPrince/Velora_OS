#!/usr/bin/env bash
# Build a static BusyBox with musl-gcc and put it at disk/busybox, where
# build.rs copies it onto fs.img. Needs musl-gcc (Fedora: dnf install
# musl-gcc musl-devel musl-libc-static), make, curl and bzip2.
#
#   scripts/build-busybox.sh [build-dir]    (default: ../busybox-src)
set -euo pipefail

VERSION=1.36.1
SHA256=b8cc24c9574d809e7279c3be349795c5d5ceb6fdf19ca709f80cde50e47de314
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../busybox-src}
mkdir -p "$work"
cd "$work"

if [ ! -d "busybox-$VERSION" ]; then
    curl -fLo "busybox-$VERSION.tar.bz2" "https://busybox.net/downloads/busybox-$VERSION.tar.bz2"
    echo "$SHA256  busybox-$VERSION.tar.bz2" | sha256sum -c -
    tar xjf "busybox-$VERSION.tar.bz2"
fi
cd "busybox-$VERSION"

# Ours, unless they're in already from the last time.
changes=$repo/disk/busybox.patch
if patch -p1 --dry-run -sfN <"$changes" >/dev/null; then
    patch -p1 -N <"$changes"
else
    patch -p1 --dry-run -sfR <"$changes" >/dev/null || { echo "disk/busybox.patch doesn't fit: remove $PWD and try again" >&2; exit 1; }
fi

make defconfig >/dev/null
# Static (Velora has no dynamic linker). `tc` doesn't build against
# current kernel headers.
sed -i -e 's/^# CONFIG_STATIC is not set/CONFIG_STATIC=y/' \
       -e 's/^CONFIG_TC=y/# CONFIG_TC is not set/' \
       -e 's/^CONFIG_FEATURE_TC_INGRESS=y/# CONFIG_FEATURE_TC_INGRESS is not set/' .config
# The shell runs applets (ls, cat, ...) by name without needing a /bin
# full of links: it re-executes BusyBox itself, which lives at /busybox
# (the default, /proc/self/exe, needs a /proc that doesn't exist yet).
sed -i -e 's/^# CONFIG_FEATURE_PREFER_APPLETS is not set/CONFIG_FEATURE_PREFER_APPLETS=y/' \
       -e 's/^# CONFIG_FEATURE_SH_STANDALONE is not set/CONFIG_FEATURE_SH_STANDALONE=y/' \
       -e 's/^# CONFIG_FEATURE_SH_NOFORK is not set/CONFIG_FEATURE_SH_NOFORK=y/' \
       -e 's|^CONFIG_BUSYBOX_EXEC_PATH=.*|CONFIG_BUSYBOX_EXEC_PATH="/busybox"|' .config
# `passwd` stores SHA-512 hashes: the default, DES, only looks at a
# password's first eight characters.
sed -i -e 's/^CONFIG_FEATURE_DEFAULT_PASSWD_ALGO=.*/CONFIG_FEATURE_DEFAULT_PASSWD_ALGO="sha512"/' .config
# `yes` dies of SIGPIPE when make stops reading, which pipefail would
# count as a failure.
(yes "" || true) | make oldconfig CC=musl-gcc >/dev/null

# musl-gcc has no Linux kernel headers (linux/*.h, asm/*.h) of its own;
# -idirafter lets the system's fill in after musl's. Non-PIE because
# Velora's ELF loader doesn't apply relocations.
make -j"$(nproc)" CC=musl-gcc EXTRA_CFLAGS="-idirafter /usr/include -no-pie" EXTRA_LDFLAGS="-no-pie"

cp busybox "$repo/disk/busybox"
echo "Built $(stat -c %s busybox) bytes -> disk/busybox"
