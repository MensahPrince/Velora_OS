#!/usr/bin/env bash
# Build static OpenSSH programs with musl-gcc, and put them in disk/ssh/;
# build.rs copies them onto fs.img: the client and its tools to /bin, the
# server to /usr/sbin and /usr/libexec. It's built without OpenSSL, so with
# only the cryptography OpenSSH carries itself: Ed25519 keys, Curve25519
# and ML-KEM key exchange, ChaCha20-Poly1305 and AES-CTR. No RSA or ECDSA.
# It uses the zlib scripts/build-curl.sh builds: run that first.
#
#   scripts/build-ssh.sh [build-dir] [curl-build-dir]
#                        (default: ../ssh-src ../curl-src)
set -euo pipefail

SSH=10.6p2
SSH_SHA256=9ae44872090cf2f06b3cf9ff147e7f16f309671340763ed2f99248398ae29d5b
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../ssh-src}
libraries=${2:-$repo/../curl-src}/root
if [ ! -f "$libraries/lib/libz.a" ]; then
    echo "Run scripts/build-curl.sh first." >&2
    exit 1
fi
libraries=$(cd "$libraries" && pwd)
mkdir -p "$work"
work=$(cd "$work" && pwd)
cd "$work"

file=openssh-$SSH.tar.gz
[ -f "$file" ] || { curl -fsSLo "$file.part" "https://cdn.openbsd.org/pub/OpenBSD/OpenSSH/portable/$file" && mv "$file.part" "$file"; }
echo "$SSH_SHA256  $file" | sha256sum -c -
[ -d "openssh-$SSH" ] || tar xzf "$file"
rm -rf build
mkdir build
cd build

# -idirafter: see scripts/build-curl.sh. No sandbox for the
# server's unprivileged part beyond its own user and an empty root:
# Velora has no seccomp.
"../openssh-$SSH/configure" --host=x86_64-linux-musl CC=musl-gcc \
    CFLAGS="-O2 -idirafter /usr/include" LDFLAGS=-static \
    --prefix=/usr --bindir=/bin --sbindir=/usr/sbin --libexecdir=/usr/libexec --sysconfdir=/etc/ssh \
    --without-openssl --with-zlib="$libraries" --without-pie --with-sandbox=no \
    --with-privsep-path=/var/empty --with-privsep-user=sshd --with-pid-dir=/var/run \
    --with-default-path=/bin:/ --with-superuser-path=/bin:/ \
    --disable-lastlog --disable-utmp --disable-utmpx --disable-wtmp --disable-wtmpx \
    --disable-pkcs11 --disable-security-key >../configure.log 2>&1
# Without OpenSSL's headers, auth-passwd.c is missing stdlib.h. (Added now,
# not above: it would mislead configure.)
sed -i 's/^CFLAGS=/CFLAGS=-include stdlib.h /' Makefile
programs="ssh ssh-keygen ssh-add ssh-agent ssh-keyscan scp sftp sshd sshd-session sshd-auth sftp-server"
make -j"$(nproc)" $programs >../make.log 2>&1
mkdir -p "$repo/disk/ssh"
for program in $programs; do
    strip -o "$repo/disk/ssh/$program" "$program"
done
echo "Built $(du -sb "$repo/disk/ssh" | cut -f1) bytes -> disk/ssh/"
