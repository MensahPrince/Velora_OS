# An access point's side of WPA2's handshake, on Python's own cryptography:
# prints frames, and the answers it expects, as Rust constants.
import hmac, hashlib, struct
from cryptography.hazmat.primitives.keywrap import aes_key_wrap
PMK = hashlib.pbkdf2_hmac('sha1', b'correct horse', b'home', 4096, 32)
US, AP = bytes.fromhex('020000000002'), bytes.fromhex('020000000001')
RSN = bytes.fromhex('0100000fac040100000fac040200000fac02000fac060000')
OURS = bytes.fromhex('30140100000fac040100000fac040100000fac020000')
def prf(k, l, d, n):
    o = b''; i = 0
    while len(o) < n: o += hmac.new(k, l + b'\0' + d + bytes([i]), hashlib.sha1).digest(); i += 1
    return o[:n]
def keys(an, sn):
    k = prf(PMK, b'Pairwise key expansion', min(US, AP) + max(US, AP) + min(an, sn) + max(an, sn), 48)
    return k[:16], k[16:32], k[32:]
def frame(kck, info, length, counter, nonce=bytes(32), rsc=bytes(8), data=b'', edition=2):
    f = struct.pack('>BBHBHHQ', edition, 3, 95 + len(data), 2, info, length, counter) + nonce + bytes(16) + rsc + bytes(8)
    tail = struct.pack('>H', len(data)) + data
    mic = hmac.new(kck, f + bytes(16) + tail, hashlib.sha1).digest()[:16] if kck else bytes(16)
    return f + mic + tail
def wrap(kek, data):
    if len(data) % 8 or len(data) < 16:
        data += b'\xdd'; data += bytes(-len(data) % 8)
    return aes_key_wrap(kek, data)
def gtk(index, key): return b'\xdd' + bytes([6 + len(key)]) + bytes.fromhex('000fac01') + bytes([index, 0]) + key
rsn = b'\x30' + bytes([len(RSN)]) + RSN
AN, SN, AN2, SN2 = (bytes([b]) * 32 for b in (0x11, 0x22, 0x44, 0x33))
G1, G2 = bytes([0xA1]) * 16, bytes([0xA2]) * 16
def out(name, b): print(f'const {name}: &str = "{b.hex()}";')
k = keys(AN, SN); k2 = keys(AN2, SN2)
out('THEIR_ITEM', RSN)
out('FIRST', frame(None, 0x008A, 16, 1, AN))
out('SECOND', frame(k[0], 0x010A, 0, 1, SN, data=OURS, edition=1))
RSC = bytes([7, 1, 0, 0, 0, 0, 0, 0])
def third(c, k, an, item=rsn, g=gtk(1, G1)): return frame(k[0], 0x13CA, 16, c, an, RSC, wrap(k[1], item + g))
def fourth(c, k): return frame(k[0], 0x030A, 0, c, edition=1)
out('THIRD', third(2, k, AN)); out('FOURTH', fourth(2, k))
out('THIRD_AGAIN', third(3, k, AN)); out('FOURTH_AGAIN', fourth(3, k))
out('THIRD_OTHER_ITEM', third(2, k, AN, rsn.replace(b'\x0f\xac\x06', b'\x0f\xac\x02')))
out('THIRD_NO_GROUP', third(2, k, AN, g=b''))
out('GROUP', frame(k[0], 0x1382, 16, 4, rsc=RSC, data=wrap(k[1], gtk(2, G2))))
out('GROUP_ANSWER', frame(k[0], 0x0302, 0, 4, edition=1))
out('NEW_FIRST', frame(None, 0x008A, 16, 5, AN2))
out('NEW_THIRD', third(6, k2, AN2, g=gtk(2, G2))); out('NEW_FOURTH', fourth(6, k2))
out('TRAFFIC', k[2]); out('NEW_TRAFFIC', k2[2])

# A "WPA/WPA2 mixed" one: what's for everybody in TKIP (this is its own
# writing of it, from the 802.11 standard's description).
import zlib
MIXED = bytes.fromhex('0100000fac020200000fac04000fac020100000fac020000')
GT = bytes(range(0x50, 0x70))
mixed_item = b'\x30' + bytes([len(MIXED)]) + MIXED
out('MIXED_ITEM', MIXED)
out('MIXED_THIRD', third(2, k, AN, mixed_item + b'\xdd\x06\x00\x50\xf2\x01\x01\x00', gtk(1, GT)))
out('MIXED_THIRD_AES', third(2, k, AN, mixed_item, gtk(1, G1)))
def sbox():
    p = q = 1; s = [0] * 256; s[0] = 0x63
    while True:
        p = p ^ (p << 1 & 0xff) ^ (0x1b if p & 0x80 else 0)
        for n in 1, 2, 4: q ^= q << n & 0xff
        if q & 0x80: q ^= 9
        r = lambda n: (q << n | q >> 8 - n) & 0xff
        s[p] = q ^ r(1) ^ r(2) ^ r(3) ^ r(4) ^ 0x63
        if p == 1: return s
SB = sbox(); x2 = lambda a: a << 1 & 0xff ^ (0x1b if a & 0x80 else 0)
def S(v):
    l, h = SB[v & 255], SB[v >> 8]
    a = x2(l) << 8 | x2(l) ^ l; b = x2(h) << 8 | x2(h) ^ h
    return a ^ (b >> 8 | (b & 255) << 8)
def frame_key(tk, ta, tsc):
    w = lambda b, i: b[i] | b[i + 1] << 8
    lo, hi = tsc & 0xffff, tsc >> 16
    t = [hi & 0xffff, hi >> 16, w(ta, 0), w(ta, 2), w(ta, 4)]; m = 0xffff
    for i in range(8):
        j = 2 * (i & 1)
        t[0] = t[0] + S(t[4] ^ w(tk, 0 + j)) & m
        t[1] = t[1] + S(t[0] ^ w(tk, 4 + j)) & m
        t[2] = t[2] + S(t[1] ^ w(tk, 8 + j)) & m
        t[3] = t[3] + S(t[2] ^ w(tk, 12 + j)) & m
        t[4] = t[4] + S(t[3] ^ w(tk, 0 + j)) + i & m
    p = t + [t[4] + lo & m]
    p[0] = p[0] + S(p[5] ^ w(tk, 0)) & m
    for i in range(1, 6): p[i] = p[i] + S(p[i - 1] ^ w(tk, 2 * i)) & m
    ror = lambda v: v >> 1 | (v & 1) << 15
    p[0] = p[0] + ror(p[5] ^ w(tk, 12)) & m
    p[1] = p[1] + ror(p[0] ^ w(tk, 14)) & m
    for i in range(2, 6): p[i] = p[i] + ror(p[i - 1]) & m
    return bytes([lo >> 8, (lo >> 8 | 0x20) & 0x7f, lo & 255, (p[5] ^ w(tk, 0)) >> 1 & 255]) + struct.pack('<6H', *p)
def rc4(key, data):
    s = list(range(256)); j = 0
    for i in range(256): j = j + s[i] + key[i % len(key)] & 255; s[i], s[j] = s[j], s[i]
    i = j = 0; o = []
    for b in data:
        i = i + 1 & 255; j = j + s[i] & 255; s[i], s[j] = s[j], s[i]; o.append(b ^ s[s[i] + s[j] & 255])
    return bytes(o)
def michael(key, data):
    l, r = struct.unpack('<2I', key); m = 0xffffffff
    rol = lambda v, n: (v << n | v >> 32 - n) & m
    data += b'\x5a' + bytes(4); data += bytes(-len(data) % 4)
    for (w,) in struct.iter_unpack('<I', data):
        l ^= w; r ^= rol(l, 17); l = l + r & m
        r ^= (l & 0xff00ff00) >> 8 | (l & 0x00ff00ff) << 8; l = l + r & m
        r ^= rol(l, 3); l = l + r & m
        r ^= rol(l, 30); l = l + r & m
    return struct.pack('<2I', l, r)
def tkip(tsc, text, priority=None, wrong=0):
    everybody, server = b'\xff' * 6, bytes.fromhex('020000000009')
    h = bytes([0x08 if priority is None else 0x88, 0x42, 0, 0]) + everybody + AP + server + b'\x10\0'
    if priority is not None: h += bytes([priority, 0])
    mic = michael(GT[16:24], everybody + server + bytes([priority or 0, 0, 0, 0]) + text)
    text += bytes([mic[0] ^ wrong]) + mic[1:]
    text += struct.pack('<I', zlib.crc32(text))
    n = struct.pack('<Q', tsc)
    return h + bytes([n[1], (n[1] | 0x20) & 0x7f, n[0], 0x20 | 1 << 6]) + n[2:6] + rc4(frame_key(GT[:16], AP, tsc), text)
LAST = int.from_bytes(RSC[:6], 'little')
out('TKIP_FRAME', tkip(LAST + 1, b'\xaa\xaa\x03\0\0\0\x08\x06who has it?'))
out('TKIP_PRIORITY', tkip(LAST + 0x123456789, b'urgent', 5))
out('TKIP_FORGED', tkip(LAST + 1, b'forged', wrong=1))
out('TKIP_OLD', tkip(LAST, b'old'))
