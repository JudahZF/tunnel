//! Output: text for people, JSON for scripts.
//!
//! Every command result is a [`Report`]. JSON output is one object per
//! line; IDs are text (device IDs as 16 hex digits, system and endpoint
//! IDs as UUIDs), times and counts are numbers, and enum values are lower
//! case names.

use std::fmt::{self, Display, Formatter};
use std::io::{self, Write};
use std::net::SocketAddrV4;
use std::time::Duration;

use serde_json::{Value, json};
use tunnel_core::control::{AdoptionState, IdentifyReply, TxtAdoption};
use tunnel_core::routing::master::QueryValue;
use tunnel_device::ServiceInstance;
use tunnel_host::media::types::MediaStats;
use tunnel_types::{
    Capabilities, ChannelRef, ClockRole, ClockState, DeviceAddresses, DeviceCounters, DeviceId,
    DeviceInfo, DeviceRecord, DeviceState, Dscp, EndpointDecl, EndpointId, EndpointKind,
    EndpointRecord, ErrorBody, ErrorBodyCode, FlowRecord, FlowTx, Grandmaster, Interface,
    LatencyClass, LinkState, MulticastRange, PacketTime, PreflightRecord, PreflightResult,
    PreflightState, PreflightVerdict, ProtectRecord, Route, RoutePolicy, RxStats, SampleRate, Side,
    Status, SystemConfig, SystemId, SystemRecord, TableVersion, TelemetryRecord, TxnId, TxnReply,
};

use crate::CliError;

/// How a command prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    /// Text for people.
    Human,
    /// One JSON object per line.
    Json,
}

impl Format {
    /// Writes `report` to stdout. An error is an output error: for example
    /// stdout is a pipe whose reader has gone.
    pub fn print(self, report: &impl Report) -> io::Result<()> {
        let mut out = io::stdout().lock();
        match self {
            Self::Human => write!(out, "{}", Human(report)),
            Self::Json => writeln!(out, "{}", report.to_json()),
        }?;
        out.flush()
    }

    /// Prints a failure on stderr. JSON adds the error code and the device
    /// of a rejection ([CTL-28], [CTL-38]).
    pub fn print_error(self, error: &CliError) {
        match self {
            Self::Human => eprintln!("tunnel: {error}"),
            Self::Json => {
                let mut value = json!({ "error": error.to_string() });
                if let CliError::Rejected(body) = error {
                    value["code"] = code_name(body.code).into();
                    value["device"] = body.device.to_json();
                    value["master"] = body.master.to_json();
                }
                eprintln!("{value}");
            }
        }
    }
}

/// A value as JSON.
pub trait ToJson {
    fn to_json(&self) -> Value;
}

/// A command result.
pub trait Report: ToJson {
    /// Writes the text form: whole lines, each with its newline.
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result;
}

/// Shows a [`Report`] as text.
struct Human<'a, R>(&'a R);

impl<R: Report> Display for Human<'_, R> {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        self.0.human(f)
    }
}

impl<T: ToJson> ToJson for Option<T> {
    fn to_json(&self) -> Value {
        self.as_ref().map_or(Value::Null, ToJson::to_json)
    }
}

impl<T: ToJson> ToJson for [T] {
    fn to_json(&self) -> Value {
        self.iter().map(ToJson::to_json).collect()
    }
}

impl<T: ToJson> ToJson for Vec<T> {
    fn to_json(&self) -> Value {
        self.as_slice().to_json()
    }
}

/// Values whose JSON is their `Display` text.
macro_rules! json_as_text {
    ($($ty:ty),*) => {
        $(impl ToJson for $ty {
            fn to_json(&self) -> Value {
                Value::String(self.to_string())
            }
        })*
    };
}

json_as_text!(DeviceId, SystemId, EndpointId, SocketAddrV4);

/// Enums with a lower-case name, for text and JSON.
pub trait Name: Copy {
    fn name(self) -> &'static str;
}

macro_rules! names {
    ($($ty:ident { $($variant:ident => $name:literal),* $(,)? })*) => {
        $(
            impl Name for $ty {
                fn name(self) -> &'static str {
                    match self {
                        $($ty::$variant => $name),*
                    }
                }
            }

            impl ToJson for $ty {
                fn to_json(&self) -> Value {
                    self.name().into()
                }
            }
        )*
    };
}

names! {
    LatencyClass { Hardware => "hardware", Host => "host" }
    ClockState {
        Listening => "listening",
        Acquiring => "acquiring",
        Locked => "locked",
        Holdover => "holdover",
        Claiming => "claiming",
        Master => "master",
    }
    DeviceState { Online => "online", Lost => "lost", Adopting => "adopting" }
    EndpointKind { Source => "source", Sink => "sink" }
    PreflightState { Idle => "idle", Running => "running", Done => "done" }
    PreflightVerdict { Pass => "pass", Warning => "warning", Error => "error" }
    AdoptionState { Unadopted => "unadopted", Adopted => "adopted" }
}

impl ToJson for Interface {
    fn to_json(&self) -> Value {
        format!("{}/{}", self.address, self.prefix).into()
    }
}

impl ToJson for MulticastRange {
    fn to_json(&self) -> Value {
        format!("{}/{}", self.base, self.prefix).into()
    }
}

impl ToJson for SampleRate {
    fn to_json(&self) -> Value {
        self.hz().into()
    }
}

impl ToJson for PacketTime {
    fn to_json(&self) -> Value {
        self.samples().into()
    }
}

impl ToJson for Dscp {
    fn to_json(&self) -> Value {
        self.get().into()
    }
}

impl ToJson for TableVersion {
    fn to_json(&self) -> Value {
        json!({ "epoch": self.epoch.0, "txn": self.txn.0 })
    }
}

impl ToJson for ClockRole {
    fn to_json(&self) -> Value {
        json!({ "priority1": self.priority1, "priority2": self.priority2 })
    }
}

impl ToJson for DeviceInfo {
    fn to_json(&self) -> Value {
        json!({ "name": self.name, "model": self.model, "firmware": self.firmware })
    }
}

impl ToJson for Capabilities {
    fn to_json(&self) -> Value {
        json!({
            "latency_class": self.latency_class.to_json(),
            "master_capable": self.master_capable,
            "sample_rates": self.sample_rates.to_json(),
            "packet_times": self.packet_times.to_json(),
            "max_tx_flows": self.max_tx_flows,
            "max_rx_flows": self.max_rx_flows,
            "ab": self.ab,
            "max_unicast_destinations": self.max_unicast_destinations,
        })
    }
}

impl ToJson for DeviceAddresses {
    fn to_json(&self) -> Value {
        json!({
            "a": self.a.to_json(),
            "b": self.b.to_json(),
            "control_port": self.control_port,
            "media_port": self.media_port,
            "product_port": self.product_port,
        })
    }
}

impl ToJson for EndpointDecl {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id.to_json(),
            "kind": self.kind.to_json(),
            "channels": self.channel_count,
            "label": self.label,
            "channel_labels": self.channel_labels,
        })
    }
}

impl ToJson for ChannelRef {
    fn to_json(&self) -> Value {
        json!({ "endpoint": self.endpoint.to_json(), "channel": self.channel })
    }
}

impl ToJson for Route {
    fn to_json(&self) -> Value {
        json!({ "source": self.source.to_json(), "sink": self.sink.to_json() })
    }
}

impl ToJson for FlowTx {
    fn to_json(&self) -> Value {
        json!({
            "id": self.id.get(),
            "generation": self.generation.0,
            "packet_time": self.packet_time.to_json(),
            "channels": self.channels.to_json(),
            "destinations": self.destinations.iter().map(|d| json!({
                "a": d.a.to_json(),
                "b": d.b.to_json(),
            })).collect::<Value>(),
            "ab": self.ab,
        })
    }
}

impl ToJson for RxStats {
    fn to_json(&self) -> Value {
        let more = self.more.unwrap_or_default();
        json!({
            "flow": self.flow.get(),
            "received": self.received,
            "late": self.late,
            "lost": self.lost,
            "duplicate": self.duplicate,
            "margin_us": self.margin_us,
            "copies_a": more.copies_a,
            "copies_b": more.copies_b,
            "dscp": more.dscp.to_json(),
        })
    }
}

impl ToJson for LinkState {
    fn to_json(&self) -> Value {
        json!({ "a": self.a, "b": self.b })
    }
}

impl ToJson for DeviceCounters {
    fn to_json(&self) -> Value {
        json!({
            "invalid": self.invalid,
            "unknown_flow": self.unknown_flow,
            "wrong_generation": self.wrong_generation,
            "path_mismatch": self.path_mismatch,
        })
    }
}

impl ToJson for Status {
    fn to_json(&self) -> Value {
        json!({
            "config_version": self.config_version,
            "table_version": self.table_version.to_json(),
            "clock_state": self.clock_state.to_json(),
            "offset_ns": self.offset_ns,
            "rx": self.rx_stats.to_json(),
            "links": self.links.to_json(),
            "counters": self.counters.to_json(),
        })
    }
}

impl ToJson for Grandmaster {
    fn to_json(&self) -> Value {
        json!({
            "device": self.device.to_json(),
            "epoch": self.epoch.0,
            "established": self.established,
        })
    }
}

impl ToJson for MediaStats {
    fn to_json(&self) -> Value {
        json!({
            "cycle": self.cycle.to_json(),
            "max_lateness_us": micros(self.max_lateness),
            "send_errors": self.send_errors,
            "garbage_overruns": self.garbage_overruns,
            "counters": self.counters.to_json(),
            "rx": self.rx.to_json(),
        })
    }
}

impl ToJson for PreflightResult {
    fn to_json(&self) -> Value {
        json!({
            "check": self.check,
            "verdict": self.verdict.to_json(),
            "detail": self.detail,
            "failed": self.failed.to_json(),
        })
    }
}

/// A duration in whole µs, for text and JSON.
fn micros(duration: Duration) -> u64 {
    u64::try_from(duration.as_micros()).unwrap_or(u64::MAX)
}

/// Writes `rows` under `header` as left-aligned columns, two spaces apart.
fn table(
    f: &mut Formatter<'_>,
    header: &[&str],
    rows: impl IntoIterator<Item = Vec<String>>,
) -> fmt::Result {
    let rows: Vec<Vec<String>> = std::iter::once(header.iter().map(ToString::to_string).collect())
        .chain(rows)
        .collect();
    let mut widths = vec![0; header.len()];
    for row in &rows {
        for (width, cell) in widths.iter_mut().zip(row) {
            *width = (*width).max(cell.chars().count());
        }
    }
    for row in &rows {
        let last = row.len().saturating_sub(1);
        for (index, (cell, width)) in row.iter().zip(&widths).enumerate() {
            if index == last {
                writeln!(f, "{cell}")?;
            } else {
                write!(f, "{cell:width$}  ")?;
            }
        }
    }
    Ok(())
}

/// "yes" or "no".
fn yes(value: bool) -> &'static str {
    if value { "yes" } else { "no" }
}

/// A list of values separated by spaces.
fn spaced<T: Display>(values: impl IntoIterator<Item = T>) -> String {
    values
        .into_iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>()
        .join(" ")
}

/// The name of an error code as 04 section 8 writes it (`NOT_MASTER`).
fn code_name(code: ErrorBodyCode) -> String {
    match code {
        ErrorBodyCode::Listed(code) => {
            let mut name = String::new();
            for (index, letter) in format!("{code:?}").chars().enumerate() {
                if letter.is_ascii_uppercase() && index > 0 {
                    name.push('_');
                }
                name.push(letter.to_ascii_uppercase());
            }
            name
        }
        ErrorBodyCode::Unlisted(code) => format!("code {code}"),
    }
}

/// An Error body for people: the code, then what else it carries.
pub fn describe_error(body: &ErrorBody) -> String {
    let mut parts = vec![code_name(body.code)];
    parts.extend(body.device.map(|device| format!("(device {device})")));
    parts.extend(
        body.master
            .map(|master| format!("(the master is at {master})")),
    );
    parts.extend(
        body.accepted_epoch
            .map(|epoch| format!("(accepted epoch {})", epoch.0)),
    );
    let text = parts.join(" ");
    match &body.detail {
        Some(detail) => format!("{text}: {detail}"),
        None => text,
    }
}

/// The result of `create-system`.
pub struct Created {
    pub system: SystemId,
    pub address: SocketAddrV4,
    pub rate: SampleRate,
    pub domain: Option<u8>,
}

impl Created {
    /// The PTP domain of the system: the default when none was asked for
    /// ([DISC-10]).
    fn domain(&self) -> u8 {
        self.domain
            .unwrap_or(tunnel_types::constants::PTP_DOMAIN_DEFAULT)
    }
}

impl ToJson for Created {
    fn to_json(&self) -> Value {
        json!({
            "system": self.system.to_json(),
            "device": self.address.to_json(),
            "rate": self.rate.to_json(),
            "ptp_domain": self.domain(),
        })
    }
}

impl Report for Created {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "created system {} on {}: {} Hz, PTP domain {}",
            self.system,
            self.address,
            self.rate.hz(),
            self.domain()
        )
    }
}

/// The result of `identify`.
pub struct Identified {
    pub address: SocketAddrV4,
    pub reply: IdentifyReply,
}

impl ToJson for Identified {
    fn to_json(&self) -> Value {
        json!({
            "address": self.address.to_json(),
            "info": self.reply.info.to_json(),
            "capabilities": self.reply.capabilities.to_json(),
            "state": self.reply.state.to_json(),
            "system": self.reply.system.to_json(),
        })
    }
}

impl Report for Identified {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let IdentifyReply {
            info,
            capabilities: c,
            state,
            system,
        } = &self.reply;
        writeln!(
            f,
            "{}: \"{}\", {} {}",
            self.address, info.name, info.model, info.firmware
        )?;
        match system {
            Some(system) => writeln!(f, "  {} in system {system}", state.name())?,
            None => writeln!(f, "  {}", state.name())?,
        }
        writeln!(
            f,
            "  {} class, master-capable {}, A/B {}, rates {}, packet times {}",
            c.latency_class.name(),
            yes(c.master_capable),
            yes(c.ab),
            spaced(c.sample_rates.iter().map(|rate| rate.hz())),
            spaced(c.packet_times.iter().map(|time| time.samples())),
        )?;
        writeln!(
            f,
            "  flows: {} TX, {} RX, {} unicast destinations per TX flow",
            c.max_tx_flows, c.max_rx_flows, c.max_unicast_destinations
        )
    }
}

impl ToJson for ServiceInstance {
    fn to_json(&self) -> Value {
        let (system, master) = match self.txt.adoption {
            TxtAdoption::Unadopted => (None, false),
            TxtAdoption::Adopted { system, master } => (Some(system), master),
        };
        json!({
            "name": self.name,
            "device": self.txt.device.to_json(),
            "address": SocketAddrV4::new(self.address, self.port).to_json(),
            "system": system.to_json(),
            "master": master,
            "latency_class": self.txt.class.to_json(),
            "master_capable": self.txt.master_capable,
            "model": self.txt.model,
        })
    }
}

impl Report for Vec<ServiceInstance> {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let rows = self.iter().map(|instance| {
            let state = match instance.txt.adoption {
                TxtAdoption::Unadopted => "unadopted".to_owned(),
                TxtAdoption::Adopted {
                    system,
                    master: true,
                } => format!("master of {system}"),
                TxtAdoption::Adopted { system, .. } => format!("in {system}"),
            };
            vec![
                instance.name.clone(),
                instance.txt.device.to_string(),
                SocketAddrV4::new(instance.address, instance.port).to_string(),
                instance.txt.class.name().to_owned(),
                instance.txt.model.clone(),
                state,
            ]
        });
        table(
            f,
            &["NAME", "DEVICE", "CONTROL", "CLASS", "MODEL", "STATE"],
            rows,
        )
    }
}

/// A request that succeeded with Ack.
#[derive(Clone, Copy, Debug)]
pub enum Done {
    Adopted(DeviceId),
    Released(DeviceId),
    /// The test flows of a preflight run are committed.
    PreflightStarted,
}

impl ToJson for Done {
    fn to_json(&self) -> Value {
        match self {
            Self::Adopted(device) => json!({ "adopted": device.to_json() }),
            Self::Released(device) => json!({ "released": device.to_json() }),
            Self::PreflightStarted => json!({ "preflight": "started" }),
        }
    }
}

impl Report for Done {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::Adopted(device) => writeln!(f, "adopted {device}"),
            Self::Released(device) => writeln!(f, "released {device}"),
            Self::PreflightStarted => writeln!(
                f,
                "preflight started; `tunnel preflight show` gives the results after 60 s"
            ),
        }
    }
}

impl ToJson for TxnReply {
    fn to_json(&self) -> Value {
        json!({ "txn": self.txn.0, "at": self.at.0, "budget": self.budget })
    }
}

impl Report for TxnReply {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        if self.txn == TxnId::NONE {
            return writeln!(f, "no change");
        }
        writeln!(
            f,
            "transaction {} commits at media time {}",
            self.txn, self.at.0
        )?;
        if let Some(budget) = self.budget {
            writeln!(
                f,
                "warning: a hardware-class flow needs {budget} samples, more than the configured latency (NET-21)"
            )?;
        }
        Ok(())
    }
}

impl ToJson for SystemConfig {
    fn to_json(&self) -> Value {
        json!({
            "latency_hardware": self.latency_hardware,
            "latency_host": self.latency_host,
            "multicast_range": self.multicast_range.to_json(),
            "dscp_ptp": self.dscp_ptp.to_json(),
            "dscp_media": self.dscp_media.to_json(),
            "dscp_control": self.dscp_control.to_json(),
            "ptp_ttl": self.ptp_ttl.get(),
            "transparent_clocks": self.transparent_clocks,
        })
    }
}

impl Report for SystemConfig {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let MulticastRange { base, prefix } = self.multicast_range;
        let rows = [
            (
                "latency-hardware",
                format!("{} samples", self.latency_hardware),
            ),
            ("latency-host", format!("{} samples", self.latency_host)),
            ("multicast-range", format!("{base}/{prefix}")),
            ("dscp-ptp", self.dscp_ptp.get().to_string()),
            ("dscp-media", self.dscp_media.get().to_string()),
            ("dscp-control", self.dscp_control.get().to_string()),
            ("ptp-ttl", self.ptp_ttl.to_string()),
            (
                "transparent-clocks",
                yes(self.transparent_clocks).to_owned(),
            ),
        ];
        table(
            f,
            &["SETTING", "VALUE"],
            rows.into_iter()
                .map(|(name, value)| vec![name.to_owned(), value]),
        )
    }
}

impl ToJson for SystemRecord {
    fn to_json(&self) -> Value {
        json!({
            "system": self.system.to_json(),
            "sample_rate": self.sample_rate.to_json(),
            "epoch": self.epoch.0,
            "master": self.master.to_json(),
            "backup": self.backup.to_json(),
            "ptp_domain": self.ptp_domain,
            "system_config": self.system_config.to_json(),
        })
    }
}

impl Report for SystemRecord {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "system {}", self.system)?;
        writeln!(
            f,
            "  {} Hz, PTP domain {}, epoch {}",
            self.sample_rate.hz(),
            self.ptp_domain,
            self.epoch.0
        )?;
        writeln!(f, "  master {}", self.master)?;
        match self.backup {
            Some(backup) => writeln!(f, "  backup {backup}")?,
            None => writeln!(f, "  no backup")?,
        }
        self.system_config.human(f)
    }
}

impl ToJson for DeviceRecord {
    fn to_json(&self) -> Value {
        json!({
            "device": self.device.to_json(),
            "info": self.info.to_json(),
            "capabilities": self.capabilities.to_json(),
            "addresses": self.addresses.to_json(),
            "state": self.state.to_json(),
            "clock_role": self.clock_role.to_json(),
            "table_version": self.table_version.to_json(),
        })
    }
}

impl ToJson for EndpointRecord {
    fn to_json(&self) -> Value {
        json!({
            "endpoint": self.decl.to_json(),
            "declared_by": self.declared_by.to_json(),
            "active_host": self.active_host.to_json(),
        })
    }
}

impl ToJson for FlowRecord {
    fn to_json(&self) -> Value {
        json!({
            "sender": self.sender.to_json(),
            "tx": self.tx.to_json(),
            "receivers": self.receivers.to_json(),
            "latency_class": self.latency_class.to_json(),
            "declared_latency": self.declared_latency,
        })
    }
}

impl ToJson for TelemetryRecord {
    fn to_json(&self) -> Value {
        json!({
            "device": self.device.to_json(),
            "status": self.status.to_json(),
            "age_ms": self.age_ms,
        })
    }
}

impl ToJson for PreflightRecord {
    fn to_json(&self) -> Value {
        json!({
            "run": self.run,
            "state": self.state.to_json(),
            "results": self.results.to_json(),
        })
    }
}

impl Report for PreflightRecord {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        writeln!(f, "preflight run {}: {}", self.run, self.state.name())?;
        let rows = self.results.iter().map(|result| {
            vec![
                format!("PF-{}", result.check),
                result.verdict.name().to_owned(),
                result.failed.as_deref().map_or_else(String::new, spaced),
                result.detail.clone(),
            ]
        });
        table(f, &["CHECK", "VERDICT", "FAILED", "DETAIL"], rows)
    }
}

/// JSON: null for no policy, else one object per rule in source order.
impl ToJson for RoutePolicy {
    fn to_json(&self) -> Value {
        match self {
            Self::Open => Value::Null,
            Self::Rules(rules) => rules
                .rules()
                .map(|(source, grants)| {
                    json!({
                        "source": source.to_json(),
                        "endpoints": grants.endpoints.iter().map(ToJson::to_json).collect::<Value>(),
                        "devices": grants.devices.iter().map(ToJson::to_json).collect::<Value>(),
                    })
                })
                .collect(),
        }
    }
}

/// Text: one row per grant.
fn route_policy(f: &mut Formatter<'_>, policy: &RoutePolicy) -> fmt::Result {
    let RoutePolicy::Rules(rules) = policy else {
        return writeln!(f, "no route policy: every route is allowed");
    };
    if rules.rules().len() == 0 {
        return writeln!(f, "route policy with no rules: every route is refused");
    }
    let rows = rules.rules().flat_map(|(source, grants)| {
        let endpoints = grants
            .endpoints
            .iter()
            .map(|sink| ["endpoint".to_owned(), sink.to_string()]);
        let devices = grants
            .devices
            .iter()
            .map(|device| ["device".to_owned(), device.to_string()]);
        endpoints
            .chain(devices)
            .map(move |[kind, id]| vec![source.to_string(), kind, id])
    });
    table(f, &["SOURCE", "GRANT", "SINK OR DEVICE"], rows)
}

/// The text of an RX flow's margin.
fn margin(stats: &RxStats) -> String {
    stats
        .margin_us
        .map_or_else(|| "none".to_owned(), |margin| format!("{margin} µs"))
}

/// The text of the link state of each path.
fn links(links: LinkState) -> String {
    let up = |up| if up { "up" } else { "down" };
    match links.b {
        Some(b) => format!("A {} B {}", up(links.a), up(b)),
        None => format!("A {}", up(links.a)),
    }
}

/// The cells of one RX flow, in the order of [`RX_COLUMNS`].
fn rx_cells(stats: &RxStats) -> [String; 6] {
    [
        stats.flow.to_string(),
        stats.received.to_string(),
        stats.late.to_string(),
        stats.lost.to_string(),
        stats.duplicate.to_string(),
        margin(stats),
    ]
}

/// One table row: `lead`, then the cells of an RX flow.
fn rx_row(lead: String, stats: &RxStats) -> Vec<String> {
    std::iter::once(lead).chain(rx_cells(stats)).collect()
}

/// The column names of [`rx_cells`].
const RX_COLUMNS: [&str; 6] = ["FLOW", "RECEIVED", "LATE", "LOST", "DUP", "MARGIN"];

fn telemetry(f: &mut Formatter<'_>, records: &[TelemetryRecord]) -> fmt::Result {
    let devices = records.iter().map(|record| {
        let status = &record.status;
        let counters = status.counters.unwrap_or_default();
        vec![
            record.device.to_string(),
            status.clock_state.name().to_owned(),
            format!("{} ns", status.offset_ns),
            links(status.links),
            format!(
                "{}/{}",
                status.table_version.epoch.0, status.table_version.txn.0
            ),
            format!(
                "{} {} {} {}",
                counters.invalid,
                counters.unknown_flow,
                counters.wrong_generation,
                counters.path_mismatch
            ),
            format!("{} ms", record.age_ms),
        ]
    });
    table(
        f,
        &[
            "DEVICE",
            "CLOCK",
            "OFFSET",
            "LINKS",
            "TABLE",
            "DROPS (INV UNK GEN PATH)",
            "AGE",
        ],
        devices,
    )?;
    let flows: Vec<Vec<String>> = records
        .iter()
        .flat_map(|record| {
            let device = record.device.to_string();
            record
                .status
                .rx_stats
                .iter()
                .map(move |stats| rx_row(device.clone(), stats))
        })
        .collect();
    if flows.is_empty() {
        return writeln!(f, "no RX flows");
    }
    writeln!(f)?;
    let mut header = vec!["RECEIVER"];
    header.extend(RX_COLUMNS);
    table(f, &header, flows)
}

impl ToJson for QueryValue {
    fn to_json(&self) -> Value {
        match self {
            Self::System(record) => record.to_json(),
            Self::Devices(records) => records.to_json(),
            Self::Endpoints(records) => records.to_json(),
            Self::Routes(routes) => routes.to_json(),
            Self::Flows(records) => records.to_json(),
            Self::Telemetry(records) => records.to_json(),
            Self::Preflight(record) => record.to_json(),
            Self::RoutePolicy(policy) => policy.to_json(),
            Self::Protection(records) => records
                .iter()
                .map(|record| {
                    json!({
                        "group": record.group.id.get(),
                        "main": record.group.main.to_json(),
                        "backup": record.group.backup.to_json(),
                        "side": side_name(record.side),
                    })
                })
                .collect(),
        }
    }
}

const fn side_name(side: Side) -> &'static str {
    match side {
        Side::Main => "main",
        Side::Backup => "backup",
    }
}

/// Text: one row per protected group, with the master's side.
fn protection(f: &mut Formatter<'_>, records: &[ProtectRecord]) -> fmt::Result {
    if records.is_empty() {
        return writeln!(f, "no protected groups");
    }
    let rows = records.iter().map(|record| {
        vec![
            record.group.id.to_string(),
            record.group.main.to_string(),
            record.group.backup.to_string(),
            side_name(record.side).to_owned(),
        ]
    });
    table(f, &["GROUP", "MAIN", "BACKUP", "SIDE"], rows)
}

fn devices(f: &mut Formatter<'_>, records: &[DeviceRecord]) -> fmt::Result {
    let rows = records.iter().map(|record| {
        let addresses = &record.addresses;
        vec![
            record.device.to_string(),
            record.info.name.clone(),
            record.state.name().to_owned(),
            record.capabilities.latency_class.name().to_owned(),
            format!("{}/{}", addresses.a.address, addresses.a.prefix),
            format!(
                "{} {} {}",
                addresses.control_port, addresses.media_port, addresses.product_port
            ),
            format!(
                "{}/{}",
                record.clock_role.priority1, record.clock_role.priority2
            ),
            format!(
                "{}/{}",
                record.table_version.epoch.0, record.table_version.txn.0
            ),
        ]
    });
    table(
        f,
        &[
            "DEVICE",
            "NAME",
            "STATE",
            "CLASS",
            "PATH A",
            "PORTS (CTL MEDIA PROD)",
            "PRIORITY",
            "TABLE",
        ],
        rows,
    )
}

fn endpoints(f: &mut Formatter<'_>, records: &[EndpointRecord]) -> fmt::Result {
    let rows = records.iter().map(|record| {
        vec![
            record.decl.id.to_string(),
            record.decl.kind.name().to_owned(),
            record.decl.channel_count.to_string(),
            record.decl.label.clone(),
            record
                .active_host
                .map_or_else(|| "none".to_owned(), |host| host.to_string()),
            spaced(&record.declared_by),
        ]
    });
    table(
        f,
        &["ENDPOINT", "KIND", "CH", "LABEL", "ACTIVE", "DECLARED BY"],
        rows,
    )
}

fn flows(f: &mut Formatter<'_>, records: &[FlowRecord]) -> fmt::Result {
    let rows = records.iter().map(|record| {
        vec![
            record.tx.id.to_string(),
            record.sender.to_string(),
            record.tx.channels.len().to_string(),
            record.tx.packet_time.samples().to_string(),
            spaced(record.tx.destinations.iter().map(|d| d.a)),
            spaced(&record.receivers),
            record.latency_class.name().to_owned(),
            record.declared_latency.to_string(),
        ]
    });
    table(
        f,
        &[
            "FLOW",
            "SENDER",
            "CH",
            "PACKET",
            "DESTINATION",
            "RECEIVERS",
            "CLASS",
            "LATENCY",
        ],
        rows,
    )
}

impl Report for QueryValue {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        match self {
            Self::System(record) => record.human(f),
            Self::Devices(records) => devices(f, records),
            Self::Endpoints(records) => endpoints(f, records),
            Self::Routes(routes) => {
                let rows = routes.iter().map(|route| {
                    vec![
                        route.source.endpoint.to_string(),
                        route.source.channel.to_string(),
                        route.sink.endpoint.to_string(),
                        route.sink.channel.to_string(),
                    ]
                });
                table(f, &["SOURCE", "CH", "SINK", "CH"], rows)
            }
            Self::Flows(records) => flows(f, records),
            Self::Telemetry(records) => telemetry(f, records),
            Self::Preflight(record) => record.human(f),
            Self::RoutePolicy(policy) => route_policy(f, policy),
            Self::Protection(records) => protection(f, records),
        }
    }
}

/// The parts of a device's local state that `tunnel run` prints: the media
/// telemetry with its cycle lateness ([PROF-39]) and arrival margins.
pub fn media_human(f: &mut Formatter<'_>, media: &MediaStats) -> fmt::Result {
    writeln!(
        f,
        "  cycle {} samples, lateness max {} µs, send errors {}, ring overruns {}",
        media.cycle.map_or(0, PacketTime::samples),
        micros(media.max_lateness),
        media.send_errors,
        media.garbage_overruns
    )?;
    if media.rx.is_empty() {
        return Ok(());
    }
    // An empty first column indents the table by two spaces.
    let rows = media.rx.iter().map(|stats| rx_row(String::new(), stats));
    let mut header = vec![""];
    header.extend(RX_COLUMNS);
    table(f, &header, rows)
}
