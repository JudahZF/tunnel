//! Tunnel v0 PTP profile: messages, Tunnel Announce TLV, BMCA and the clock
//! state machine (sans-IO).
//!
//! This crate implements 02-timing.md sections 4 to 8 and 10 to 12, the two
//! ports of 03-redundancy.md section 7, and the clock role parts of
//! 05-authority-and-routing.md sections 2 to 5.
//!
//! - [`Message`]: `PTPv2` encode and decode of the common header, Announce,
//!   Sync, `Follow_Up`, `Delay_Req` and `Delay_Resp`.
//! - [`seal_announce`], [`verify_announce`] and
//!   [`AnnounceContext::validate`]: the Tunnel Announce TLV with its HMAC,
//!   and the checks of a valid Tunnel Announce ([TIME-20], [TIME-22]).
//! - [`ClockDataSet`]: the data set and its BMCA order ([TIME-16]).
//! - [`ClockMachine`]: the clock state machine of 02 section 7, with the
//!   offset filter and a PI servo. [`Profile::Open`] runs it as a clock of
//!   the IEEE 1588 default profile, such as an AES67 clock: a slave-only
//!   follower, or with [`OpenMaster`] settings a clock that is also master
//!   when no better master is on the network.
//!
//! The crate does no I/O and reads no clock. Time, timestamps and random
//! bytes are inputs. It is `no_std` with `alloc`.

#![no_std]

extern crate alloc;

mod bmca;
mod clock;
mod dataset;
mod message;
mod servo;
mod timing;
mod tlv;

pub use clock::{
    Authority, ClockAction, ClockConfig, ClockMachine, ForeignAnnounce, MessageClass,
    NotMasterCapable, OpenMaster, Output, Profile, Received, RoleRejected, StoredClock, Target,
    Transmit, TxTimestampKey,
};
pub use dataset::{
    CLOCK_ACCURACY_HARDWARE, CLOCK_ACCURACY_HOST, CLOCK_ACCURACY_UNKNOWN,
    CLOCK_CLASS_MASTER_CAPABLE, CLOCK_CLASS_SLAVE_ONLY, ClockDataSet, ClockQuality,
    OFFSET_SCALED_LOG_VARIANCE, TIME_SOURCE_INTERNAL_OSCILLATOR, accepts_priority1,
};
pub use message::{
    ANNOUNCE_LEN, Announce, Body, Correction, DELAY_RESP_LEN, DecodeError, Flags, HEADER_LEN,
    Header, LOG_INTERVAL_DELAY_REQ, MINOR_VERSION_PTP, Message, MessageType, PortIdentity, SDO_ID,
    TIMESTAMP_MESSAGE_LEN, VERSION_PTP,
};
pub use servo::FrequencyAdjust;
pub use timing::{
    DELAY_REQ_INTERVAL_MAX, DELAY_REQ_INTERVAL_MIN, FOREIGN_MASTER_THRESHOLD,
    FOREIGN_MASTER_TIME_WINDOW, LOCK_COUNT, OFFSET_WINDOW, T_ANNOUNCE_RX, T_SYNC_RX,
};
pub use tlv::{
    AnnounceContext, AnnounceError, CONTROL_ADDRESS_LEN, SealedAnnounce, TLV_LENGTH_BASE,
    TunnelTlv, VerifiedAnnounce, seal_announce, verify_announce,
};
