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
