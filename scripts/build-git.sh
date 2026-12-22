#!/usr/bin/env bash
# Build a static git, with HTTPS, with musl-gcc, and put it at disk/git
# and disk/git-remote-https (the program git runs for http and https
# addresses), and `git submodule`, a shell script and what it uses, at
# disk/git-core; build.rs copies them onto fs.img. It uses the libraries
# scripts/build-curl.sh builds: run that first, with the same build-dir.
#
#   scripts/build-git.sh [build-dir]    (default: ../curl-src)
set -euo pipefail

GIT=2.56.1
GIT_SHA256=f0b0bf89264b9bd2e1c640363e7529643989da76281600473c50745cd34a607f
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../curl-src}
if [ ! -f "$work/root/lib/libcurl.a" ]; then
    echo "Run scripts/build-curl.sh first." >&2
    exit 1
fi
work=$(cd "$work" && pwd)
cd "$work"

file=git-$GIT.tar.xz
[ -f "$file" ] || { curl -fsSLo "$file.part" "https://www.kernel.org/pub/software/scm/git/$file" && mv "$file.part" "$file"; }
echo "$GIT_SHA256  $file" | sha256sum -c -
[ -d "git-$GIT" ] || tar xJf "$file"
cd "git-$GIT"

# Only what's written in C: no Perl, Python, Tcl or translations. musl's
# regex lacks REG_STARTEND, so git's own is used. -idirafter: see
# scripts/build-curl.sh.
cat >config.mak <<MAK
CC = musl-gcc
CFLAGS = -O2 -idirafter /usr/include
LDFLAGS = -static
prefix = /usr/local
ZLIB_PATH = $work/root
CURL_CFLAGS = -I$work/root/include -DCURL_STATICLIB
CURL_LDFLAGS = -L$work/root/lib -lcurl -lmbedtls -lmbedx509 -lmbedcrypto -lz
SHELL_PATH = /bin/sh
NO_OPENSSL = 1
NO_EXPAT = 1
NO_PERL = 1
NO_PYTHON = 1
NO_TCLTK = 1
NO_GETTEXT = 1
NO_RUST = 1
NO_REGEX = 1
NO_INSTALL_HARDLINKS = 1
MAK
scripts="git-submodule git-sh-setup git-sh-i18n"
make -j"$(nproc)" git git-remote-http git-sh-i18n--envsubst $scripts >../git.log
strip -o "$repo/disk/git" git
strip -o "$repo/disk/git-remote-https" git-remote-http
mkdir -p "$repo/disk/git-core"
strip -o "$repo/disk/git-core/git-sh-i18n--envsubst" git-sh-i18n--envsubst
install -m 755 $scripts "$repo/disk/git-core"
echo "Built $(stat -c %s "$repo/disk/git") + $(stat -c %s "$repo/disk/git-remote-https") bytes -> disk/git, disk/git-remote-https"
