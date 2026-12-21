// ============================================================
// random.rs
// The kernel's random numbers: what `getrandom`, /dev/random and
// /dev/urandom hand out, and the AT_RANDOM bytes every program starts
// with (src/elf.rs).
//
// A ChaCha20 stream cipher (RFC 8439) keyed with 32 secret bytes makes the
// output, as Linux's does. Every request first runs one ChaCha20 block on
// that key and splits it in two: the first half replaces the key, the
// second keys this request's own output. The key is gone right after it's
// used, so nothing read from memory later can work out what earlier
// requests got ("fast key erasure").
//
// The first key comes from whatever the machine has that an attacker
// can't predict: the CPU's own random number generator (RDSEED, RDRAND) if
// it has one (QEMU's default CPU doesn't), and the timestamp counter read
// around work whose timing varies (cache misses, the hypervisor, other
// interrupts), plus the wall clock. Each request also mixes in the counter
// as it is then, and anything written to /dev/random or /dev/urandom is
// mixed into the key, as Linux mixes it into its pool. Linux credits
// entropy carefully before it calls its generator ready; this one is ready
// as soon as it's seeded, at the first request, so nothing ever waits on
// it (getrandom's GRND_NONBLOCK, and /dev/random, never see EAGAIN).
//
// Everything here works on kernel memory only, with no heap, so it runs
// under either page table.
// ============================================================

use spin::Mutex;

/// "expand 32-byte k", ChaCha's four constant words.
const SIGMA: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];
pub const BLOCK_SIZE: usize = 64;

/// The generator: the current key, and a count of the blocks made with it,
/// so no two blocks ever share key and counter.
struct Crng {
    key: [u32; 8],
    counter: u64,
    seeded: bool,
}

static CRNG: Mutex<Crng> = Mutex::new(Crng { key: [0; 8], counter: 0, seeded: false });

fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// One ChaCha20 block: 64 bytes from `key`, a 64-bit block `counter` and a
/// 64-bit `nonce` (the original 64/64 split of the 128 bits after the key).
fn block(key: &[u32; 8], counter: u64, nonce: u64) -> [u32; 16] {
    let mut input = [0u32; 16];
    input[..4].copy_from_slice(&SIGMA);
    input[4..12].copy_from_slice(key);
    input[12] = counter as u32;
    input[13] = (counter >> 32) as u32;
    input[14] = nonce as u32;
    input[15] = (nonce >> 32) as u32;
    let mut state = input;
    for _ in 0..10 {
        // A column round, then a diagonal round.
        quarter_round(&mut state, 0, 4, 8, 12);
        quarter_round(&mut state, 1, 5, 9, 13);
        quarter_round(&mut state, 2, 6, 10, 14);
        quarter_round(&mut state, 3, 7, 11, 15);
        quarter_round(&mut state, 0, 5, 10, 15);
        quarter_round(&mut state, 1, 6, 11, 12);
        quarter_round(&mut state, 2, 7, 8, 13);
        quarter_round(&mut state, 3, 4, 9, 14);
    }
    for (word, original) in state.iter_mut().zip(input) {
        *word = word.wrapping_add(original);
    }
    state
}

fn rdtsc() -> u64 {
    unsafe { core::arch::x86_64::_rdtsc() }
}

/// RDSEED's, or failing it RDRAND's, next 64 bits, if the CPU has either
/// (CPUID leaf 7's EBX bit 18; leaf 1's ECX bit 30) and it delivers within
/// a few tries.
fn cpu_random() -> Option<u64> {
    let leaf1 = core::arch::x86_64::__cpuid(1);
    let leaf7 = core::arch::x86_64::__cpuid_count(7, 0);
    let has_rdrand = leaf1.ecx & (1 << 30) != 0;
    let has_rdseed = leaf7.ebx & (1 << 18) != 0;
    for _ in 0..10 {
        let (value, ok): (u64, u8);
        if has_rdseed {
            unsafe { core::arch::asm!("rdseed {0}", "setc {1}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) };
        } else if has_rdrand {
            unsafe { core::arch::asm!("rdrand {0}", "setc {1}", out(reg) value, out(reg_byte) ok, options(nomem, nostack)) };
        } else {
            return None;
        }
        if ok != 0 {
            return Some(value);
        }
    }
    None
}

/// Fold `words` into the key, and run the key through ChaCha20 so every
/// bit of what went in affects every bit of the new key.
fn absorb(crng: &mut Crng, words: &[u32]) {
    for chunk in words.chunks(8) {
        for (k, w) in crng.key.iter_mut().zip(chunk) {
            *k ^= *w;
        }
        let out = block(&crng.key, crng.counter, rdtsc());
        crng.counter = crng.counter.wrapping_add(1);
        crng.key.copy_from_slice(&out[..8]);
    }
}

/// The first key: the CPU's generator if there is one, then the timestamp
/// counter's jitter, and the wall clock.
fn seed(crng: &mut Crng) {
    let mut words = [0u32; 8];
    for i in 0..4 {
        if let Some(value) = cpu_random() {
            words[2 * i] = value as u32;
            words[2 * i + 1] = (value >> 32) as u32;
        }
    }
    absorb(crng, &words);
    let (seconds, nanos) = crate::time::now();
    absorb(crng, &[seconds as u32, (seconds >> 32) as u32, nanos as u32, rdtsc() as u32]);
    // The time each small piece of work takes varies a little; 256 of
    // those differences, 8 bits of each, folded in.
    for round in 0..32 {
        let mut samples = [0u32; 8];
        for sample in samples.iter_mut() {
            let before = rdtsc();
            let scratch = block(&crng.key, before, round);
            *sample = (rdtsc().wrapping_sub(before) as u32) ^ scratch[0];
        }
        absorb(crng, &samples);
    }
    crng.seeded = true;
}

/// A key for one request's output, from the generator (whose own key it
/// replaces).
fn request_key() -> [u32; 8] {
    let mut crng = CRNG.lock();
    if !crng.seeded {
        seed(&mut crng);
    }
    let out = block(&crng.key, crng.counter, rdtsc());
    crng.counter = crng.counter.wrapping_add(1);
    crng.key.copy_from_slice(&out[..8]);
    let mut key = [0u32; 8];
    key.copy_from_slice(&out[8..]);
    key
}

/// Random bytes, made one request at a time: `fill` once is one request.
pub struct Stream {
    key: [u32; 8],
    counter: u64,
}

impl Stream {
    pub fn new() -> Stream {
        Stream { key: request_key(), counter: 0 }
    }

    /// The next `out.len()` bytes of this request.
    pub fn fill(&mut self, out: &mut [u8]) {
        for chunk in out.chunks_mut(BLOCK_SIZE) {
            let words = block(&self.key, self.counter, 0);
            self.counter += 1;
            let mut bytes = [0u8; BLOCK_SIZE];
            for (i, word) in words.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
            }
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        // Its key goes too, so nothing it gave out can be made again.
        for word in self.key.iter_mut() {
            unsafe { core::ptr::write_volatile(word, 0) };
        }
    }
}

/// Fill `out` with random bytes: one request.
pub fn fill(out: &mut [u8]) {
    Stream::new().fill(out);
}

/// Mix `data` into the generator's key, for a write to /dev/random or
/// /dev/urandom (or RNDADDENTROPY).
pub fn mix(data: &[u8]) {
    let mut crng = CRNG.lock();
    if !crng.seeded {
        seed(&mut crng);
    }
    for chunk in data.chunks(32) {
        let mut words = [0u32; 8];
        for (i, byte) in chunk.iter().enumerate() {
            words[i / 4] |= (*byte as u32) << (8 * (i % 4));
        }
        absorb(&mut crng, &words);
    }
}

/// RNDRESEEDCRNG: fold fresh timer jitter and the CPU's generator in.
pub fn reseed() {
    let mut crng = CRNG.lock();
    seed(&mut crng);
}

/// What RNDGETENTCNT reports: the pool's credited bits. Linux's pool is
/// ready at 256, and this one is ready from the start.
pub const ENTROPY_BITS: i32 = 256;

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8439 section 2.3.2's block, with its 32-bit counter and 96-bit
    /// nonce mapped onto this 64/64 layout: counter 1, nonce words
    /// 0x09000000, 0x4a000000, 0x00000000.
    #[test_case]
    fn rfc8439_block() {
        let mut key = [0u32; 8];
        for (i, word) in key.iter_mut().enumerate() {
            let b = (i * 4) as u32;
            *word = b | (b + 1) << 8 | (b + 2) << 16 | (b + 3) << 24;
        }
        let counter = 1u64 | (0x0900_0000u64 << 32);
        let nonce = 0x4a00_0000u64;
        let out = block(&key, counter, nonce);
        assert_eq!(out[0], 0xe4e7_f110);
        assert_eq!(out[1], 0x1559_3bd1);
        assert_eq!(out[15], 0x4e3c_50a2);
    }
}
