#!/usr/bin/env bash
# Build a static curl with mbedTLS (for HTTPS) and zlib with musl-gcc, and put it at
# disk/curl, with Mozilla's certificates beside it (disk/cacert.pem);
# build.rs copies them onto fs.img, as /bin/curl and
# /etc/ssl/certs/ca-certificates.crt. Needs musl-gcc (Fedora: dnf install
# musl-gcc musl-devel musl-libc-static), cmake, make, python3, curl, xz and
# bzip2.
#
#   scripts/build-curl.sh [build-dir]    (default: ../curl-src)
set -euo pipefail

CURL=8.24.0
CURL_SHA256=fc2186817a3966cc99567da5d7284bcd5ed0538d654a634f666ebeeeebe4b174
MBEDTLS=4.1.2
MBEDTLS_SHA256=392215e5e4846df04e2f4c4516079303bd73edde837d8f3e68fb4d4d7ddf0126
ZLIB=1.4
ZLIB_SHA256=4f11c512053d7bab8d9e9b89bde3575add3e4c50a383b42ef6cb837035fc5a7c
CERTIFICATES=2026-12-03
CERTIFICATES_SHA256=e356a5219f234da64b8589947e3a6f1ed9fc0906358c8d354d804bf3c0ff2f12
repo=$(cd "$(dirname "$0")/.." && pwd)
work=${1:-$repo/../curl-src}
mkdir -p "$work"
work=$(cd "$work" && pwd)
cd "$work"

# fetch FILE URL SHA256: download it unless it's here, and check it.
fetch() {
    [ -f "$1" ] || { curl -fsSLo "$1.part" "$2" && mv "$1.part" "$1"; }
    echo "$3  $1" | sha256sum -c -
}
fetch "curl-$CURL.tar.xz" "https://curl.se/download/curl-$CURL.tar.xz" $CURL_SHA256
fetch "mbedtls-$MBEDTLS.tar.bz2" \
    "https://github.com/Mbed-TLS/mbedtls/releases/download/mbedtls-$MBEDTLS/mbedtls-$MBEDTLS.tar.bz2" $MBEDTLS_SHA256
fetch "zlib-$ZLIB.tar.xz" "https://github.com/madler/zlib/releases/download/v$ZLIB/zlib-$ZLIB.tar.xz" $ZLIB_SHA256
fetch "cacert-$CERTIFICATES.pem" "https://curl.se/ca/cacert-$CERTIFICATES.pem" $CERTIFICATES_SHA256
[ -d "curl-$CURL" ] || tar xJf "curl-$CURL.tar.xz"
[ -d "zlib-$ZLIB" ] || tar xJf "zlib-$ZLIB.tar.xz"
[ -d "mbedtls-$MBEDTLS" ] || tar xjf "mbedtls-$MBEDTLS.tar.bz2"

# musl-gcc has no Linux kernel headers (linux/*.h, asm/*.h) of its own;
# -idirafter lets the system's fill in after musl's.
flags="-O2 -idirafter /usr/include"

cmake -S "mbedtls-$MBEDTLS" -B mbedtls-build -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_C_COMPILER=musl-gcc -DCMAKE_C_FLAGS="$flags" \
    -DENABLE_PROGRAMS=OFF -DENABLE_TESTING=OFF -DMBEDTLS_FATAL_WARNINGS=OFF \
    -DUSE_SHARED_MBEDTLS_LIBRARY=OFF -DUSE_SHARED_TF_PSA_CRYPTO_LIBRARY=OFF \
    -DCMAKE_INSTALL_PREFIX="$work/root" -DCMAKE_INSTALL_LIBDIR=lib >mbedtls.log
cmake --build mbedtls-build -j"$(nproc)" >>mbedtls.log
cmake --install mbedtls-build >>mbedtls.log

(cd "zlib-$ZLIB" && CC=musl-gcc CFLAGS="$flags" ./configure --static --prefix="$work/root" >../zlib.log &&
    make -j"$(nproc)" libz.a >>../zlib.log && make install >>../zlib.log)

mkdir -p curl-build
cd curl-build
# Only what HTTP(S) and FTP(S) need: no other libraries.
"../curl-$CURL/configure" --host=x86_64-linux-musl CC=musl-gcc CFLAGS="$flags" \
    --disable-shared --enable-static --with-mbedtls="$work/root" \
    --prefix="$work/root" --with-ca-bundle=/etc/ssl/certs/ca-certificates.crt --without-ca-path \
    --with-zlib="$work/root" --without-brotli --without-zstd --without-libpsl --without-libidn2 \
    --without-nghttp2 --without-libssh2 --disable-ldap --disable-ldaps --disable-manual \
    --disable-docs --disable-ipv6 --disable-dict --disable-gopher --disable-imap \
    --disable-mqtt --disable-pop3 --disable-rtsp --disable-smb --disable-smtp \
    --disable-telnet --disable-tftp >../curl.log
# -all-static: libtool's word for a program with no shared libraries.
make -j"$(nproc)" LDFLAGS="-all-static -L$work/root/lib" >>../curl.log
# The library too, for scripts/build-git.sh.
make -C lib install >>../curl.log
make -C include install >>../curl.log
strip -o "$repo/disk/curl" src/curl
cp "../cacert-$CERTIFICATES.pem" "$repo/disk/cacert.pem"
echo "Built $(stat -c %s "$repo/disk/curl") bytes -> disk/curl"
