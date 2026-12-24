// ============================================================
// float.rs
// Numbers with a fraction as decimal digits.
//
// Microsoft's msvcrt gives the 17 digits that tell any two apart, and zeros
// after that, though the number may really go on. When it rounds, a 5 always
// goes up. Newer C libraries do both differently.
// ============================================================

/// As many digits as there can be.
pub const MOST: usize = 17;

/// Digits (as characters) with the point after the first, times 10 to the
/// power `exponent`. Further digits are zeros.
pub struct Decimal {
    pub digits: [u8; MOST],
    pub count: usize,
    pub exponent: i32,
}

/// A whole number in units of 10^9, the lowest first. The longest is that of
/// the smallest double: 767 digits.
struct Whole {
    parts: [u32; 90],
    used: usize,
}

const UNIT: u64 = 1_000_000_000;

impl Whole {
    fn multiply(&mut self, by: u32) {
        let mut carry = 0;
        for part in &mut self.parts[..self.used] {
            let product = *part as u64 * by as u64 + carry;
            *part = (product % UNIT) as u32;
            carry = product / UNIT;
        }
        while carry > 0 {
            self.parts[self.used] = (carry % UNIT) as u32;
            self.used += 1;
            carry /= UNIT;
        }
    }

    /// Multiply by `base` to the power `power`, of which `most` at a time fit
    /// in 32 bits.
    fn multiply_power(&mut self, base: u32, mut power: u32, most: u32) {
        while power > 0 {
            let now = power.min(most);
            self.multiply(base.pow(now));
            power -= now;
        }
    }
}

impl Decimal {
    pub fn text(text: &[u8]) -> Decimal {
        let mut digits = [b'0'; MOST];
        digits[..text.len()].copy_from_slice(text);
        Decimal { digits, count: text.len(), exponent: 0 }
    }

    /// `value` without its sign. What isn't a number has "digits" as well,
    /// which are treated like any others: that's how Windows comes to print
    /// infinity as 1.#INF00, or as 1.#J with two places.
    pub fn new(value: f64) -> Decimal {
        let bits = value.to_bits();
        let (exponent, fraction) = ((bits >> 52 & 0x7FF) as i32, bits << 12 >> 12);
        if exponent == 0x7FF {
            return Decimal::text(match (fraction, value.is_sign_negative()) {
                (0, _) => b"1#INF",
                (0x8_0000_0000_0000, true) => b"1#IND",
                _ => b"1#QNAN",
            });
        }
        if exponent == 0 && fraction == 0 {
            return Decimal::text(b"0");
        }
        // It's `whole` times 2 to the power `power`.
        let (whole, power) = match exponent {
            0 => (fraction, -1074),
            _ => (fraction | 1 << 52, exponent - 1075),
        };
        let mut number = Whole { parts: [0; 90], used: 2 };
        number.parts[0] = (whole % UNIT) as u32;
        number.parts[1] = (whole / UNIT) as u32;
        // n / 2^p is n * 5^p / 10^p, and dividing by 10 only moves the point.
        let moved = if power >= 0 {
            number.multiply_power(2, power as u32, 31);
            0
        } else {
            number.multiply_power(5, power.unsigned_abs(), 13);
            power
        };

        // The first digits, one more than wanted to round by.
        let mut found = [0u8; MOST + 1];
        let mut have = 0;
        let mut length = 0;
        for (i, &part) in number.parts[..number.used].iter().enumerate().rev() {
            for place in (0..9).rev() {
                let digit = (part / 10u32.pow(place) % 10) as u8;
                if length == 0 {
                    if digit == 0 {
                        continue;
                    }
                    length = i as i32 * 9 + place as i32 + 1;
                }
                if have < found.len() {
                    found[have] = b'0' + digit;
                    have += 1;
                }
            }
        }
        let mut decimal = Decimal { digits: [b'0'; MOST], count: have.min(MOST), exponent: length - 1 + moved };
        decimal.digits.copy_from_slice(&found[..MOST]);
        if have > MOST && found[MOST] >= b'5' {
            decimal.raise();
        }
        decimal
    }

    /// One more in the last place.
    fn raise(&mut self) {
        while self.count > 0 {
            self.count -= 1;
            if self.digits[self.count] != b'9' {
                self.digits[self.count] += 1;
                self.count += 1;
                return;
            }
        }
        // 9.99 has become 10.
        self.digits[0] = b'1';
        self.count = 1;
        self.exponent += 1;
    }

    /// Round to `keep` digits, which can be none, or before the first.
    pub fn round(&mut self, keep: i64) {
        if keep >= self.count as i64 {
            return;
        }
        let up = keep >= 0 && self.digits[keep as usize] >= b'5';
        self.count = keep.max(0) as usize;
        if up {
            self.raise();
        } else if self.count == 0 {
            *self = Decimal::text(b"0");
        }
    }

    /// Digit `i`, where 0 is the one before the point.
    pub fn digit(&self, i: i64) -> u8 {
        usize::try_from(i).ok().filter(|&i| i < self.count).map_or(b'0', |i| self.digits[i])
    }

    /// How many digits there are without the zeros at the end.
    pub fn significant(&self) -> i64 {
        self.digits[..self.count].iter().rposition(|&d| d != b'0').map_or(0, |last| last as i64 + 1)
    }
}
