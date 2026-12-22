#!/usr/bin/env bash
# Build a static tmux with musl-gcc, with the libraries it needs (libevent
# and ncurses), and put it at disk/tmux, with descriptions of the terminals
# it may meet in disk/terminfo/; build.rs copies them onto fs.img, as
# /bin/tmux and /usr/share/terminfo. Needs musl-gcc, make, curl and tic
# (Fedora: dnf install ncurses).
#
#   scripts/build-tmux.sh [build-dir]    (default: ../tmux-src)
set -euo pipefail

TMUX_VERSION=3.8a # not TMUX: tmux itself sets that
TMUX_SHA256=fabf29af2d69e2760f3d07aed912f281907290a25ec4459e31e4b8cff154d0c9
LIBEVENT=2.1.13
LIBEVENT_SHA256=f7e9383b8c0baa81b687e5b5eecc01beefaf1b19b64151d95ed61647fe7a315c
NCURSES=6.6
NCURSES_SHA256=355b4cbbed880b0381a04c46617b7656e362585d52e9cf84a67e2009b749ff11
# Velora's console, what tmux is to the programs in it, and what people
# log in from over ssh.
TERMINALS=linux,screen,screen-256color,tmux,tmux-256color,xterm,xterm-256color,xterm-kitty,alacritty,foot,vt100,vt220,dumb
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../tmux-src}
mkdir -p "$work"
work=$(cd "$work" && pwd)
cd "$work"

# fetch FILE URL SHA256: download it unless it's here, and check it.
fetch() {
    [ -f "$1" ] || { curl -fsSLo "$1.part" "$2" && mv "$1.part" "$1"; }
    echo "$3  $1" | sha256sum -c -
}
fetch "tmux-$TMUX_VERSION.tar.gz" \
    "https://github.com/tmux/tmux/releases/download/$TMUX_VERSION/tmux-$TMUX_VERSION.tar.gz" $TMUX_SHA256
fetch "libevent-$LIBEVENT.tar.gz" \
    "https://github.com/libevent/libevent/releases/download/release-$LIBEVENT-stable/libevent-$LIBEVENT-stable.tar.gz" $LIBEVENT_SHA256
fetch "ncurses-$NCURSES.tar.gz" "https://ftp.gnu.org/gnu/ncurses/ncurses-$NCURSES.tar.gz" $NCURSES_SHA256
[ -d "tmux-$TMUX_VERSION" ] || tar xzf "tmux-$TMUX_VERSION.tar.gz"
[ -d "libevent-$LIBEVENT-stable" ] || tar xzf "libevent-$LIBEVENT.tar.gz"
[ -d "ncurses-$NCURSES" ] || tar xzf "ncurses-$NCURSES.tar.gz"

# -idirafter: see scripts/build-curl.sh.
flags="-O2 -idirafter /usr/include"

rm -rf libevent-build ncurses-build tmux-build
mkdir libevent-build ncurses-build tmux-build
(
    cd libevent-build
    "../libevent-$LIBEVENT-stable/configure" --host=x86_64-linux-musl CC=musl-gcc CFLAGS="$flags" \
        --prefix="$work/root" --disable-shared --enable-static --disable-openssl --disable-mbedtls \
        --disable-samples --disable-libevent-regress
    make -j2
    make install
) >libevent.log 2>&1 &
libevent=$!
(
    cd ncurses-build
    "../ncurses-$NCURSES/configure" --host=x86_64-linux-musl CC=musl-gcc CFLAGS="$flags" --with-build-cc=gcc \
        --prefix="$work/root" --without-shared --without-debug --without-ada --without-cxx --without-cxx-binding \
        --without-manpages --without-progs --without-tests --enable-widec --with-termlib \
        --with-default-terminfo-dir=/usr/share/terminfo --with-terminfo-dirs=/usr/share/terminfo --disable-db-install
    make -j2 libs
    make install.libs install.includes
) >ncurses.log 2>&1 &
ncurses=$!
wait $libevent || { echo "libevent failed: see $work/libevent.log" >&2; exit 1; }
wait $ncurses || { echo "ncurses failed: see $work/ncurses.log" >&2; exit 1; }

# The release has what yacc would make of cmd-parse.y, but configure wants a
# yacc all the same: `false` would fail if it were ever run.
touch "tmux-$TMUX_VERSION/cmd-parse.c"
(
    cd tmux-build
    "../tmux-$TMUX_VERSION/configure" --host=x86_64-linux-musl CC=musl-gcc \
        CFLAGS="$flags" PKG_CONFIG=false YACC=false --enable-static --disable-utf8proc --disable-systemd \
        LIBEVENT_CORE_CFLAGS="-I$work/root/include" LIBEVENT_CORE_LIBS="-L$work/root/lib -levent_core" \
        LIBEVENT_CFLAGS="-I$work/root/include" LIBEVENT_LIBS="-L$work/root/lib -levent" \
        LIBTINFO_CFLAGS="-I$work/root/include -I$work/root/include/ncursesw" LIBTINFO_LIBS="-L$work/root/lib -ltinfow"
    make -j"$(nproc)"
) >tmux.log 2>&1 || { echo "tmux failed: see $work/tmux.log" >&2; exit 1; }
strip -o "$repo/disk/tmux" tmux-build/tmux
rm -rf "$repo/disk/terminfo"
mkdir "$repo/disk/terminfo"
# kitty calls itself xterm-kitty; ncurses knows it as kitty.
{
    cat "ncurses-$NCURSES/misc/terminfo.src"
    printf 'xterm-kitty|KovIdTTY,\n\tuse=kitty,\n'
} >terminals.src
tic -x -e "$TERMINALS" -o "$repo/disk/terminfo" terminals.src 2>terminfo.log
echo "Built $(stat -c %s "$repo/disk/tmux") bytes -> disk/tmux, and disk/terminfo/"
