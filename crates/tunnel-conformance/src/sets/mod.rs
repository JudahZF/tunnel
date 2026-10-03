//! The vector sets of vectors/README.md section 3 (VEC-12), one module
//! each.

use tunnel_core::types::{DeviceId, SystemId, SystemKey};

use crate::format::Rendered;

mod ab_merge;
mod adoption;
mod announce_tlv;
mod control_envelope;
mod flow_building;
mod media_header;
mod media_time;
mod payload_packing;
mod product_channel;

/// Every set, in the order of the README's table (VEC-12).
pub fn all() -> Vec<Rendered> {
    vec![
        media_header::generate(),
        payload_packing::generate(),
        media_time::generate(),
        announce_tlv::generate(),
        control_envelope::generate(),
        adoption::generate(),
        product_channel::generate(),
        flow_building::generate(),
        ab_merge::generate(),
    ]
}

/// The made-up inputs of a vector (sample values, message bytes, key
/// bytes) come from this fixed-seed generator, so every run writes the same
/// files (VEC-08). It is `SplitMix64`; it is not secure.
pub(crate) struct Seeded(u64);

impl Seeded {
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn bytes(&mut self, len: usize) -> Vec<u8> {
        std::iter::repeat_with(|| self.next_u64().to_le_bytes())
            .flatten()
            .take(len)
            .collect()
    }

    pub(crate) fn array<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        bytes.copy_from_slice(&self.bytes(N));
        bytes
    }
}

/// The system ID of the worked examples of 02 section 12 and 04.
pub(crate) const SYSTEM: SystemId = SystemId([
    0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f,
]);

/// The test system key of the worked examples: bytes 00 to 1f.
pub(crate) fn system_key() -> SystemKey {
    SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).expect("32 bytes")))
}

/// Device 1, the master of the worked examples (02 section 12).
pub(crate) const MASTER: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x01]);

/// Device 2.
pub(crate) const DEVICE: DeviceId = DeviceId([0x02, 0x00, 0x00, 0xff, 0xfe, 0x00, 0x00, 0x02]);
