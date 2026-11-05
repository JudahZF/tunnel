//! Shared values for the unit tests.

use alloc::vec;
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};

use tunnel_types::{
    Capabilities, DeviceAddresses, DeviceId, DeviceInfo, Instant, Interface, LatencyClass,
    PacketTime, SampleRate, SystemId, SystemKey,
};

/// Decodes hex with spaces for readability.
pub fn hex(text: &str) -> Vec<u8> {
    hex::decode(text.replace(' ', "")).unwrap()
}

/// The system ID of the 02 worked example.
pub const SYSTEM: SystemId = SystemId([
    0x3b, 0x1f, 0x6c, 0x2e, 0x8d, 0x4a, 0x4f, 0x5b, 0x9c, 0x7e, 0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f,
]);
pub const SYSTEM_HEX: &str = "3b1f6c2e8d4a4f5b9c7e0a1b2c3d4e5f";

/// Device 1 (the master in most tests) and device 2.
pub const MASTER: DeviceId = DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x01]);
pub const DEVICE: DeviceId = DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x02]);

pub const MASTER_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5141);
pub const DEVICE_ADDR: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 20), 5141);

/// The system key 00 01 02 ... 1f.
pub fn system_key() -> SystemKey {
    SystemKey::from_bytes(core::array::from_fn(|i| u8::try_from(i).unwrap()))
}

pub fn at_ms(ms: u64) -> Instant {
    Instant::from_nanos(ms * 1_000_000)
}

pub fn info() -> DeviceInfo {
    DeviceInfo {
        name: "Q".into(),
        model: "M".into(),
        firmware: "1".into(),
    }
}

/// A master-capable hardware device at 96 kHz.
pub fn capabilities() -> Capabilities {
    Capabilities {
        latency_class: LatencyClass::Hardware,
        master_capable: true,
        sample_rates: vec![SampleRate::Hz96000],
        packet_times: vec![PacketTime::N3],
        max_tx_flows: 32,
        max_rx_flows: 32,
        ab: true,
        max_unicast_destinations: 4,
        protected_receive: false,
        protected_send: false,
    }
}

pub fn addresses() -> DeviceAddresses {
    DeviceAddresses {
        a: Interface {
            address: Ipv4Addr::new(192, 168, 1, 10),
            prefix: 24,
        },
        b: None,
        control_port: 5141,
        media_port: 5140,
        product_port: 5142,
    }
}

/// CBOR of [`info`], [`capabilities`] and [`addresses`].
pub const INFO_HEX: &str = "a3 00 61 51 01 61 4d 02 61 31";
pub const CAPABILITIES_HEX: &str =
    "a8 00 00 01 f5 02 81 1a 00017700 03 81 03 04 18 20 05 18 20 06 f5 07 04";
pub const ADDRESSES_HEX: &str = "a4 00 82 44 c0a8010a 18 18 02 19 1415 03 19 1414 04 19 1416";
