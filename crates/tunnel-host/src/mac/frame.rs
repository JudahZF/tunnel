//! The PTP event rule of `tunnel_mac_parse` on a whole Ethernet frame
//! (destination MAC first, no FCS). The MAC makes a timestamp record for
//! exactly the frames that [`event_key`] returns a key for, so the driver
//! knows which frames must have one.

use tunnel_ptp::PortIdentity;
use tunnel_types::DeviceId;

/// UDP port of PTP event messages (02 section 4).
pub const PTP_EVENT_PORT: u16 = 319;

/// The PTP fields that the MAC captures from an event message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EventKey {
    /// messageType: 0 Sync, 1 `Delay_Req`, 2 `Pdelay_Req`, 3 `Pdelay_Resp`.
    pub message_type: u8,
    /// sequenceId.
    pub sequence_id: u16,
    /// sourcePortIdentity.
    pub source: PortIdentity,
}

impl EventKey {
    /// The key of a PTP message (the UDP payload), or `None` when it is not
    /// a version 2 event message. The PTP driver uses this on datagrams;
    /// it is the same rule as on frames.
    pub fn of_message(message: &[u8]) -> Option<Self> {
        // The MAC decides after sequenceId (bytes 30 and 31).
        let header = message.get(..32)?;
        let message_type = header[0] & 0x0f;
        if header[1] & 0x0f != 2 || message_type > 3 {
            return None;
        }
        let mut clock = [0; 8];
        clock.copy_from_slice(&header[20..28]);
        Some(Self {
            message_type,
            sequence_id: u16::from_be_bytes([header[30], header[31]]),
            source: PortIdentity {
                clock: DeviceId(clock),
                port: u16::from_be_bytes([header[28], header[29]]),
            },
        })
    }
}

/// The key of a frame that the MAC timestamps: Ethernet II, one optional
/// 802.1Q tag, IPv4 with IHL 5, UDP, not fragmented, destination port 319,
/// a version 2 event message (`tunnel_mac_parse`).
pub fn event_key(frame: &[u8]) -> Option<EventKey> {
    let mut ip = 14;
    let mut ether_type = u16::from_be_bytes([*frame.get(12)?, *frame.get(13)?]);
    if ether_type == 0x8100 {
        ether_type = u16::from_be_bytes([*frame.get(16)?, *frame.get(17)?]);
        ip = 18;
    }
    let header = frame.get(ip..ip + 28)?;
    let fragment = u16::from_be_bytes([header[6], header[7]]);
    let udp_port = u16::from_be_bytes([header[22], header[23]]);
    if ether_type != 0x0800
        || header[0] != 0x45
        || header[9] != 17
        || fragment & 0x3fff != 0
        || udp_port != PTP_EVENT_PORT
    {
        return None;
    }
    EventKey::of_message(frame.get(ip + 28..)?)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// An Ethernet/IPv4/UDP frame to `port` with `payload`, 60 bytes at
    /// least. Checksums are not used by the rule.
    pub(crate) fn udp_frame(tag: Option<u16>, port: u16, payload: &[u8]) -> Vec<u8> {
        let mut frame = vec![0x01, 0x00, 0x5e, 0x00, 0x01, 0x81, 0x02, 0, 0, 0, 0, 1];
        if let Some(tag) = tag {
            frame.extend_from_slice(&[0x81, 0x00]);
            frame.extend_from_slice(&tag.to_be_bytes());
        }
        frame.extend_from_slice(&[0x08, 0x00, 0x45, 0xb8]);
        let total = u16::try_from(28 + payload.len()).unwrap();
        frame.extend_from_slice(&total.to_be_bytes());
        frame.extend_from_slice(&[0, 0, 0x40, 0, 1, 17, 0, 0, 192, 168, 1, 2, 224, 0, 1, 129]);
        frame.extend_from_slice(&320_u16.to_be_bytes());
        frame.extend_from_slice(&port.to_be_bytes());
        frame.extend_from_slice(&u16::try_from(8 + payload.len()).unwrap().to_be_bytes());
        frame.extend_from_slice(&[0, 0]);
        frame.extend_from_slice(payload);
        frame.resize(frame.len().max(60), 0);
        frame
    }

    /// A 44-byte PTP message header and body.
    pub(crate) fn ptp_message(
        message_type: u8,
        version: u8,
        sequence_id: u16,
        clock: u64,
    ) -> Vec<u8> {
        let mut message = vec![message_type, 0x10 | version, 0, 44, 84, 0, 0, 0];
        message.extend_from_slice(&[0; 12]);
        message.extend_from_slice(&clock.to_be_bytes());
        message.extend_from_slice(&1_u16.to_be_bytes());
        message.extend_from_slice(&sequence_id.to_be_bytes());
        message.extend_from_slice(&[0, 0xfd]);
        message.resize(44, 0);
        message
    }

    #[test]
    fn keys_event_messages_like_the_mac() {
        let sync = ptp_message(0, 2, 0x1234, 0x0011_2233_4455_6677);
        let key = EventKey {
            message_type: 0,
            sequence_id: 0x1234,
            source: PortIdentity {
                clock: DeviceId([0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77]),
                port: 1,
            },
        };
        assert_eq!(event_key(&udp_frame(None, 319, &sync)), Some(key));
        assert_eq!(event_key(&udp_frame(Some(5), 319, &sync)), Some(key));
        assert_eq!(EventKey::of_message(&sync), Some(key));
        // Not timestamped: the general port, a general message, versionPTP 1.
        assert_eq!(event_key(&udp_frame(None, 320, &sync)), None);
        assert_eq!(
            event_key(&udp_frame(None, 319, &ptp_message(8, 2, 1, 1))),
            None
        );
        assert_eq!(
            event_key(&udp_frame(None, 319, &ptp_message(11, 2, 1, 1))),
            None
        );
        assert_eq!(
            event_key(&udp_frame(None, 319, &ptp_message(1, 1, 1, 1))),
            None
        );
        // Not IPv4/UDP as the MAC requires: a fragment, IP options, TCP.
        let mut fragment = udp_frame(None, 319, &sync);
        fragment[20] = 0x20;
        assert_eq!(event_key(&fragment), None);
        let mut options = udp_frame(None, 319, &sync);
        options[14] = 0x46;
        assert_eq!(event_key(&options), None);
        let mut tcp = udp_frame(None, 319, &sync);
        tcp[23] = 6;
        assert_eq!(event_key(&tcp), None);
        // A frame that ends inside sequenceId, and one that ends after it.
        let frame = udp_frame(None, 319, &sync);
        assert_eq!(event_key(&frame[..14 + 28 + 31]), None);
        assert_eq!(event_key(&frame[..14 + 28 + 32]), Some(key));
    }
}
