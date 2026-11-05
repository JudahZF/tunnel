//! Records of `cddl/common.cddl`: classes, channels, routes, endpoints,
//! capabilities and flow halves.

use alloc::string::String;
use alloc::vec::Vec;
use core::net::{Ipv4Addr, SocketAddrV4};
use core::time::Duration;

use minicbor::{Decode, Encode};

use crate::id::{DeviceId, EndpointId, FlowId, Generation};
use crate::protect::ProtectRef;
use crate::time::{PacketTime, SampleRate};

/// Latency class of a device or a flow. CDDL `latency-class`.
///
/// `Ord` is the class order of ROUTE-36: hardware before host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(index_only)]
pub enum LatencyClass {
    /// MAC timestamps, one-way latency under 0.25 ms.
    #[n(0)]
    Hardware,
    /// Software timestamps, one-way latency under 2 ms.
    #[n(1)]
    Host,
}

impl LatencyClass {
    /// Returns the PTP accuracy bound A of the class (02 section 8,
    /// [TIME-32]). `transparent_clocks` is `system-config` key 7.
    pub const fn accuracy_bound(self, transparent_clocks: bool) -> Duration {
        match (self, transparent_clocks) {
            (Self::Hardware, true) => Duration::from_nanos(500),
            (Self::Hardware, false) => Duration::from_micros(5),
            (Self::Host, _) => Duration::from_micros(100),
        }
    }

    /// Returns the PTP step threshold S of the class (02 sections 7.3 and 8,
    /// [TIME-34]). `transparent_clocks` is `system-config` key 7.
    pub const fn step_threshold(self, transparent_clocks: bool) -> Duration {
        match (self, transparent_clocks) {
            (Self::Hardware, true) => Duration::from_micros(10),
            (Self::Hardware, false) => Duration::from_micros(50),
            (Self::Host, _) => Duration::from_millis(1),
        }
    }
}

/// One of the two independent networks. Path A always exists. CDDL `path`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(index_only)]
pub enum Path {
    /// Path A.
    #[n(0)]
    A,
    /// Path B.
    #[n(1)]
    B,
}

/// Whether an endpoint publishes or subscribes to channels. CDDL
/// `endpoint-kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(index_only)]
pub enum EndpointKind {
    /// A publisher of channels.
    #[n(0)]
    Source,
    /// A subscriber of channels.
    #[n(1)]
    Sink,
}

/// Clock state of 02 section 7.1, as Status reports it ([TIME-30]). CDDL
/// `clock-state`. The `off` state is never reported, so it is not here.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum ClockState {
    /// Listens before it may claim.
    #[n(0)]
    Listening,
    /// Follows a parent; offset not yet within bound A.
    #[n(1)]
    Acquiring,
    /// Follows a parent; offset within bound A.
    #[n(2)]
    Locked,
    /// Lost the parent's Sync; free-runs at the last frequency.
    #[n(3)]
    Holdover,
    /// PTP master that waits `T_settle` before it takes authority.
    #[n(4)]
    Claiming,
    /// PTP master and Tunnel master.
    #[n(5)]
    Master,
}

/// One mono channel of an endpoint. CDDL `channel-ref`:
/// `[endpoint, channel]`.
///
/// `Ord` is the channel order of ROUTE-36: endpoint ID bytes, then index.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
pub struct ChannelRef {
    /// The endpoint.
    #[n(0)]
    pub endpoint: EndpointId,
    /// The 0-based channel index within the endpoint.
    #[n(1)]
    pub channel: u16,
}

/// A connection from one source channel to one sink channel. CDDL `route`:
/// `[source, sink]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
pub struct Route {
    /// The source channel.
    #[n(0)]
    pub source: ChannelRef,
    /// The sink channel.
    #[n(1)]
    pub sink: ChannelRef,
}

/// An endpoint that a device hosts. CDDL `endpoint-decl`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct EndpointDecl {
    /// Key 0: the endpoint ID.
    #[n(0)]
    pub id: EndpointId,
    /// Key 1: source or sink.
    #[n(1)]
    pub kind: EndpointKind,
    /// Key 2: channel count, at least 1.
    #[n(2)]
    pub channel_count: u16,
    /// Key 3: label.
    #[n(3)]
    pub label: String,
    /// Key 4: channel labels, one per channel. Absent when not given.
    #[n(4)]
    pub channel_labels: Option<Vec<String>>,
}

/// What a device can do. Sent at registration. CDDL `capabilities`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "each bool is one capabilities key"
)]
pub struct Capabilities {
    /// Key 0: latency class.
    #[n(0)]
    pub latency_class: LatencyClass,
    /// Key 1: the device can be master.
    #[n(1)]
    pub master_capable: bool,
    /// Key 2: sample rates, at least one.
    #[cbor(n(2), decode_with = "crate::cbor::non_empty")]
    pub sample_rates: Vec<SampleRate>,
    /// Key 3: packet times, at least one.
    #[cbor(n(3), decode_with = "crate::cbor::non_empty")]
    pub packet_times: Vec<PacketTime>,
    /// Key 4: maximum TX flows.
    #[n(4)]
    pub max_tx_flows: u16,
    /// Key 5: maximum RX flows.
    #[n(5)]
    pub max_rx_flows: u16,
    /// Key 6: A/B redundancy supported.
    #[n(6)]
    pub ab: bool,
    /// Key 7: maximum unicast destinations per TX flow.
    #[n(7)]
    pub max_unicast_destinations: u16,
    /// Key 12: protected receive (03 section 9, [PROF-58]). Omitted when
    /// false.
    #[cbor(
        n(12),
        default,
        skip_if = "crate::protect::is_false",
        decode_with = "crate::protect::only_true"
    )]
    pub protected_receive: bool,
    /// Key 13: protected send, with sender withhold (03 AB-25, [PROF-59]).
    /// Omitted when false.
    #[cbor(
        n(13),
        default,
        skip_if = "crate::protect::is_false",
        decode_with = "crate::protect::only_true"
    )]
    pub protected_send: bool,
}

/// Where a flow is sent on each path. CDDL `destination`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct Destination {
    /// Key 0: the socket address on path A.
    #[n(0)]
    pub a: SocketAddrV4,
    /// Key 1: the socket address on path B. Present only for A/B flows.
    #[n(1)]
    pub b: Option<SocketAddrV4>,
}

/// The sender half of a flow. CDDL `flow-tx`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct FlowTx {
    /// Key 0: flow ID.
    #[n(0)]
    pub id: FlowId,
    /// Key 1: layout generation.
    #[n(1)]
    pub generation: Generation,
    /// Key 2: packet time.
    #[n(2)]
    pub packet_time: PacketTime,
    /// Key 3: the source channel at each flow position, in order. At least
    /// one.
    #[cbor(n(3), decode_with = "crate::cbor::non_empty")]
    pub channels: Vec<ChannelRef>,
    /// Key 4: one multicast group, or one or more unicast receivers.
    #[cbor(n(4), decode_with = "crate::cbor::non_empty")]
    pub destinations: Vec<Destination>,
    /// Key 5: also send on path B.
    #[n(5)]
    pub ab: bool,
    /// Key 7: a protected flow, so sender withhold applies (03 AB-25).
    /// Omitted when false.
    #[cbor(
        n(7),
        default,
        skip_if = "crate::protect::is_false",
        decode_with = "crate::protect::only_true"
    )]
    pub protected: bool,
}

/// The receiver half of a flow. CDDL `flow-rx`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct FlowRx {
    /// Key 0: flow ID.
    #[n(0)]
    pub id: FlowId,
    /// Key 1: layout generation.
    #[n(1)]
    pub generation: Generation,
    /// Key 2: packet time.
    #[n(2)]
    pub packet_time: PacketTime,
    /// Key 3: channels in the flow.
    #[n(3)]
    pub channel_count: u16,
    /// Key 4: which flow positions go to which sink channels.
    #[n(4)]
    pub map: Vec<RxMap>,
    /// Key 5: declared latency L in samples.
    #[n(5)]
    pub declared_latency: u32,
    /// Key 6: the sending device.
    #[n(6)]
    pub sender: DeviceId,
    /// Key 7: multicast group to join on path A. Multicast flows only.
    #[n(7)]
    pub group_a: Option<Ipv4Addr>,
    /// Key 8: multicast group to join on path B. Multicast A/B flows only.
    #[n(8)]
    pub group_b: Option<Ipv4Addr>,
    /// Key 10: the protected group and role of this half (03 section 9,
    /// [ROUTE-88]). Absent: not protected.
    #[n(10)]
    pub protect: Option<ProtectRef>,
}

/// One entry of an RX map: flow position to sink channel. CDDL `rx-map`:
/// `[position, sink]`.
///
/// `Ord` is the map order of ROUTE-38: position, then sink.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
pub struct RxMap {
    /// The 0-based flow position.
    #[n(0)]
    pub position: u16,
    /// The sink channel.
    #[n(1)]
    pub sink: ChannelRef,
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::cbor::{self, CborError};

    fn endpoint(last: u8) -> EndpointId {
        let mut id = [0; 16];
        id[15] = last;
        EndpointId(id)
    }

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    /// A unicast A/B TX half, checked byte by byte against `flow-tx`.
    #[test]
    fn flow_tx_bytes() {
        let flow = FlowTx {
            id: FlowId::new(42).unwrap(),
            generation: Generation(7),
            packet_time: PacketTime::N3,
            channels: vec![ChannelRef {
                endpoint: endpoint(1),
                channel: 2,
            }],
            destinations: vec![Destination {
                a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 5140),
                b: Some(SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 10), 5140)),
            }],
            ab: true,
            protected: false,
        };
        let expected = bytes(
            "a6 \
             00 18 2a \
             01 07 \
             02 03 \
             03 81 82 50 00000000000000000000000000000001 02 \
             04 81 a2 00 82 44 c0a8010a 19 1414 \
                      01 82 44 0a00000a 19 1414 \
             05 f5",
        );
        assert_eq!(cbor::encode(&flow), expected);
        assert_eq!(cbor::check_deterministic(&expected), Ok(()));
        assert_eq!(cbor::decode::<FlowTx>(&expected), Ok(flow));
    }

    /// A multicast RX half on path A only: key 8 is absent, key 7 is present.
    #[test]
    fn flow_rx_bytes() {
        let flow = FlowRx {
            id: FlowId::new(1).unwrap(),
            generation: Generation(0),
            packet_time: PacketTime::N12,
            channel_count: 2,
            map: vec![RxMap {
                position: 1,
                sink: ChannelRef {
                    endpoint: endpoint(9),
                    channel: 0,
                },
            }],
            declared_latency: 144,
            sender: DeviceId([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            group_a: Some(Ipv4Addr::new(239, 84, 0, 1)),
            group_b: None,
            protect: None,
        };
        let expected = bytes(
            "a8 \
             00 01 \
             01 00 \
             02 0c \
             03 02 \
             04 81 82 01 82 50 00000000000000000000000000000009 00 \
             05 18 90 \
             06 48 020000fffe000001 \
             07 44 ef540001",
        );
        assert_eq!(cbor::encode(&flow), expected);
        assert_eq!(cbor::decode::<FlowRx>(&expected), Ok(flow));
    }

    /// Capabilities keys 12 and 13 and `flow-tx` key 7 are `? key => true`:
    /// omitted when false, so `false` on the wire breaks the schema. A
    /// `flow-rx` key 10 decodes to its group and role.
    #[test]
    fn protected_flow_keys() {
        // {0: 0, 1: false, 2: [96000], 3: [3], 4: 1, 5: 1, 6: false, 7: 1}
        let plain = "a8 0000 01f4 02811a00017700 038103 0401 0501 06f4 0701";
        let mut capabilities = cbor::decode::<Capabilities>(&bytes(plain)).unwrap();
        assert!(!capabilities.protected_receive && !capabilities.protected_send);
        capabilities.protected_receive = true;
        capabilities.protected_send = true;
        let both = bytes("aa 0000 01f4 02811a00017700 038103 0401 0501 06f4 0701 0cf5 0df5");
        assert_eq!(cbor::encode(&capabilities), both);
        assert_eq!(cbor::decode::<Capabilities>(&both), Ok(capabilities));
        let false_12 = bytes("a9 0000 01f4 02811a00017700 038103 0401 0501 06f4 0701 0cf4");
        assert_eq!(
            cbor::decode::<Capabilities>(&false_12),
            Err(CborError::Malformed)
        );

        let rx = FlowRx {
            id: FlowId::new(1).unwrap(),
            generation: Generation(0),
            packet_time: PacketTime::N12,
            channel_count: 1,
            map: Vec::new(),
            declared_latency: 144,
            sender: DeviceId([2; 8]),
            group_a: None,
            group_b: None,
            protect: Some(crate::ProtectRef::Backup {
                group: crate::GroupId::new(9).unwrap(),
            }),
        };
        let encoded = cbor::encode(&rx);
        assert!(encoded.ends_with(&bytes("0a 82 09 01")));
        assert_eq!(cbor::decode::<FlowRx>(&encoded), Ok(rx));
    }

    /// Receivers ignore unknown keys, reject unknown enum values, and reject
    /// values that break the CDDL.
    #[test]
    fn decode_rules() {
        // {0: 0, 1: false, 2: [96000], 3: [3], 4: 1, 5: 1, 6: false, 7: 1, 99: "x"}
        let with_unknown_key =
            bytes("a9 0000 01f4 02811a00017700 038103 0401 0501 06f4 0701 1863 6178");
        let capabilities = cbor::decode::<Capabilities>(&with_unknown_key).unwrap();
        assert_eq!(capabilities.sample_rates, vec![SampleRate::Hz96000]);

        // Packet time 4, and latency class 2.
        let packet_time_4 = bytes("a8 0000 01f4 02811a00017700 038104 0401 0501 06f4 0701");
        assert_eq!(
            cbor::decode::<Capabilities>(&packet_time_4),
            Err(CborError::UnknownValue)
        );
        let class_2 = bytes("a8 0002 01f4 02811a00017700 038103 0401 0501 06f4 0701");
        assert_eq!(
            cbor::decode::<Capabilities>(&class_2),
            Err(CborError::UnknownValue)
        );

        // An empty `[+ packet-time]`.
        let no_packet_times = bytes("a8 0000 01f4 02811a00017700 0380 0401 0501 06f4 0701");
        assert_eq!(
            cbor::decode::<Capabilities>(&no_packet_times),
            Err(CborError::Malformed)
        );
    }
}
