//! Random values.
//!
//! The sans-IO crates take random values from the caller ([DISC-11],
//! [PROD-23], [CTL-22]). Production uses [`OsRandom`]. The simulation uses
//! [`SeededRandom`], so that a run with the same seed gives the same
//! system IDs, keys, request IDs and session IDs, and the same result.

/// A source of random bytes.
pub trait Random: Send {
    /// Fills `bytes` with random values.
    fn fill(&mut self, bytes: &mut [u8]);
}

impl dyn Random + '_ {
    /// `N` random bytes.
    pub fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        self.fill(&mut bytes);
        bytes
    }
}

/// The operating system's cryptographically secure generator ([DISC-11]).
#[derive(Clone, Copy, Debug, Default)]
pub struct OsRandom;

impl Random for OsRandom {
    /// # Panics
    ///
    /// When the OS generator fails. A device without a secure random
    /// source must not make keys or IDs.
    fn fill(&mut self, bytes: &mut [u8]) {
        getrandom::fill(bytes).expect("the OS random generator failed");
    }
}

/// A deterministic generator for the simulation: splitmix64. It is NOT
/// cryptographically secure; production code never uses it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SeededRandom {
    state: u64,
}

impl SeededRandom {
    /// A generator that starts at `seed`.
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// The next 64-bit value.
    pub const fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// A new generator whose stream is independent of this one's, for one
    /// more simulated device or driver.
    #[must_use]
    pub const fn fork(&mut self) -> Self {
        Self::new(self.next_u64())
    }
}

impl Random for SeededRandom {
    fn fill(&mut self, bytes: &mut [u8]) {
        for chunk in bytes.chunks_mut(8) {
            let value = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&value[..chunk.len()]);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The same seed gives the same bytes, and a fork gives other bytes.
    #[test]
    fn seeded_streams_repeat() {
        let mut a = SeededRandom::new(7);
        let mut b = SeededRandom::new(7);
        let (a, b): (&mut dyn Random, &mut dyn Random) = (&mut a, &mut b);
        assert_eq!(a.array::<13>(), b.array::<13>());
        let mut parent = SeededRandom::new(7);
        let mut child = parent.fork();
        assert_ne!(child.next_u64(), parent.next_u64());
    }
}
