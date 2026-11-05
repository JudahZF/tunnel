//! Protocol-wide constants (README, "Constants" and "Versions").
//!
//! Ports are development values. Implementations MUST let users configure
//! them. Values that are defaults of a `system-config` key are defaults only;
//! the committed `system-config` wins ([NET-04]).

use core::net::Ipv4Addr;
use core::num::NonZeroU8;
use core::time::Duration;

use crate::config::{Dscp, MulticastRange};

// ------------------------------------------------------------------ versions

/// Media header version (01 section 2, [WIRE-07]).
pub const MEDIA_VERSION: u8 = 0;
/// Control envelope version (04 section 2.1).
pub const CONTROL_VERSION: u8 = 0;
/// Product channel version (07, `product-envelope` key 0).
pub const PRODUCT_VERSION: u8 = 0;

// ------------------------------------------------------------------ ports and addresses

/// Media UDP port.
pub const MEDIA_PORT: u16 = 5140;
/// Control UDP port. The mDNS service also uses it.
pub const CONTROL_PORT: u16 = 5141;
/// Product channel UDP port.
pub const PRODUCT_PORT: u16 = 5142;
/// PTP event message UDP port.
pub const PTP_EVENT_PORT: u16 = 319;
/// PTP general message UDP port.
pub const PTP_GENERAL_PORT: u16 = 320;
/// PTP multicast group for Announce, Sync and `Follow_Up`.
pub const PTP_MULTICAST_GROUP: Ipv4Addr = Ipv4Addr::new(224, 0, 1, 129);
/// The mDNS/DNS-SD service type (DISC-01).
pub const MDNS_SERVICE: &str = "_tunnel._udp";
/// Default media multicast range, 239.84.0.0/16 (`system-config` key 2).
pub const MEDIA_MULTICAST_RANGE_DEFAULT: MulticastRange = MulticastRange {
    base: Ipv4Addr::new(239, 84, 0, 0),
    prefix: 16,
};

// ------------------------------------------------------------------ PTP

/// Default PTP domainNumber. Set at system creation, fixed for the life of
/// the system.
pub const PTP_DOMAIN_DEFAULT: u8 = 84;
/// Largest PTP domainNumber that Tunnel allows (02 section 4).
pub const PTP_DOMAIN_MAX: u8 = 127;
/// Default PTP multicast TTL (`system-config` key 6).
pub const PTP_MULTICAST_TTL_DEFAULT: NonZeroU8 = NonZeroU8::MIN;
/// `logSyncInterval`: 2^-3 s.
pub const LOG_SYNC_INTERVAL: i8 = -3;
/// `logAnnounceInterval`: 2^-2 s.
pub const LOG_ANNOUNCE_INTERVAL: i8 = -2;
/// `logMinDelayReqInterval`: 2^-3 s.
pub const LOG_MIN_DELAY_REQ_INTERVAL: i8 = -3;
/// `announceReceiptTimeout`, in announce intervals.
pub const ANNOUNCE_RECEIPT_TIMEOUT: u8 = 3;
/// Sync interval, 2^-3 s.
pub const SYNC_INTERVAL: Duration = Duration::from_millis(125);
/// A master sends each Sync up to this long after its point on the
/// [`SYNC_INTERVAL`] grid, uniformly at random ([TIME-53]).
pub const SYNC_DITHER: Duration = Duration::from_millis(1);
/// Announce interval, 2^-2 s.
pub const ANNOUNCE_INTERVAL: Duration = Duration::from_millis(250);
/// Listen before claim, `T_listen` ([TIME-26]).
pub const T_LISTEN: Duration = Duration::from_secs(1);
/// Claim settle time, `T_settle` (02 section 7.3).
pub const T_SETTLE: Duration = Duration::from_secs(1);
/// Tunnel Announce TLV `tlvType`: `ORGANIZATION_EXTENSION_DO_NOT_PROPAGATE`.
pub const ANNOUNCE_TLV_TYPE: u16 = 0x8000;
/// Tunnel Announce TLV `organizationId`. A placeholder until a CID is
/// registered (02 section 6.1).
pub const ANNOUNCE_TLV_ORGANIZATION_ID: [u8; 3] = [0x0a, 0x54, 0x4e];
/// Tunnel Announce TLV `organizationSubType`: Tunnel Announce TLV, version 0.
pub const ANNOUNCE_TLV_ORGANIZATION_SUBTYPE: [u8; 3] = [0x00, 0x00, 0x01];

// ------------------------------------------------------------------ DSCP

/// Default DSCP of PTP event and general messages, 46 (EF)
/// (`system-config` key 3).
pub const DSCP_PTP_DEFAULT: Dscp = Dscp::EF;
/// Default DSCP of media, 34 (AF41) (`system-config` key 4).
pub const DSCP_MEDIA_DEFAULT: Dscp = Dscp::AF41;
/// Default DSCP of control and product datagrams, 0 (`system-config` key 5).
pub const DSCP_CONTROL_DEFAULT: Dscp = Dscp::CS0;

// ------------------------------------------------------------------ sizes

/// Media header length in bytes (01 section 2).
pub const MEDIA_HEADER_LEN: usize = 16;
/// Bytes per sample: 24-bit two's complement ([WIRE-12]).
pub const BYTES_PER_SAMPLE: usize = 3;
/// Largest IPv4 packet of a media flow, in bytes (01 section 4).
pub const MAX_IPV4_PACKET: usize = 1500;
/// Largest media payload: 1500 − 20 (IPv4) − 8 (UDP) − 16 (media header).
pub const MAX_MEDIA_PAYLOAD: usize = 1456;
/// Largest control or product datagram, in bytes of UDP payload, tag
/// included ([CTL-04]).
pub const MAX_CONTROL_DATAGRAM: usize = 1400;
/// Largest data part of one Chunk or Stage chunk, in bytes ([CTL-39]).
pub const MAX_CHUNK_DATA: usize = 1024;
/// Largest product message, in bytes.
pub const MAX_PRODUCT_MESSAGE: usize = 65_536;
/// Product fragment size, in bytes.
pub const PRODUCT_FRAGMENT_SIZE: usize = 1024;
/// Product window: messages in flight per lane.
pub const PRODUCT_WINDOW_MESSAGES: usize = 8;
/// Product window: bytes in flight per lane.
pub const PRODUCT_WINDOW_BYTES: usize = 65_536;
/// Most rules of a route policy ([ROUTE-78]).
pub const MAX_POLICY_RULES: usize = 256;
/// Most grants of a route policy, over all its rules ([ROUTE-78]).
pub const MAX_POLICY_GRANTS: usize = 1024;
/// System key length in bytes.
pub const SYSTEM_KEY_LEN: usize = 32;
/// HMAC tag length in bytes: HMAC-SHA256 truncated to the first 16 bytes.
pub const TAG_LEN: usize = 16;

// ------------------------------------------------------------------ commit

/// Commit media times are multiples of 24 samples ([TIME-04]).
pub const COMMIT_ALIGNMENT: u64 = 24;
/// Commit lead when every affected device is hardware class ([ROUTE-49]).
pub const COMMIT_LEAD_HARDWARE: Duration = Duration::from_millis(150);
/// Commit lead when an affected device is host class ([ROUTE-49]).
pub const COMMIT_LEAD_HOST: Duration = Duration::from_millis(250);

// ------------------------------------------------------------------ protected flows

/// Most protected groups of a system ([ROUTE-85]).
pub const MAX_PROTECT_GROUPS: usize = 64;
/// A receiver arms a group again at the latest this long after T (03
/// AB-30): the system rate in samples.
pub const PROTECT_REARM: Duration = Duration::from_secs(1);
/// A receiver raises the split-mix alarm this long after it cut a group by
/// itself with no `ProtectSwitch` with side backup (03 AB-33).
pub const SPLIT_MIX_TIME: Duration = Duration::from_secs(1);
/// The master ignores a device's Status side for a group this long after
/// its last `ProtectSwitch` for the group to the device ([ROUTE-91]).
pub const PROTECT_HOLD_OFF: Duration = Duration::from_secs(2);
