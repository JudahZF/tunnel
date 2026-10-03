//! Device ports.

use tunnel_types::constants::{
    CONTROL_PORT, MEDIA_PORT, PRODUCT_PORT, PTP_EVENT_PORT, PTP_GENERAL_PORT,
};

/// The UDP ports of one device. Every port is configurable (README,
/// Constants; [CTL-01]), so tests can run devices without privileges.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Ports {
    /// Control datagrams ([CTL-01]); also the mDNS service port ([DISC-01]).
    pub control: u16,
    /// Media datagrams (01 section 1).
    pub media: u16,
    /// Product channel datagrams ([PROD-01]).
    pub product: u16,
    /// PTP event messages: Sync and `Delay_Req` (02 section 4).
    pub ptp_event: u16,
    /// PTP general messages: Announce, `Follow_Up` and `Delay_Resp`.
    pub ptp_general: u16,
}

impl Default for Ports {
    /// The development values of README, Constants: 5141, 5140, 5142, 319
    /// and 320.
    fn default() -> Self {
        Self {
            control: CONTROL_PORT,
            media: MEDIA_PORT,
            product: PRODUCT_PORT,
            ptp_event: PTP_EVENT_PORT,
            ptp_general: PTP_GENERAL_PORT,
        }
    }
}
