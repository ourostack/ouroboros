//! Pure deterministic PRNG (SplitMix64 seeding -> Xoshiro256++) implementing `ouro_core::Rng`.
//!
//! Produces identical sequences across every OS and architecture for a given `u64` seed,
//! with zero external crates and zero `unsafe`.

use ouro_core::exec::Rng;
use std::sync::Mutex;

#[derive(Debug, Clone)]
pub struct SimRng {
    state: [u64; 4],
}

fn splitmix64(x: &mut u64) -> u64 {
    *x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
    let mut z = *x;
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

impl SimRng {
    pub fn from_seed(seed: u64) -> Self {
        let mut s = seed;
        let state = [
            splitmix64(&mut s),
            splitmix64(&mut s),
            splitmix64(&mut s),
            splitmix64(&mut s),
        ];
        Self { state }
    }

    /// Derives an independent child seed for one `(seed, scenario_tag)` pair.
    pub fn derive_seed(seed: u64, tag: &str) -> u64 {
        let mut h = seed ^ 0xcbf2_9ce4_8422_2325;
        for b in tag.as_bytes() {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        splitmix64(&mut h)
    }

    pub fn next_u64(&mut self) -> u64 {
        let result = self.state[0]
            .wrapping_add(self.state[3])
            .rotate_left(23)
            .wrapping_add(self.state[0]);
        let t = self.state[1] << 17;
        self.state[2] ^= self.state[0];
        self.state[3] ^= self.state[1];
        self.state[1] ^= self.state[2];
        self.state[0] ^= self.state[3];
        self.state[2] ^= t;
        self.state[3] = self.state[3].rotate_left(45);
        result
    }

    pub fn gen_range(&mut self, low: usize, high_exclusive: usize) -> usize {
        if high_exclusive <= low {
            return low;
        }
        let span = (high_exclusive - low) as u64;
        low + (self.next_u64() % span) as usize
    }

    pub fn gen_range_u64(&mut self, low: u64, high_exclusive: u64) -> u64 {
        if high_exclusive <= low {
            return low;
        }
        low + (self.next_u64() % (high_exclusive - low))
    }

    pub fn gen_bool(&mut self, numerator: u64, denominator: u64) -> bool {
        if denominator == 0 {
            return false;
        }
        (self.next_u64() % denominator) < numerator
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
        if items.is_empty() {
            return None;
        }
        items.get(self.gen_range(0, items.len()))
    }

    pub fn shuffle<T>(&mut self, items: &mut [T]) {
        for i in (1..items.len()).rev() {
            let j = self.gen_range(0, i + 1);
            items.swap(i, j);
        }
    }
}

/// Thread-safe adapter so `SimRng` can be injected into `ouro_core` components requiring `Rng`.
pub struct SharedSimRng(Mutex<SimRng>);

impl SharedSimRng {
    pub fn from_seed(seed: u64) -> Self {
        Self(Mutex::new(SimRng::from_seed(seed)))
    }
}

impl Rng for SharedSimRng {
    fn fill(&self, buf: &mut [u8]) {
        let mut rng = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut chunk = [0u8; 8];
        for slot in buf.chunks_mut(8) {
            chunk.copy_from_slice(&rng.next_u64().to_le_bytes());
            slot.copy_from_slice(&chunk[..slot.len()]);
        }
    }
}
