//! Queries and endpoint resolution (05 section 12).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::net::SocketAddrV4;

use tunnel_types::cbor;
use tunnel_types::constants::{MEDIA_PORT, PRODUCT_PORT};
use tunnel_types::{
    Capabilities, ClockRole, DeviceAddresses, DeviceId, DeviceRecord, DeviceState, EndpointId,
    EndpointRecord, ErrorBody, ErrorCode, FlowRecord, Interface, LatencyClass, PreflightRecord,
    ProtectRecord, QueryKind, ResolveReply, Route, RoutePolicy, SystemRecord, TableVersion,
    TelemetryRecord,
};

use super::{AdoptedDevice, Master};
use crate::time::Now;

/// The encoded value of a Query, per kind ([ROUTE-69]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryValue {
    /// `query-result-system`.
    System(SystemRecord),
    /// `query-result-devices`, in device order.
    Devices(Vec<DeviceRecord>),
    /// `query-result-endpoints`, in endpoint ID order.
    Endpoints(Vec<EndpointRecord>),
    /// `query-result-routes`, in sink channel order.
    Routes(Vec<Route>),
    /// `query-result-flows`, in (sender, flow ID) order.
    Flows(Vec<FlowRecord>),
    /// `query-result-telemetry`, in device order.
    Telemetry(Vec<TelemetryRecord>),
    /// `query-result-preflight`.
    Preflight(PreflightRecord),
    /// `query-result-route-policy`: null for [`RoutePolicy::Open`].
    RoutePolicy(RoutePolicy),
    /// `query-result-protection`: every group with the master's side, in
    /// group order ([ROUTE-91]).
    Protection(Vec<ProtectRecord>),
}

impl QueryValue {
    /// Returns the deterministic CBOR encoding that the chunked read
    /// transfers ([CTL-39]).
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::System(value) => cbor::encode(value),
            Self::Devices(value) => cbor::encode(value),
            Self::Endpoints(value) => cbor::encode(value),
            Self::Routes(value) => cbor::encode(value),
            Self::Flows(value) => cbor::encode(value),
            Self::Telemetry(value) => cbor::encode(value),
            Self::Preflight(value) => cbor::encode(value),
            Self::RoutePolicy(value) => cbor::encode(value),
            Self::Protection(value) => cbor::encode(value),
        }
    }
}

impl Master {
    /// Answers a Query ([ROUTE-69]). `device` is the filter of key 3: it
    /// limits devices and telemetry to that device, and flows to those
    /// where it is the sender or a receiver ([ROUTE-70]). The master
    /// answers during the rebuild ([ROUTE-24]).
    ///
    /// Devices lists the devices in state `adopting` too. Telemetry lists
    /// the master's own Status values ([`Master::on_own_status`]).
    /// Preflight gives the current or last run with the current PF-2 and
    /// PF-4 results ([NET-24]).
    ///
    /// # Errors
    ///
    /// `NOT_MASTER` after a handover.
    pub fn query(
        &self,
        now: Now,
        kind: QueryKind,
        device: Option<DeviceId>,
    ) -> Result<QueryValue, ErrorBody> {
        self.not_master()?;
        let selected = |d: &DeviceId| device.is_none_or(|f| f == *d);
        Ok(match kind {
            QueryKind::System => QueryValue::System(SystemRecord {
                system: self.system,
                sample_rate: self.rate,
                epoch: self.epoch,
                master: self.own,
                backup: self.devices.iter().find_map(|(d, e)| {
                    let role = e.table.as_ref()?.clock_role;
                    (role.priority1 == ClockRole::PRIORITY1_BACKUP).then_some(*d)
                }),
                system_config: self.config,
                ptp_domain: self.ptp_domain,
            }),
            QueryKind::Devices => {
                let registered = self
                    .devices
                    .iter()
                    .filter(|(d, _)| selected(d))
                    .map(|(d, e)| DeviceRecord {
                        device: *d,
                        info: e.registration.info.clone(),
                        capabilities: e.registration.capabilities.clone(),
                        addresses: e.registration.addresses,
                        state: if e.online {
                            DeviceState::Online
                        } else {
                            DeviceState::Lost
                        },
                        clock_role: e.table.as_ref().map_or_else(
                            || default_role(&e.registration.capabilities),
                            |t| t.clock_role,
                        ),
                        table_version: e.table.as_ref().map(|t| t.version).unwrap_or_default(),
                    });
                let adopting = self
                    .adopting
                    .values()
                    .filter(|a| selected(&a.device) && !self.devices.contains_key(&a.device))
                    .map(adopting_record);
                let mut records: Vec<DeviceRecord> = registered.chain(adopting).collect();
                records.sort_by_key(|r| r.device);
                QueryValue::Devices(records)
            }
            QueryKind::Endpoints => QueryValue::Endpoints(self.endpoint_records()),
            QueryKind::Routes => QueryValue::Routes(self.routes.iter().collect()),
            QueryKind::Flows => {
                let topology = self.topology(BTreeMap::new());
                QueryValue::Flows(
                    self.pairing()
                        .flows
                        .into_iter()
                        .filter(|f| selected(&f.sender) || f.receivers.keys().any(selected))
                        .map(|f| {
                            let first = f.receivers.iter().next();
                            FlowRecord {
                                sender: f.sender,
                                latency_class: first
                                    .and_then(|(r, _)| topology.flow_class(f.sender, *r).ok())
                                    .unwrap_or(LatencyClass::Host),
                                declared_latency: first.map_or(0, |(_, rx)| rx.declared_latency),
                                receivers: f.receivers.keys().copied().collect(),
                                tx: f.tx,
                            }
                        })
                        .collect(),
                )
            }
            QueryKind::Telemetry => QueryValue::Telemetry(
                self.devices
                    .iter()
                    .filter(|(d, _)| selected(d))
                    .filter_map(|(d, e)| {
                        let (status, at) = e.status.as_ref()?;
                        let age = now.mono.saturating_since(*at).as_millis();
                        Some(TelemetryRecord {
                            device: *d,
                            status: status.clone(),
                            age_ms: u32::try_from(age).unwrap_or(u32::MAX),
                        })
                    })
                    .collect(),
            ),
            QueryKind::Preflight => QueryValue::Preflight(self.preflight.record()),
            QueryKind::RoutePolicy => QueryValue::RoutePolicy(self.route_policy.clone()),
            QueryKind::Protection => QueryValue::Protection(
                self.protection
                    .iter()
                    .map(|group| ProtectRecord {
                        group: *group,
                        side: self.side(group.id),
                    })
                    .collect(),
            ),
        })
    }

    /// Every declared endpoint except the preflight endpoint, in endpoint
    /// ID order ([ROUTE-60], [ROUTE-69]).
    fn endpoint_records(&self) -> Vec<EndpointRecord> {
        let hosts = self.pairing().hosts;
        let mut records: BTreeMap<EndpointId, EndpointRecord> = BTreeMap::new();
        for (device, entry) in &self.devices {
            for decl in entry.endpoints.iter().flatten() {
                if decl.id == self.preflight_endpoint.id {
                    continue;
                }
                records
                    .entry(decl.id)
                    .or_insert_with(|| EndpointRecord {
                        decl: decl.clone(),
                        declared_by: Vec::new(),
                        active_host: None,
                    })
                    .declared_by
                    .push(*device);
            }
        }
        for (id, record) in &mut records {
            if let Ok((host, decl)) = self.active_decl(&hosts, *id) {
                record.decl = decl.clone();
                record.active_host = Some(host);
            }
        }
        records.into_values().collect()
    }

    /// Returns the snapshot value of a query kind: a counter that changes
    /// whenever the data of that kind changes ([CTL-41]).
    pub fn snapshot(&self, kind: QueryKind) -> u32 {
        let r = &self.revisions;
        match kind {
            QueryKind::System => r.system,
            QueryKind::Devices => r.devices,
            QueryKind::Endpoints => r.endpoints,
            QueryKind::Routes => r.routes,
            QueryKind::Flows => r.flows,
            QueryKind::Telemetry => r.telemetry,
            QueryKind::Preflight => r.preflight,
            QueryKind::RoutePolicy => r.route_policy,
            QueryKind::Protection => r.protection,
        }
    }

    /// Answers `ResolveEndpoint` ([ROUTE-68]): the active host and its
    /// product channel addresses.
    ///
    /// # Errors
    ///
    /// `UNKNOWN_ENDPOINT` when the endpoint has no active host or is the
    /// preflight endpoint ([ROUTE-60]); `NOT_MASTER` after a handover.
    pub fn resolve(&self, endpoint: EndpointId) -> Result<ResolveReply, ErrorBody> {
        self.not_master()?;
        let hosts = self.pairing().hosts;
        let (host, _) = self.active_decl(&hosts, endpoint)?;
        let addresses = self
            .devices
            .get(&host)
            .map(|e| e.registration.addresses)
            .ok_or(ErrorBody::from(ErrorCode::UnknownEndpoint))?;
        Ok(ResolveReply {
            endpoint,
            host,
            a: SocketAddrV4::new(addresses.a.address, addresses.product_port),
            b: addresses
                .b
                .map(|b| SocketAddrV4::new(b.address, addresses.product_port)),
        })
    }
}

/// The clock role of a device whose table the master has not read: the
/// role it starts with (05 section 2).
fn default_role(capabilities: &Capabilities) -> ClockRole {
    ClockRole {
        priority1: if capabilities.master_capable {
            ClockRole::PRIORITY1_MASTER_CAPABLE
        } else {
            ClockRole::PRIORITY1_NOT_MASTER_CAPABLE
        },
        priority2: ClockRole::PRIORITY2_DEFAULT,
    }
}

/// The record of a device in state `adopting` ([ROUTE-69]). Until its
/// Register ([DISC-30]) the master knows only its control address: the
/// record gives it as a /32 path A interface with the default media and
/// product ports.
fn adopting_record(adopted: &AdoptedDevice) -> DeviceRecord {
    DeviceRecord {
        device: adopted.device,
        info: adopted.info.clone(),
        capabilities: adopted.capabilities.clone(),
        addresses: DeviceAddresses {
            a: Interface {
                address: *adopted.address.ip(),
                prefix: 32,
            },
            b: None,
            control_port: adopted.address.port(),
            media_port: MEDIA_PORT,
            product_port: PRODUCT_PORT,
        },
        state: DeviceState::Adopting,
        clock_role: default_role(&adopted.capabilities),
        table_version: TableVersion::default(),
    }
}
