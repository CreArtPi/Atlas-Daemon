//! ULID 生成与解析（FR-XS-07、D33）。
//!
//! 结构：48 位毫秒时间戳 + 80 位随机数，26 字符 Crockford Base32。
//! 生成器保证同一生成器内严格单调递增：同一毫秒内递增随机部分；本地时钟回拨时沿用上次
//! 时间戳并递增随机部分，不生成倒退的 ULID。随机源为测试/原型用的 xorshift，不是密码学随机数；
//! 正式实现应替换为 CSPRNG。

use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

const ALPHABET: &[u8; 32] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";

/// 16 字节 ULID（48 位时间戳 + 80 位随机数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Ulid {
    bytes: [u8; 16],
}

impl Ulid {
    pub fn from_timestamp_ms(timestamp_ms: u64, random: [u8; 10]) -> Self {
        let ts = timestamp_ms & 0x0000_FFFF_FFFF_FFFF;
        let mut bytes = [0u8; 16];
        bytes[..6].copy_from_slice(&ts.to_be_bytes()[2..]);
        bytes[6..].copy_from_slice(&random);
        Self { bytes }
    }

    pub fn timestamp_ms(&self) -> u64 {
        let mut b = [0u8; 8];
        b[2..].copy_from_slice(&self.bytes[..6]);
        u64::from_be_bytes(b)
    }

    pub fn random(&self) -> [u8; 10] {
        let mut r = [0u8; 10];
        r.copy_from_slice(&self.bytes[6..]);
        r
    }

    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.bytes
    }

    /// 编码为 26 字符 Crockford Base32。
    pub fn encode(&self) -> String {
        let mut num = u128::from_be_bytes(self.bytes);
        let mut out = [0u8; 26];
        for i in (0..26).rev() {
            out[i] = ALPHABET[(num & 0x1F) as usize];
            num >>= 5;
        }
        String::from_utf8(out.to_vec()).expect("alphabet is ASCII")
    }

    /// 解析 26 字符 ULID；接受大小写与 Crockford 别名（I/L→1、O→0），拒绝非法字符与溢出。
    pub fn parse(text: &str) -> Option<Self> {
        let bytes = text.as_bytes();
        if bytes.len() != 26 {
            return None;
        }
        let mut num: u128 = 0;
        for &c in bytes {
            let v = value_of(c)? as u128;
            if num > (u128::MAX >> 5) {
                return None;
            }
            num = (num << 5) | v;
        }
        Some(Self {
            bytes: num.to_be_bytes(),
        })
    }
}

impl fmt::Display for Ulid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.encode())
    }
}

fn value_of(c: u8) -> Option<u8> {
    let upper = c.to_ascii_uppercase();
    match upper {
        b'I' | b'L' => return Some(1),
        b'O' => return Some(0),
        b'U' => return None,
        _ => {}
    }
    ALPHABET.iter().position(|&a| a == upper).map(|i| i as u8)
}

fn random_to_u128(random: [u8; 10]) -> u128 {
    let mut b = [0u8; 16];
    b[6..].copy_from_slice(&random);
    u128::from_be_bytes(b)
}

fn u128_to_random(value: u128) -> [u8; 10] {
    let b = value.to_be_bytes();
    let mut r = [0u8; 10];
    r.copy_from_slice(&b[6..]);
    r
}

struct Rng {
    state: u64,
}

impl Rng {
    fn new(seed: u64) -> Self {
        Self {
            state: if seed == 0 {
                0x9E37_79B9_7F4A_7C15
            } else {
                seed
            },
        }
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
}

/// 单调 ULID 生成器（每个节点/线程一个实例）。
pub struct UlidGenerator {
    last_ms: Option<u64>,
    last_random: u128,
    rng: Rng,
}

impl Default for UlidGenerator {
    fn default() -> Self {
        Self::new()
    }
}

impl UlidGenerator {
    pub fn new() -> Self {
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ ((std::process::id() as u64) << 32);
        Self::with_seed(seed)
    }

    pub fn with_seed(seed: u64) -> Self {
        Self {
            last_ms: None,
            last_random: 0,
            rng: Rng::new(seed),
        }
    }

    pub fn last_timestamp_ms(&self) -> Option<u64> {
        self.last_ms
    }

    /// 生成下一个 ULID。`now_ms` 小于上次时间（时钟回拨）时沿用上次时间戳并递增随机部分。
    pub fn generate(&mut self, now_ms: u64) -> Ulid {
        match self.last_ms {
            Some(last) if now_ms <= last => {
                // 同一毫秒或时钟回拨：保持时间戳，递增 80 位随机部分。
                if self.last_random >= (1u128 << 80) - 1 {
                    self.last_ms = Some(last + 1);
                    self.last_random = 0;
                } else {
                    self.last_random += 1;
                }
                let ts = self.last_ms.expect("set above");
                Ulid::from_timestamp_ms(ts, u128_to_random(self.last_random))
            }
            _ => {
                let hi = self.rng.next_u64();
                let lo = self.rng.next_u64();
                let mut random = [0u8; 10];
                random[..8].copy_from_slice(&hi.to_be_bytes());
                random[8..].copy_from_slice(&lo.to_be_bytes()[..2]);
                self.last_ms = Some(now_ms);
                self.last_random = random_to_u128(random);
                Ulid::from_timestamp_ms(now_ms, random)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_parse_round_trip_and_known_vector() {
        let known = "01ARZ3NDEKTSV4RRFFQ69G5FAV";
        let ulid = Ulid::parse(known).expect("parse known ulid");
        assert_eq!(ulid.encode(), known);
        assert_eq!(ulid.to_string(), known);
        assert!(ulid.timestamp_ms() > 0);

        // 大小写与 Crockford 别名可解析。
        assert_eq!(Ulid::parse("01arz3ndektsv4rrffq69g5fav").unwrap(), ulid);

        // 全零、最小/最大字符边界。
        assert_eq!(
            Ulid::parse("00000000000000000000000000").unwrap().encode(),
            "00000000000000000000000000"
        );
        assert_eq!(
            Ulid::parse("7ZZZZZZZZZZZZZZZZZZZZZZZZZ").unwrap().encode(),
            "7ZZZZZZZZZZZZZZZZZZZZZZZZZ"
        );
        // 首个字符超过 7 会溢出 128 位 → 拒绝。
        assert!(Ulid::parse("ZZZZZZZZZZZZZZZZZZZZZZZZZZ").is_none());
        assert!(Ulid::parse("01ARZ3NDEKTSV4RRFFQ69G5FA").is_none());
        assert!(Ulid::parse("01ARZ3NDEKTSV4RRFFQ69G5FA!").is_none());
        assert!(Ulid::parse("01ARZ3NDEKTSV4RRFFQ69G5FAU").is_none());
    }

    #[test]
    fn timestamp_and_random_are_preserved() {
        let ulid = Ulid::from_timestamp_ms(1_700_000_000_123, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(ulid.timestamp_ms(), 1_700_000_000_123);
        assert_eq!(ulid.random(), [1, 2, 3, 4, 5, 6, 7, 8, 9, 10]);
        assert_eq!(Ulid::parse(&ulid.encode()).unwrap(), ulid);
    }

    #[test]
    fn generator_is_strictly_monotonic_and_survives_clock_rollback() {
        let mut generator = UlidGenerator::with_seed(42);
        let a = generator.generate(1_000);
        let b = generator.generate(1_000);
        let c = generator.generate(900); // 时钟回拨
        let d = generator.generate(2_000);
        assert!(a.encode() < b.encode(), "{a} vs {b}");
        assert!(b.encode() < c.encode(), "{b} vs {c}");
        assert!(c.encode() < d.encode(), "{c} vs {d}");
        assert_eq!(a.timestamp_ms(), 1_000);
        assert_eq!(b.timestamp_ms(), 1_000);
        // 回拨时不倒退时间戳。
        assert_eq!(c.timestamp_ms(), 1_000);
        assert_eq!(d.timestamp_ms(), 2_000);
        assert_eq!(generator.last_timestamp_ms(), Some(2_000));
        // 编码可直接解析。
        for ulid in [a, b, c, d] {
            assert_eq!(Ulid::parse(&ulid.encode()).unwrap(), ulid);
        }
    }

    #[test]
    fn random_part_overflow_advances_timestamp() {
        let mut generator = UlidGenerator::with_seed(1);
        let first = generator.generate(500);
        generator.last_random = (1u128 << 80) - 1;
        let next = generator.generate(500);
        assert!(first.encode() < next.encode());
        assert_eq!(next.timestamp_ms(), 501);
        assert_eq!(next.random(), [0u8; 10]);
    }
}
