//! Tunnel v0 media plane: header, payload, packetiser, receive buffers and
//! A/B merge (sans-IO).
//!
//! This crate implements 01-wire-format.md, 03-redundancy.md, the media
//! timing of 02-timing.md section 9 and the clock step rule [TIME-36], the
//! deadline rules of 09-device-profiles.md, and the test pattern of
//! 10-conformance.md section 2.4.
//!
//! - [`MediaHeader`]: the 16-byte header, with typed decode errors.
//! - [`Sample`], [`PayloadShape`], [`pack`], [`unpack`]: 24-bit big-endian,
//!   sample-major payloads, and [`test_pattern`].
//! - [`check_frame_rule`], [`check_tx`], [`check_rx`]: the layout rules
//!   that a device checks at Stage.
//! - [`TxFlow`]: the packetiser of one committed `flow-tx`. It emits each
//!   packet when its last sample is in, on path A and on path B, and swaps
//!   layouts at the commit time by timestamp.
//! - [`Receiver`]: the RX flows of a device. It applies the drop rules in
//!   order, merges A/B copies by (flow ID, timestamp), counts, and presents
//!   flow sample p − L at presentation time p.
//! - [`ab_merge`]: the `ab-merge` vector operation.
//!
//! # Sans-IO
//!
//! No sockets, clocks or threads. The caller gives every time as an input:
//! the arrival time of a datagram, the media time of a block of source
//! samples, the presentation time to read, and `now` for
//! [`Receiver::advance`]. Outputs are return values and callbacks. IPv4
//! and UDP checks ([WIRE-02], [WIRE-06]) and socket options ([WIRE-01],
//! [WIRE-04], [WIRE-05]) belong to the I/O layer. While the clock is not
//! valid, the device does not call [`TxFlow::send`] and presents zeros
//! ([TIME-37]).
//!
//! # Allocation
//!
//! Memory is allocated when a flow is set up or its layout grows. The
//! per-packet paths ([`TxFlow::send_block`], [`Receiver::receive`],
//! [`Receiver::present`], [`Receiver::advance`]) do not allocate.
//!
//! A real-time thread must also not free memory ([PROF-36]). It uses the
//! two-phase API: another thread builds each change with [`PreparedRx::new`]
//! or [`PreparedTx::new`]; the real-time thread puts it in place with
//! [`Receiver::install`] or [`TxFlow::install`], in a receiver made with
//! [`Receiver::with_capacity`]. The `_retiring` methods and the installs
//! hand every object that they stop using to a callback as a [`Retired`],
//! for the other thread to drop.

#![no_std]

extern crate alloc;

mod header;
mod layout;
mod merge;
mod payload;
mod retired;
mod rx;
mod sample;
mod tx;

pub use header::{HeaderError, MEDIA_TYPE_AUDIO, MediaHeader, PATH_FLAG};
pub use layout::{FlowError, check_frame_rule, check_rx, check_tx};
pub use merge::{MERGE_BUFFER_LIMIT, MergeArrival, MergeError, MergeInput, MergeOutput, ab_merge};
pub use payload::{PayloadError, PayloadShape, pack, pack_test_pattern, test_pattern, unpack};
pub use retired::Retired;
pub use rx::{
    Arrival, BlockSamples, Disposition, FlowCounters, InternalTime, Invalid, PreparedRx, Receiver,
    ReceiverFull, RxFlow, SelectedMap, arrival_margin,
};
pub use sample::Sample;
pub use tx::{PreparedTx, TxFlow, TxPacket};
