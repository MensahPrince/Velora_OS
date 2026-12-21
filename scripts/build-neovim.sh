#!/usr/bin/env bash
# Build Neovim and put it at disk/nvim, with its runtime files (Lua
# modules, syntax, ftplugin, help, ...) in disk/nvim-runtime and its
# tree-sitter parsers in disk/nvim-parser, where build.rs copies them onto
# fs.img: /bin/nvim, /usr/local/share/nvim/runtime and
# /usr/local/lib/nvim/parser, where this build looks for them.
#
# Neovim and its bundled libraries (LuaJIT, libuv, ...) are built in an
# Alpine Linux container, whose C library is musl. It's linked against
# musl dynamically, not statically: the parsers are shared libraries, and
# a static musl program can't load any (`:help` needs the vimdoc one).
# libgcc goes in statically, so musl (/lib/ld-musl-x86_64.so.1, which
# build.rs puts on the disk) is all it needs. Alpine names musl's libc
# libc.musl-x86_64.so.1, a symlink to the loader; FAT has no symlinks,
# and a copy would be loaded as a second libc, so that name is changed to
# libc.so, which musl's loader takes as itself.
#
# Needs podman or docker and curl; the container fetches its own
# compilers and Neovim's dependencies.
#
#   scripts/build-neovim.sh [build-dir]    (default: ../neovim-src)
set -euo pipefail

VERSION=0.13.0
SHA256=1f2ca24d1286b611400d6db83edf46d98d67c0a52fa67d17929d5af3436e55e3
ALPINE=docker.io/library/alpine:3.21
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../neovim-src}
engine=$(command -v podman || command -v docker || true)
[ -n "$engine" ] || { echo "needs podman or docker" >&2; exit 1; }
mkdir -p "$work"
work=$(cd "$work" && pwd)
cd "$work"

if [ ! -d "neovim-$VERSION" ]; then
    curl -fLo "neovim-$VERSION.tar.gz" "https://github.com/neovim/neovim/archive/refs/tags/v$VERSION.tar.gz"
    echo "$SHA256  neovim-$VERSION.tar.gz" | sha256sum -c -
    tar xzf "neovim-$VERSION.tar.gz"
fi

# Who the files the container writes should belong to, seen from inside
# it: rootless podman maps its root to the user running it, so root;
# docker's root is the real one, so the user's own ids.
if [ "${engine##*/}" = podman ] && [ "$(id -u)" != 0 ]; then
    owner=0:0
else
    owner="$(id -u):$(id -g)"
fi

rm -rf stage "neovim-$VERSION/build"
# gettext-tiny instead of GNU gettext (no translations needed); the
# install prefix is /usr/local, so the paths built into nvim are
# /usr/local/share/nvim/runtime and /usr/local/lib/nvim.
"$engine" run --rm -v "$work:/src:Z" -w "/src/neovim-$VERSION" "$ALPINE" sh -ec '
    apk add -q build-base cmake ninja curl git gettext-tiny-dev unzip linux-headers patchelf
    make -j"$(nproc)" CMAKE_BUILD_TYPE=Release CMAKE_INSTALL_PREFIX=/usr/local \
        CMAKE_EXTRA_FLAGS="-DCMAKE_EXE_LINKER_FLAGS=-static-libgcc -DENABLE_LIBINTL=OFF" \
        DEPS_CMAKE_FLAGS="-DUSE_BUNDLED_GETTEXT=OFF -DUSE_BUNDLED_LIBICONV=OFF"
    DESTDIR=/src/stage cmake --install build
    cd /src/stage/usr/local
    strip bin/nvim lib/nvim/parser/*.so
    for f in bin/nvim lib/nvim/parser/*.so; do
        patchelf --replace-needed libc.musl-x86_64.so.1 libc.so "$f"
    done
    chown -R '"$owner"' /src/stage "/src/neovim-'"$VERSION"'/build" "/src/neovim-'"$VERSION"'/.deps"
'

cp stage/usr/local/bin/nvim "$repo/disk/nvim"
rm -rf "$repo/disk/nvim-runtime" "$repo/disk/nvim-parser"
cp -r stage/usr/local/share/nvim/runtime "$repo/disk/nvim-runtime"
cp -r stage/usr/local/lib/nvim/parser "$repo/disk/nvim-parser"
echo "Built $(stat -c %s "$repo/disk/nvim") bytes -> disk/nvim, runtime -> disk/nvim-runtime, parsers -> disk/nvim-parser"
