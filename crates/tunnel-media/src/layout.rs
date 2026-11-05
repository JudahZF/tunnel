//! Flow layout checks: the frame rule, RX map references and commit times.

use alloc::vec::Vec;

use tunnel_types::{ChannelRef, ErrorCode, FlowId, FlowRx, FlowTx, MediaTime, PacketTime};

/// Why a flow layout, or a change to it, is not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FlowError {
    /// The channel count is outside 1 to ⌊1456 / (3 × N)⌋ ([WIRE-15]).
    #[error("{channels} channels break the frame rule for packet time {}", packet_time.samples())]
    ChannelCount {
        /// The packet time N.
        packet_time: PacketTime,
        /// The channel count.
        channels: usize,
    },
    /// An RX map position is not below the RX channel count.
    #[error("map position {position} is not below the channel count {channels}")]
    Position {
        /// The map position.
        position: u16,
        /// The RX channel count.
        channels: u16,
    },
    /// One RX map pairs a sink channel with two positions ([WIRE-27]).
    #[error("a sink channel is the target of two map entries")]
    DuplicateSink(ChannelRef),
    /// A TX flow sends on path B but a destination has no path B address
    /// ([AB-04]).
    #[error("an A/B flow has a destination without a path B address")]
    MissingPathB,
    /// The receiver cannot hold L + 2 × N samples per channel ([TIME-45]).
    #[error("the flow needs {required} samples per channel but the receiver holds {available}")]
    Buffer {
        /// L + 2 × N.
        required: u64,
        /// The receiver's buffer limit.
        available: u32,
    },
    /// A commit or removal time is not a multiple of 24 samples ([TIME-04]).
    #[error("media time {} is not a multiple of 24 samples", .0.0)]
    Misaligned(MediaTime),
    /// The flow is not set up.
    #[error("flow {0} is not set up")]
    UnknownFlow(FlowId),
    /// A layout for one flow was given to another flow.
    #[error("a layout of flow {actual} was given to flow {expected}")]
    WrongFlow {
        /// The flow that got the layout.
        expected: FlowId,
        /// The flow ID in the layout.
        actual: FlowId,
    },
}

impl FlowError {
    /// Returns the control error code that a device replies with when a
    /// Stage breaks this rule ([ROUTE-52]).
    pub const fn error_code(self) -> ErrorCode {
        match self {
            Self::ChannelCount { .. } | Self::Buffer { .. } => ErrorCode::Limit,
            Self::Position { .. } | Self::DuplicateSink(_) => ErrorCode::BadReference,
            Self::MissingPathB => ErrorCode::Capability,
            Self::Misaligned(_) => ErrorCode::Malformed,
            Self::UnknownFlow(_) => ErrorCode::UnknownFlow,
            Self::WrongFlow { .. } => ErrorCode::Internal,
        }
    }
}

/// Checks the frame rule: 1 to ⌊1456 / (3 × N)⌋ channels. Implements
/// [WIRE-15].
///
/// # Errors
///
/// [`FlowError::ChannelCount`] when the rule is broken.
pub fn check_frame_rule(packet_time: PacketTime, channels: usize) -> Result<(), FlowError> {
    if channels == 0 || channels > usize::from(packet_time.max_channels()) {
        Err(FlowError::ChannelCount {
            packet_time,
            channels,
        })
    } else {
        Ok(())
    }
}

/// Checks a TX layout that this crate must send: the frame rule
/// ([WIRE-15]) and a path B address in every destination of an A/B flow
/// ([AB-04]).
///
/// Device rules that need the device's state (capabilities, active
/// endpoints) are the caller's ([ROUTE-52]).
///
/// # Errors
///
/// [`FlowError::ChannelCount`] or [`FlowError::MissingPathB`].
pub fn check_tx(flow: &FlowTx) -> Result<(), FlowError> {
    check_frame_rule(flow.packet_time, flow.channels.len())?;
    if flow.ab && flow.destinations.iter().any(|d| d.b.is_none()) {
        return Err(FlowError::MissingPathB);
    }
    Ok(())
}

/// Checks an RX layout: the frame rule ([WIRE-15]), map positions below
/// the channel count, and no sink channel twice in the map ([WIRE-27],
/// within one flow).
///
/// A sink mapped by two different flows is a table rule; the caller checks
/// it ([ROUTE-52]). The buffer limit is checked by
/// [`crate::Receiver::check`].
///
/// # Errors
///
/// [`FlowError::ChannelCount`], [`FlowError::Position`] or
/// [`FlowError::DuplicateSink`].
pub fn check_rx(flow: &FlowRx) -> Result<(), FlowError> {
    check_frame_rule(flow.packet_time, usize::from(flow.channel_count))?;
    if let Some(entry) = flow.map.iter().find(|m| m.position >= flow.channel_count) {
        return Err(FlowError::Position {
            position: entry.position,
            channels: flow.channel_count,
        });
    }
    let mut sinks: Vec<ChannelRef> = flow.map.iter().map(|m| m.sink).collect();
    sinks.sort_unstable();
    match sinks.windows(2).find(|pair| pair[0] == pair[1]) {
        Some(pair) => Err(FlowError::DuplicateSink(pair[0])),
        None => Ok(()),
    }
}

/// Checks that a commit or removal time is a multiple of 24 samples
/// ([TIME-04]).
pub(crate) const fn check_commit_time(at: MediaTime) -> Result<(), FlowError> {
    if at.is_commit_aligned() {
        Ok(())
    } else {
        Err(FlowError::Misaligned(at))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use alloc::vec;

    use tunnel_types::{DeviceId, EndpointId, Generation, RxMap};

    use super::*;

    pub(crate) fn sink(channel: u16) -> ChannelRef {
        ChannelRef {
            endpoint: EndpointId([0xee; 16]),
            channel,
        }
    }

    pub(crate) fn rx_flow(
        id: u32,
        generation: u16,
        packet_time: PacketTime,
        channels: u16,
        latency: u32,
    ) -> FlowRx {
        FlowRx {
            id: FlowId::new(id).unwrap(),
            generation: Generation(generation),
            packet_time,
            channel_count: channels,
            map: (0..channels)
                .map(|p| RxMap {
                    position: p,
                    sink: sink(p),
                })
                .collect(),
            declared_latency: latency,
            sender: DeviceId([2, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            group_a: None,
            group_b: None,
            protect: None,
        }
    }

    /// The frame rule limits of 01 section 4.
    #[test]
    fn frame_rule_limits() {
        for (packet_time, max) in [
            (PacketTime::N3, 161),
            (PacketTime::N6, 80),
            (PacketTime::N12, 40),
            (PacketTime::N24, 20),
        ] {
            assert_eq!(check_frame_rule(packet_time, 1), Ok(()));
            assert_eq!(check_frame_rule(packet_time, max), Ok(()));
            assert_eq!(
                check_frame_rule(packet_time, max + 1),
                Err(FlowError::ChannelCount {
                    packet_time,
                    channels: max + 1
                })
            );
            assert!(check_frame_rule(packet_time, 0).is_err());
        }
    }

    #[test]
    fn rx_map_references() {
        let mut flow = rx_flow(1, 0, PacketTime::N12, 2, 72);
        assert_eq!(check_rx(&flow), Ok(()));
        flow.map.push(RxMap {
            position: 2,
            sink: sink(9),
        });
        assert_eq!(
            check_rx(&flow),
            Err(FlowError::Position {
                position: 2,
                channels: 2
            })
        );
        flow.map = vec![
            RxMap {
                position: 0,
                sink: sink(5),
            },
            RxMap {
                position: 1,
                sink: sink(5),
            },
        ];
        assert_eq!(check_rx(&flow), Err(FlowError::DuplicateSink(sink(5))));
        // One position to two sinks is valid ([WIRE-27]).
        flow.map = vec![
            RxMap {
                position: 0,
                sink: sink(5),
            },
            RxMap {
                position: 0,
                sink: sink(6),
            },
        ];
        assert_eq!(check_rx(&flow), Ok(()));
    }
}
