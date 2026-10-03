//! Per-system settings (08-network.md section 3; `system-config` in
//! `cddl/control.cddl`).

use core::net::Ipv4Addr;
use core::num::NonZeroU8;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::common::LatencyClass;
use crate::constants::{
    DSCP_CONTROL_DEFAULT, DSCP_MEDIA_DEFAULT, DSCP_PTP_DEFAULT, MEDIA_MULTICAST_RANGE_DEFAULT,
    PTP_MULTICAST_TTL_DEFAULT,
};
use crate::time::SampleRate;

/// A DSCP value, 0 to 63. CDDL `0..63`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Dscp(u8);

impl Dscp {
    /// Class selector 0, best effort.
    pub const CS0: Self = Self(0);
    /// Assured forwarding 41.
    pub const AF41: Self = Self(34);
    /// Expedited forwarding.
    pub const EF: Self = Self(46);

    /// Returns the DSCP with this value, or `None` above 63.
    pub const fn new(value: u8) -> Option<Self> {
        if value <= 63 { Some(Self(value)) } else { None }
    }

    /// Returns the DSCP value.
    pub const fn get(self) -> u8 {
        self.0
    }

    /// Returns the IPv4 TOS byte: the DSCP with ECN 0 (Not-ECT). With
    /// [`Dscp::AF41`] this is `0x88` ([WIRE-04]).
    pub const fn tos(self) -> u8 {
        self.0 << 2
    }
}

impl<C> Encode<C> for Dscp {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.u8(self.0)?.ok()
    }
}

impl<'b, C> Decode<'b, C> for Dscp {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        Self::new(d.u8()?).ok_or_else(|| decode::Error::message("DSCP is above 63").at(position))
    }
}

/// Returns the network mask of an IPv4 prefix length. Lengths above 32 act
/// as 32.
pub(crate) fn prefix_mask(prefix: u8) -> u32 {
    u32::MAX
        .checked_shl(32 - u32::from(prefix.min(32)))
        .unwrap_or(0)
}

/// The media multicast range. CDDL `[base: ipv4, prefix: 8..30]`
/// (`system-config` key 2).
///
/// Decoding enforces the prefix range 8 to 30. The rule "inside
/// 239.0.0.0/8" is a semantic check of the master ([ROUTE-67]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct MulticastRange {
    /// The base address.
    pub base: Ipv4Addr,
    /// The prefix length, 8 to 30.
    pub prefix: u8,
}

impl MulticastRange {
    /// Returns true when `address` is in the range.
    pub fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = prefix_mask(self.prefix);
        u32::from(address) & mask == u32::from(self.base) & mask
    }

    /// Returns the first address of the range. The master never assigns it
    /// ([ROUTE-45]).
    pub fn first(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.base) & prefix_mask(self.prefix))
    }

    /// Returns the last address of the range. The master never assigns it
    /// ([ROUTE-45]).
    pub fn last(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.base) | !prefix_mask(self.prefix))
    }
}

impl<C> Encode<C> for MulticastRange {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(2)?
            .encode_with(self.base, ctx)?
            .u8(self.prefix)?
            .ok()
    }
}

impl<'b, C> Decode<'b, C> for MulticastRange {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let (base, prefix) = <(Ipv4Addr, u8)>::decode(d, ctx)?;
        if (8..=30).contains(&prefix) {
            Ok(Self { base, prefix })
        } else {
            Err(decode::Error::message("multicast prefix is not 8 to 30"))
        }
    }
}

/// Per-system settings. CDDL `system-config`.
///
/// Every device uses the values of its committed table ([NET-04]). Key 7 is
/// encoded only when true, because absent means false.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct SystemConfig {
    /// Key 0: declared latency of hardware-class flows, in samples.
    #[n(0)]
    pub latency_hardware: u32,
    /// Key 1: declared latency of host-class flows, in samples.
    #[n(1)]
    pub latency_host: u32,
    /// Key 2: media multicast range.
    #[n(2)]
    pub multicast_range: MulticastRange,
    /// Key 3: DSCP of PTP event and general messages.
    #[n(3)]
    pub dscp_ptp: Dscp,
    /// Key 4: DSCP of media.
    #[n(4)]
    pub dscp_media: Dscp,
    /// Key 5: DSCP of control and product datagrams.
    #[n(5)]
    pub dscp_control: Dscp,
    /// Key 6: PTP multicast TTL, 1 to 255.
    #[n(6)]
    pub ptp_ttl: NonZeroU8,
    /// Key 7: every path has E2E transparent clocks or direct cables
    /// (02 section 8).
    #[cbor(n(7), default, skip_if = "is_false")]
    pub transparent_clocks: bool,
}

/// `skip_if` predicate of [`SystemConfig::transparent_clocks`].
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "minicbor skip_if signature"
)]
fn is_false(value: &bool) -> bool {
    !*value
}

impl SystemConfig {
    /// Returns the defaults for a system at `rate` (README, "Constants"; 08
    /// section 3). Implements the latencies of [ROUTE-40]: hardware 16
    /// samples at 96 kHz or 8 at 48 kHz; host 144 or 72.
    pub const fn defaults(rate: SampleRate) -> Self {
        let (latency_hardware, latency_host) = match rate {
            SampleRate::Hz48000 => (8, 72),
            SampleRate::Hz96000 => (16, 144),
        };
        Self {
            latency_hardware,
            latency_host,
            multicast_range: MEDIA_MULTICAST_RANGE_DEFAULT,
            dscp_ptp: DSCP_PTP_DEFAULT,
            dscp_media: DSCP_MEDIA_DEFAULT,
            dscp_control: DSCP_CONTROL_DEFAULT,
            ptp_ttl: PTP_MULTICAST_TTL_DEFAULT,
            transparent_clocks: false,
        }
    }

    /// Returns the declared latency of `class` in samples: key 0 or key 1
    /// ([ROUTE-40]).
    pub const fn latency(&self, class: LatencyClass) -> u32 {
        match class {
            LatencyClass::Hardware => self.latency_hardware,
            LatencyClass::Host => self.latency_host,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor::{self, CborError};

    fn bytes(hex: &str) -> alloc::vec::Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    /// The defaults at 96 kHz: {0: 16, 1: 144, 2: [h'ef540000', 16], 3: 46,
    /// 4: 34, 5: 0, 6: 1}. Key 7 is absent.
    const DEFAULTS_96K: &str = "a7 0010 011890 0282 44ef540000 10 03182e 041822 0500 0601";

    #[test]
    fn defaults_bytes() {
        let config = SystemConfig::defaults(SampleRate::Hz96000);
        assert_eq!(cbor::encode(&config), bytes(DEFAULTS_96K));
        assert_eq!(cbor::decode(&bytes(DEFAULTS_96K)), Ok(config));
        assert_eq!(
            SystemConfig::defaults(SampleRate::Hz48000).latency(LatencyClass::Host),
            72
        );
    }

    #[test]
    fn transparent_clocks_key() {
        let config = SystemConfig {
            transparent_clocks: true,
            ..SystemConfig::defaults(SampleRate::Hz96000)
        };
        let encoded = cbor::encode(&config);
        assert_eq!(
            encoded,
            bytes("a8 0010 011890 0282 44ef540000 10 03182e 041822 0500 0601 07f5")
        );
        assert_eq!(cbor::decode(&encoded), Ok(config));
        // An explicit `7: false` decodes as the default.
        let explicit_false =
            bytes("a8 0010 011890 0282 44ef540000 10 03182e 041822 0500 0601 07f4");
        assert_eq!(
            cbor::decode(&explicit_false),
            Ok(SystemConfig::defaults(SampleRate::Hz96000))
        );
    }

    #[test]
    fn ranges_are_enforced() {
        // DSCP 64, TTL 0 and prefix 31.
        for hex in [
            "a7 0010 011890 0282 44ef540000 10 031840 041822 0500 0601",
            "a7 0010 011890 0282 44ef540000 10 03182e 041822 0500 0600",
            "a7 0010 011890 0282 44ef540000 181f 03182e 041822 0500 0601",
        ] {
            assert_eq!(
                cbor::decode::<SystemConfig>(&bytes(hex)),
                Err(CborError::Malformed)
            );
        }
    }

    #[test]
    fn multicast_range_bounds() {
        let range = MEDIA_MULTICAST_RANGE_DEFAULT;
        assert_eq!(range.first(), Ipv4Addr::new(239, 84, 0, 0));
        assert_eq!(range.last(), Ipv4Addr::new(239, 84, 255, 255));
        assert!(range.contains(Ipv4Addr::new(239, 84, 7, 1)));
        assert!(!range.contains(Ipv4Addr::new(239, 85, 0, 1)));
        assert_eq!(Dscp::AF41.tos(), 0x88);
    }
}
