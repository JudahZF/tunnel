//! Argument parsers.

use std::net::SocketAddrV4;
use std::num::NonZeroU16;

use tunnel_types::{DeviceId, Dscp, EndpointId, Interface, MulticastRange, SampleRate, SinkGrant};

/// An endpoint of `tunnel run`: `label:channels` or `label:channels:uuid`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndpointArg {
    /// The label (`endpoint-decl` key 3).
    pub label: String,
    /// The channel count, at least 1.
    pub channels: NonZeroU16,
    /// The endpoint ID. `None`: `tunnel run` makes a `UUIDv7`.
    pub id: Option<EndpointId>,
}

/// Splits `text` at its last `/`: an address and a prefix length.
fn address_and_prefix(text: &str) -> Result<(std::net::Ipv4Addr, u8), String> {
    let (address, prefix) = text
        .rsplit_once('/')
        .ok_or_else(|| format!("{text}: expected address/prefix"))?;
    let address = address
        .parse()
        .map_err(|error| format!("{address}: {error}"))?;
    let prefix = prefix
        .parse()
        .map_err(|error| format!("{prefix}: {error}"))?;
    Ok((address, prefix))
}

pub fn parse_interface(text: &str) -> Result<Interface, String> {
    let (address, prefix) = address_and_prefix(text)?;
    if prefix > 32 {
        return Err(format!("{text}: the prefix must be 0 to 32"));
    }
    Ok(Interface { address, prefix })
}

/// A media multicast range inside 239.0.0.0/8 with a prefix of 8 to 30
/// (`system-config` key 2, [ROUTE-67]).
pub fn parse_multicast_range(text: &str) -> Result<MulticastRange, String> {
    let (base, prefix) = address_and_prefix(text)?;
    let range = MulticastRange { base, prefix };
    if !(8..=30).contains(&prefix) || base.octets()[0] != 239 {
        return Err(format!(
            "{text}: expected a range in 239.0.0.0/8 with a prefix of 8 to 30"
        ));
    }
    Ok(range)
}

/// The control address of another device or of the master. Not loopback:
/// a device drops every control datagram from 127.0.0.0/8 but
/// `CreateSystem` ([CTL-01]), so a request to a loopback address never gets
/// an answer.
pub fn parse_control_address(text: &str) -> Result<SocketAddrV4, String> {
    let address: SocketAddrV4 = text.parse().map_err(|error| format!("{text}: {error}"))?;
    if address.ip().is_loopback() {
        return Err(format!(
            "{text}: a device takes only CreateSystem on loopback (CTL-01); use its path A address"
        ));
    }
    Ok(address)
}

pub fn parse_device_id(text: &str) -> Result<DeviceId, String> {
    let bytes = hex::decode(text).map_err(|error| format!("{text}: {error}"))?;
    DeviceId::try_from(bytes.as_slice()).map_err(|_| format!("{text}: expected 16 hex digits"))
}

pub fn parse_endpoint_id(text: &str) -> Result<EndpointId, String> {
    let uuid = uuid::Uuid::parse_str(text).map_err(|error| format!("{text}: {error}"))?;
    Ok(EndpointId(uuid.into_bytes()))
}

pub fn parse_rate(text: &str) -> Result<SampleRate, String> {
    text.parse()
        .ok()
        .and_then(SampleRate::from_hz)
        .ok_or_else(|| format!("{text}: expected 48000 or 96000"))
}

pub fn parse_dscp(text: &str) -> Result<Dscp, String> {
    text.parse()
        .ok()
        .and_then(Dscp::new)
        .ok_or_else(|| format!("{text}: expected a DSCP from 0 to 63"))
}

/// A route policy grant ([ROUTE-76]): `SOURCE=SINK` with two endpoint
/// UUIDs, or `SOURCE=DEVICE` with a device ID of 16 hex digits. The two
/// forms cannot be confused: a device ID is not a UUID.
pub fn parse_grant(text: &str) -> Result<(EndpointId, SinkGrant), String> {
    let (source, sink) = text
        .split_once('=')
        .ok_or_else(|| format!("{text}: expected SOURCE=SINK or SOURCE=DEVICE"))?;
    let grant = match parse_device_id(sink) {
        Ok(device) => SinkGrant::Device(device),
        Err(_) => SinkGrant::Endpoint(parse_endpoint_id(sink)?),
    };
    Ok((parse_endpoint_id(source)?, grant))
}

/// `label:channels` or `label:channels:uuid`. The label may hold `:`; the
/// channel count and the UUID are read from the end.
pub fn parse_endpoint(text: &str) -> Result<EndpointArg, String> {
    let expected = || format!("{text}: expected label:channels or label:channels:uuid");
    let (head, last) = text.rsplit_once(':').ok_or_else(expected)?;
    let (label, channels, id) = if let Ok(channels) = last.parse() {
        (head, channels, None)
    } else {
        let (label, channels) = head.rsplit_once(':').ok_or_else(expected)?;
        let channels = channels.parse().map_err(|_| expected())?;
        (label, channels, Some(parse_endpoint_id(last)?))
    };
    if label.is_empty() || label.len() > 64 {
        return Err(format!("{text}: the label must have 1 to 64 bytes"));
    }
    Ok(EndpointArg {
        label: label.to_owned(),
        channels,
        id,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The endpoint grammar of `tunnel run`: an optional UUID at the end,
    /// and a label that may hold `:`.
    #[test]
    fn endpoint_arguments() {
        let uuid = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f6071";
        let channels = NonZeroU16::new(8).unwrap();
        assert_eq!(
            parse_endpoint("mic:8"),
            Ok(EndpointArg {
                label: "mic".into(),
                channels,
                id: None
            })
        );
        assert_eq!(
            parse_endpoint(&format!("desk:L:8:{uuid}")),
            Ok(EndpointArg {
                label: "desk:L".into(),
                channels,
                id: Some(parse_endpoint_id(uuid).unwrap())
            })
        );
        for bad in ["mic", "mic:0", ":8", "mic:8:not-a-uuid"] {
            assert!(parse_endpoint(bad).is_err(), "{bad}");
        }
    }

    /// The grant grammar of `tunnel route-policy set`: the sink side is a
    /// device ID or an endpoint UUID.
    #[test]
    fn grant_arguments() {
        let source = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f6071";
        let sink = "0192b3c4-d5e6-7f80-9a1b-2c3d4e5f6072";
        let id = |text| parse_endpoint_id(text).unwrap();
        assert_eq!(
            parse_grant(&format!("{source}={sink}")),
            Ok((id(source), SinkGrant::Endpoint(id(sink))))
        );
        assert_eq!(
            parse_grant(&format!("{source}=020000fffe000002")),
            Ok((
                id(source),
                SinkGrant::Device(parse_device_id("020000fffe000002").unwrap())
            ))
        );
        for bad in [source, "x=020000fffe000002", &format!("{source}=0200")] {
            assert!(parse_grant(bad).is_err(), "{bad}");
        }
    }
}
