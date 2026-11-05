//! Device registration and the master's query records
//! (06-discovery-and-adoption.md section 7; 05-authority-and-routing.md
//! section 12; `cddl/control.cddl`).

use alloc::string::String;
use alloc::vec::Vec;
use core::net::Ipv4Addr;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::common::{Capabilities, EndpointDecl, FlowTx, LatencyClass};
use crate::config::{SystemConfig, prefix_mask};
use crate::id::{DeviceId, Epoch, SystemId};
use crate::status::Status;
use crate::table::{ClockRole, TableVersion};
use crate::time::SampleRate;

/// Device name, model and firmware. CDDL `device-info`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct DeviceInfo {
    /// Key 0: name, the operator label. 1 to 64 bytes of UTF-8.
    #[cbor(n(0), decode_with = "crate::cbor::text::<1, 64>")]
    pub name: String,
    /// Key 1: model. 1 to 64 bytes of UTF-8.
    #[cbor(n(1), decode_with = "crate::cbor::text::<1, 64>")]
    pub model: String,
    /// Key 2: firmware version. 1 to 32 bytes of UTF-8.
    #[cbor(n(2), decode_with = "crate::cbor::text::<1, 32>")]
    pub firmware: String,
}

/// An IPv4 interface. CDDL `interface`: `[address, prefix: 0..32]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Interface {
    /// The interface address.
    pub address: Ipv4Addr,
    /// The prefix length, 0 to 32.
    pub prefix: u8,
}

impl Interface {
    /// Returns the network address of the interface's subnet.
    pub fn network(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.address) & prefix_mask(self.prefix))
    }

    /// Returns true when both interfaces have the same prefix length and the
    /// same network address: `subnet(s, r)` of [ROUTE-36].
    pub fn same_subnet(&self, other: &Self) -> bool {
        self.prefix == other.prefix && self.network() == other.network()
    }

    /// Returns true when `address` is in the subnet of this interface. Used
    /// to find the grandmaster control address in the path A subnet
    /// ([DISC-14]).
    pub fn contains(&self, address: Ipv4Addr) -> bool {
        u32::from(address) & prefix_mask(self.prefix) == u32::from(self.network())
    }
}

impl<C> Encode<C> for Interface {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(2)?
            .encode_with(self.address, ctx)?
            .u8(self.prefix)?
            .ok()
    }
}

impl<'b, C> Decode<'b, C> for Interface {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let (address, prefix) = <(Ipv4Addr, u8)>::decode(d, ctx)?;
        if prefix <= 32 {
            Ok(Self { address, prefix })
        } else {
            Err(decode::Error::message("interface prefix is above 32"))
        }
    }
}

/// The interfaces and ports of a device. CDDL `device-addresses`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct DeviceAddresses {
    /// Key 0: path A interface.
    #[n(0)]
    pub a: Interface,
    /// Key 1: path B interface, when the device has one.
    #[n(1)]
    pub b: Option<Interface>,
    /// Key 2: control port.
    #[n(2)]
    pub control_port: u16,
    /// Key 3: media port.
    #[n(3)]
    pub media_port: u16,
    /// Key 4: product channel port.
    #[n(4)]
    pub product_port: u16,
}

/// What a device tells the master when it registers. CDDL `register`, the
/// body of the Register message ([DISC-30]).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct Registration {
    /// Key 0: device info.
    #[n(0)]
    pub info: DeviceInfo,
    /// Key 1: capabilities.
    #[n(1)]
    pub capabilities: Capabilities,
    /// Key 2: interfaces and ports.
    #[n(2)]
    pub addresses: DeviceAddresses,
    /// Key 3: config version ([DISC-31]).
    #[n(3)]
    pub config_version: u32,
    /// Key 4: number of declared endpoints.
    #[n(4)]
    pub endpoint_count: u16,
    /// Key 5: table version.
    #[n(5)]
    pub table_version: TableVersion,
}

/// Registry state of a device. CDDL `device-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum DeviceState {
    /// Sends Status.
    #[n(0)]
    Online,
    /// No Status for 3 s ([ROUTE-65]).
    #[n(1)]
    Lost,
    /// Adoption in progress.
    #[n(2)]
    Adopting,
}

/// The kind of a Query. CDDL `query-kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum QueryKind {
    /// [`SystemRecord`].
    #[n(0)]
    System,
    /// `[* DeviceRecord]`.
    #[n(1)]
    Devices,
    /// `[* EndpointRecord]`.
    #[n(2)]
    Endpoints,
    /// `[* Route]`.
    #[n(3)]
    Routes,
    /// `[* FlowRecord]`.
    #[n(4)]
    Flows,
    /// `[* TelemetryRecord]`.
    #[n(5)]
    Telemetry,
    /// [`PreflightRecord`].
    #[n(6)]
    Preflight,
    /// [`crate::RoutePolicy`] (`query-result-route-policy`).
    #[n(7)]
    RoutePolicy,
    /// `[* ProtectRecord]` (`query-result-protection`).
    #[n(8)]
    Protection,
}

/// The system. CDDL `system-record` (`query-result-system`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct SystemRecord {
    /// Key 0: system ID.
    #[n(0)]
    pub system: SystemId,
    /// Key 1: sample rate.
    #[n(1)]
    pub sample_rate: SampleRate,
    /// Key 2: the master's epoch.
    #[n(2)]
    pub epoch: Epoch,
    /// Key 3: the master.
    #[n(3)]
    pub master: DeviceId,
    /// Key 4: the backup master, if named.
    #[n(4)]
    pub backup: Option<DeviceId>,
    /// Key 5: per-system settings.
    #[n(5)]
    pub system_config: SystemConfig,
    /// Key 6: PTP domainNumber.
    #[n(6)]
    pub ptp_domain: u8,
}

/// One device of the registry. CDDL `device-record`
/// (`query-result-devices`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct DeviceRecord {
    /// Key 0: device ID.
    #[n(0)]
    pub device: DeviceId,
    /// Key 1: device info.
    #[n(1)]
    pub info: DeviceInfo,
    /// Key 2: capabilities.
    #[n(2)]
    pub capabilities: Capabilities,
    /// Key 3: interfaces and ports.
    #[n(3)]
    pub addresses: DeviceAddresses,
    /// Key 4: registry state.
    #[n(4)]
    pub state: DeviceState,
    /// Key 5: PTP priorities.
    #[n(5)]
    pub clock_role: ClockRole,
    /// Key 6: table version.
    #[n(6)]
    pub table_version: TableVersion,
}

/// One declared endpoint. CDDL `endpoint-record`
/// (`query-result-endpoints`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct EndpointRecord {
    /// Key 0: the declaration of the active host.
    #[n(0)]
    pub decl: EndpointDecl,
    /// Key 1: every device that declares the endpoint. At least one.
    #[cbor(n(1), decode_with = "crate::cbor::non_empty")]
    pub declared_by: Vec<DeviceId>,
    /// Key 2: the active host, if any.
    #[n(2)]
    pub active_host: Option<DeviceId>,
}

/// One flow. CDDL `flow-record` (`query-result-flows`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct FlowRecord {
    /// Key 0: the sender.
    #[n(0)]
    pub sender: DeviceId,
    /// Key 1: the TX half.
    #[n(1)]
    pub tx: FlowTx,
    /// Key 2: the receivers. At least one.
    #[cbor(n(2), decode_with = "crate::cbor::non_empty")]
    pub receivers: Vec<DeviceId>,
    /// Key 3: the flow's latency class.
    #[n(3)]
    pub latency_class: LatencyClass,
    /// Key 4: declared latency in samples.
    #[n(4)]
    pub declared_latency: u32,
}

/// The last Status of one device. CDDL `telemetry-record`
/// (`query-result-telemetry`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct TelemetryRecord {
    /// Key 0: the device.
    #[n(0)]
    pub device: DeviceId,
    /// Key 1: the last Status body received.
    #[n(1)]
    pub status: Status,
    /// Key 2: milliseconds since it was received.
    #[n(2)]
    pub age_ms: u32,
}

/// State of a preflight run. CDDL `preflight-state`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum PreflightState {
    /// No run in progress.
    #[n(0)]
    Idle,
    /// A run is in progress.
    #[n(1)]
    Running,
    /// The last run is done.
    #[n(2)]
    Done,
}

/// Result of one preflight check. CDDL `preflight-verdict`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
pub enum PreflightVerdict {
    /// The check passed.
    #[n(0)]
    Pass,
    /// The check found a risk.
    #[n(1)]
    Warning,
    /// The check failed.
    #[n(2)]
    Error,
}

/// One preflight check. CDDL `preflight-result`.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct PreflightResult {
    /// Key 0: check number, 1 to 8 (PF-1 to PF-8).
    #[cbor(n(0), decode_with = "crate::cbor::range_u8::<1, 8>")]
    pub check: u8,
    /// Key 1: verdict.
    #[n(1)]
    pub verdict: PreflightVerdict,
    /// Key 2: measured values, for people only. 0 to 256 bytes of UTF-8.
    #[cbor(n(2), decode_with = "crate::cbor::text::<0, 256>")]
    pub detail: String,
    /// Key 3: devices that failed the check. At least one when present.
    #[cbor(n(3), decode_with = "crate::cbor::some_non_empty")]
    pub failed: Option<Vec<DeviceId>>,
}

/// The current or last preflight run. CDDL `preflight-record`
/// (`query-result-preflight`).
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct PreflightRecord {
    /// Key 0: run number; 0 when no run has started under this master.
    #[n(0)]
    pub run: u32,
    /// Key 1: run state.
    #[n(1)]
    pub state: PreflightState,
    /// Key 2: results. PF-2 and PF-4 are always present (NET-24).
    #[n(2)]
    pub results: Vec<PreflightResult>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor::{self, CborError};

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    #[test]
    fn device_addresses_bytes() {
        let addresses = DeviceAddresses {
            a: Interface {
                address: Ipv4Addr::new(192, 168, 1, 10),
                prefix: 24,
            },
            b: None,
            control_port: 5141,
            media_port: 5140,
            product_port: 5142,
        };
        let expected = bytes("a4 00 82 44 c0a8010a 18 18 02 19 1415 03 19 1414 04 19 1416");
        assert_eq!(cbor::encode(&addresses), expected);
        assert_eq!(cbor::decode(&expected), Ok(addresses));

        let other = Interface {
            address: Ipv4Addr::new(192, 168, 1, 77),
            prefix: 24,
        };
        assert!(addresses.a.same_subnet(&other));
        assert!(!addresses.a.same_subnet(&Interface {
            prefix: 16,
            ..other
        }));
    }

    #[test]
    fn text_sizes_are_enforced() {
        // {0: "", 1: "m", 2: "1"}: an empty name.
        assert_eq!(
            cbor::decode::<DeviceInfo>(&bytes("a3 00 60 01 61 6d 02 61 31")),
            Err(CborError::Malformed)
        );
        assert_eq!(
            cbor::decode(&bytes("a3 00 61 6e 01 61 6d 02 61 31")),
            Ok(DeviceInfo {
                name: "n".into(),
                model: "m".into(),
                firmware: "1".into()
            })
        );
    }
}
