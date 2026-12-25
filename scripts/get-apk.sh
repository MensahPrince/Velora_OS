#!/usr/bin/env bash
# Fetch Alpine's package manager, a program that needs nothing else, to
# disk/apk, and the keys Alpine signs its packages with to disk/apk-keys/.
# build.rs copies them onto fs.img, as /usr/libexec/apk and
# /usr/share/apk/keys, for `apps` (apps.md). Needs curl, tar and python3.
#
#   scripts/get-apk.sh
set -euo pipefail

BRANCH=v3.25
VERSION=3.0.15-r0
# The keys for x86_64, from Alpine's own website rather than the server the
# packages are on.
KEYS="4a6a0840 5243ef4b 5261cecb 6165ee59 61666e3f"
repo=$(cd "$(dirname "$0")/.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "${work:?}"' EXIT
cd "$work"

mkdir keys
for key in $KEYS; do
    name=alpine-devel@lists.alpinelinux.org-$key.rsa.pub
    curl -fsSLo "keys/$name" "https://alpinelinux.org/keys/$name"
done
curl -fsSLo apk.apk "https://dl-cdn.alpinelinux.org/alpine/$BRANCH/main/x86_64/apk-tools-static-$VERSION.apk"

tar -xzf apk.apk --warning=no-unknown-keyword sbin/

# Beside the program is its signature, by one of those keys.
signature=$(ls sbin/apk.static.SIGN.RSA.sha256.*)
key=keys/${signature##*.sha256.}
python3 -I - "$key" "$signature" sbin/apk.static <<'P'
import base64, hashlib, sys
key, signature, program = (open(name, 'rb').read() for name in sys.argv[1:])

# The key is the numbers n and e, wrapped in a few layers of DER.
def parts(data):
    found = []
    while data:
        length, start = data[1], 2
        if length & 0x80:
            start += length & 0x7f
            length = int.from_bytes(data[2:start], 'big')
        found.append((data[0], data[start:start + length]))
        data = data[start + length:]
    return found
der = base64.b64decode(b''.join(line for line in key.splitlines() if not line.startswith(b'-')))
bits = parts(parts(der)[0][1])[1][1]
n, e = (int.from_bytes(number, 'big') for _, number in parts(parts(bits[1:])[0][1]))

# RSASSA-PKCS1-v1_5 with SHA-256 (RFC 8017).
size = (n.bit_length() + 7) // 8
end = bytes.fromhex('3031300d060960864801650304020105000420') + hashlib.sha256(program).digest()
wanted = b'\0\1' + b'\xff' * (size - len(end) - 3) + b'\0' + end
if len(signature) != size or pow(int.from_bytes(signature, 'big'), e, n).to_bytes(size, 'big') != wanted:
    sys.exit("disk/apk isn't what Alpine signed: not used")
print('signed by Alpine')
P

install -m755 sbin/apk.static "$repo/disk/apk"
rm -rf "$repo/disk/apk-keys"
cp -r keys "$repo/disk/apk-keys"
ls -la "$repo/disk/apk"
