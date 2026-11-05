//! Preflight (08-network.md section 10, 05 [ROUTE-60] and [ROUTE-71]).
//!
//! This module plans the preflight test flows, collects what a run
//! measures and evaluates checks PF-1 to PF-8. [`crate::master::Master`]
//! runs the run: it commits and removes the test flows with normal
//! transactions, gives this module every Status and every foreign Announce
//! source, and returns the record in Query kind preflight ([NET-23],
//! [NET-24]).
//!
//! Each check uses only data that the master has. A check with no data
//! source says so in its text and is never reported as passed:
//!
//! - PF-4 needs IGMP general queries, and the master has no input for
//!   them: it is a warning with the text "not measured".
//! - PF-5 passes when every receiver reports its test flow with
//!   `received` > 0 and `lost` = `late` = 0. `lost` counts each slot with no
//!   copy ([TIME-47]), so `lost` = 0 means that `received` equals the
//!   packet periods up to that Status.
//! - PF-8 runs when the master and at least one device under test are A/B
//!   devices. The run has one test flow for PF-5 and PF-8; PF-8 counts the
//!   path mismatches (`status` key 6) of each A/B receiver during the run.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write;
use core::net::Ipv4Addr;
use core::time::Duration;

use tunnel_types::{
    ChannelRef, ClockState, DeviceCounters, DeviceId, DeviceTable, EndpointDecl, EndpointId,
    EndpointKind, FlowId, Instant, LatencyClass, PacketTime, PreflightRecord, PreflightResult,
    PreflightState, PreflightVerdict, RxStats, SampleRate, Status, SystemConfig,
};

use crate::build::{
    DeviceProfile, FlowKind, PlanError, PlannedFlow, PlannedReceiver, Topology, lan,
};

/// Channels of the preflight endpoint: the frame rule limit at N = 3
/// ([ROUTE-60]).
pub const ENDPOINT_CHANNELS: u16 = 161;
/// Label of the preflight endpoint ([ROUTE-60]).
pub const ENDPOINT_LABEL: &str = "tunnel-preflight";
/// How long a test flow runs (08 section 10).
pub const TEST_FLOW_DURATION: Duration = Duration::from_secs(10);
/// How long a run measures: PF-1 and PF-7 use 60 s of Status ([NET-23]).
pub const RUN_DURATION: Duration = Duration::from_mins(1);
/// PF-2 reports the foreign Announce sources of this last span ([NET-24]).
pub const FOREIGN_HOLD: Duration = Duration::from_mins(1);
/// PF-2 keeps at most this many foreign Announce sources. Announce
/// messages are not authenticated, so the master must not keep one record
/// for each forged clockIdentity: it counts the rest.
pub const FOREIGN_LIMIT: usize = 32;
/// The longest text of a result: `preflight-result` key 2.
const DETAIL_LIMIT: usize = 256;

/// Returns the declaration of the master's internal preflight source
/// endpoint ([ROUTE-60]). The master makes a new `id` each time it takes
/// the role.
pub fn endpoint(id: EndpointId) -> EndpointDecl {
    EndpointDecl {
        id,
        kind: EndpointKind::Source,
        channel_count: ENDPOINT_CHANNELS,
        label: String::from(ENDPOINT_LABEL),
        channel_labels: None,
    }
}

/// Plans the test flows from the master's preflight endpoint `endpoint` to
/// `receivers` (08 section 10, PF-5 and PF-8).
///
/// - Receivers in the master's LAN ([`lan`]) share one multicast flow;
///   the others get unicast flows in batches of the master's unicast
///   destination limit ([WIRE-19]).
/// - Receivers are grouped by A/B support, so an A/B flow has only A/B
///   receivers ([AB-02]). With `path_a_only` (PF-8) no flow uses path B.
/// - Each flow uses the smallest packet time that the master and each of
///   its receivers declare, and the frame rule limit of channels for it,
///   so frames are full size. Its RX maps are empty: a test flow carries
///   no route ([NET-25]).
/// - Each flow has the class of [ROUTE-36] and the latency of its class.
///
/// # Errors
///
/// [`PlanError::Capability`] with the master when no packet time is
/// common, or [`PlanError::UnknownDevice`].
pub fn plan_test_flows(
    topology: &Topology,
    receivers: &[DeviceId],
    endpoint: EndpointId,
    config: &SystemConfig,
    path_a_only: bool,
) -> Result<Vec<PlannedFlow>, PlanError> {
    let master = topology.master;
    let sender = topology.device(master)?;
    let mut groups: BTreeMap<(FlowKind, bool), Vec<DeviceId>> = BTreeMap::new();
    for &r in receivers {
        let profile = topology.device(r)?;
        let kind = if lan(sender, profile) {
            FlowKind::Multicast
        } else {
            FlowKind::Unicast
        };
        let ab = !path_a_only && sender.ab() && profile.ab();
        groups.entry((kind, ab)).or_default().push(r);
    }
    let batch = usize::from(sender.capabilities.max_unicast_destinations).max(1);
    let mut flows = Vec::new();
    for ((kind, ab), mut members) in groups {
        members.sort_unstable();
        members.dedup();
        let batches: Vec<&[DeviceId]> = match kind {
            FlowKind::Multicast => alloc::vec![members.as_slice()],
            FlowKind::Unicast => members.chunks(batch).collect(),
        };
        for batch in batches {
            flows.push(test_flow(topology, kind, ab, batch, endpoint, config)?);
        }
    }
    Ok(flows)
}

fn test_flow(
    topology: &Topology,
    kind: FlowKind,
    ab: bool,
    receivers: &[DeviceId],
    endpoint: EndpointId,
    config: &SystemConfig,
) -> Result<PlannedFlow, PlanError> {
    let master = topology.master;
    let mut devices = Vec::with_capacity(receivers.len() + 1);
    devices.push(&topology.device(master)?.capabilities);
    let mut class = LatencyClass::Hardware;
    for &r in receivers {
        devices.push(&topology.device(r)?.capabilities);
        class = class.max(topology.flow_class(master, r)?);
    }
    let packet_time = PacketTime::ALL
        .into_iter()
        .find(|n| devices.iter().all(|caps| caps.packet_times.contains(n)))
        .ok_or(PlanError::Capability(master))?;
    Ok(PlannedFlow {
        kind,
        sender: master,
        channels: (0..packet_time.max_channels())
            .map(|channel| ChannelRef { endpoint, channel })
            .collect(),
        receivers: receivers
            .iter()
            .map(|&device| PlannedReceiver {
                device,
                map: Vec::new(),
            })
            .collect(),
        packet_time,
        class,
        ab,
        latency: config.latency(class),
        protect: None,
    })
}

/// Returns true when a minimum arrival margin passes PF-7: at least
/// max(5 µs, L / 10), with L converted to µs at `rate`. The comparison is
/// exact: margin × 10 × R ≥ L × 10^6.
pub fn margin_passes(margin_us: i32, latency: u32, rate: SampleRate) -> bool {
    let margin = i64::from(margin_us);
    margin >= 5 && margin * 10 * i64::from(rate.hz()) >= i64::from(latency) * 1_000_000
}

/// A source of PTP Announce messages on the system's domain that fails the
/// Tunnel Announce checks: another PTP master, another Tunnel system or a
/// boundary clock (PF-2, [TIME-22], [TIME-23]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ForeignSource {
    /// Its clockIdentity.
    pub clock: DeviceId,
    /// Its IPv4 source address.
    pub address: Ipv4Addr,
}

/// What the master needs to evaluate a run.
pub(crate) struct Context<'a> {
    /// The master's own device.
    pub(crate) master: DeviceId,
    /// The system config.
    pub(crate) config: &'a SystemConfig,
    /// The system rate.
    pub(crate) rate: SampleRate,
    /// Every registered device.
    pub(crate) profiles: &'a BTreeMap<DeviceId, DeviceProfile>,
    /// The master's table copies.
    pub(crate) tables: &'a BTreeMap<DeviceId, DeviceTable>,
}

impl Context<'_> {
    fn class(&self, device: DeviceId) -> Option<LatencyClass> {
        self.profiles
            .get(&device)
            .map(|p| p.capabilities.latency_class)
    }

    fn ab(&self, device: DeviceId) -> bool {
        self.profiles.get(&device).is_some_and(DeviceProfile::ab)
    }
}

/// The Status values of one RX flow during a run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct FlowSamples {
    first: RxStats,
    last: RxStats,
    /// The smallest margin of the run; `None` while no copy arrived.
    min_margin_us: Option<i32>,
}

/// The Status values of one device during a run.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Samples {
    reports: u32,
    /// Reports with a clock state other than locked.
    unlocked: u32,
    max_offset_ns: u32,
    /// The device counters of the first and the last report.
    counters: Option<(DeviceCounters, DeviceCounters)>,
    flows: BTreeMap<FlowId, FlowSamples>,
}

/// One preflight run: the devices under test, the test flows, and the
/// Status values from its start ([NET-23]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Run {
    /// When the run ends and is evaluated.
    pub(crate) ends: Instant,
    devices: Vec<DeviceId>,
    test_flows: BTreeSet<FlowId>,
    samples: BTreeMap<DeviceId, Samples>,
}

impl Run {
    /// A run that starts at `now` on `devices`, with `test_flows`.
    pub(crate) fn new(now: Instant, devices: Vec<DeviceId>, test_flows: BTreeSet<FlowId>) -> Self {
        Self {
            ends: now.saturating_add(RUN_DURATION),
            devices,
            test_flows,
            samples: BTreeMap::new(),
        }
    }

    /// Takes one Status of `device`.
    pub(crate) fn record(&mut self, device: DeviceId, status: &Status) {
        let samples = self.samples.entry(device).or_default();
        samples.reports += 1;
        if status.clock_state != ClockState::Locked {
            samples.unlocked += 1;
        }
        samples.max_offset_ns = samples.max_offset_ns.max(status.offset_ns.unsigned_abs());
        if let Some(counters) = status.counters {
            let first = samples.counters.map_or(counters, |(first, _)| first);
            samples.counters = Some((first, counters));
        }
        for stats in &status.rx_stats {
            let flow = samples.flows.entry(stats.flow).or_insert(FlowSamples {
                first: *stats,
                last: *stats,
                min_margin_us: None,
            });
            flow.last = *stats;
            flow.min_margin_us = match (flow.min_margin_us, stats.margin_us) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
        }
    }

    /// The receivers of the test flows: every device under test but the
    /// master.
    fn receivers<'a>(&'a self, cx: &'a Context<'_>) -> impl Iterator<Item = DeviceId> + 'a {
        self.devices.iter().copied().filter(|d| *d != cx.master)
    }

    /// The test flow values of `device`.
    fn test_flow_samples(&self, device: DeviceId) -> Vec<&FlowSamples> {
        self.samples.get(&device).map_or_else(Vec::new, |s| {
            s.flows
                .iter()
                .filter(|(flow, _)| self.test_flows.contains(flow))
                .map(|(_, samples)| samples)
                .collect()
        })
    }

    /// Evaluates PF-1, PF-3, PF-5, PF-6, PF-7 and, in an A/B system, PF-8.
    pub(crate) fn evaluate(&self, cx: &Context<'_>) -> Vec<PreflightResult> {
        let mut results = alloc::vec![
            self.ptp_lock(cx),
            master_class(cx),
            self.delivery(cx),
            self.dscp(cx),
            self.margin(cx),
        ];
        results.extend(self.path_independence(cx));
        results
    }

    /// PF-1: every device is locked in each Status of the run, and its
    /// largest absolute offset is within bound A of its class. With a
    /// host-class master the host bound applies to all ([TIME-33]).
    fn ptp_lock(&self, cx: &Context<'_>) -> PreflightResult {
        let host_master = cx.class(cx.master) == Some(LatencyClass::Host);
        let tc = cx.config.transparent_clocks;
        let mut failed = Vec::new();
        let mut largest = 0;
        let mut count = 0;
        for device in self.receivers(cx) {
            count += 1;
            let class = if host_master {
                LatencyClass::Host
            } else {
                cx.class(device).unwrap_or(LatencyClass::Host)
            };
            let bound = class.accuracy_bound(tc);
            let samples = self.samples.get(&device);
            let offset = samples.map_or(0, |s| s.max_offset_ns);
            largest = largest.max(offset);
            let locked = samples.is_some_and(|s| s.reports > 0 && s.unlocked == 0);
            if !locked || Duration::from_nanos(u64::from(offset)) > bound {
                failed.push(device);
            }
        }
        let verdict = verdict_of(&failed, PreflightVerdict::Error);
        let detail = format!(
            "{count} devices; largest offset {largest} ns; {} not locked or above bound A",
            failed.len()
        );
        check(1, verdict, detail, failed)
    }

    /// PF-5: every receiver reports each of its test flows with `received`
    /// above 0, and `lost` and `late` 0.
    fn delivery(&self, cx: &Context<'_>) -> PreflightResult {
        let mut failed = Vec::new();
        let (mut count, mut received, mut lost, mut late) = (0, u64::MAX, 0, 0);
        for device in self.receivers(cx) {
            count += 1;
            let flows = self.test_flow_samples(device);
            for flow in &flows {
                received = received.min(flow.last.received);
                lost += flow.last.lost;
                late += flow.last.late;
            }
            let delivered = !flows.is_empty()
                && flows
                    .iter()
                    .all(|f| f.last.received > 0 && f.last.lost == 0 && f.last.late == 0);
            if !delivered {
                failed.push(device);
            }
        }
        let received = if received == u64::MAX { 0 } else { received };
        let verdict = verdict_of(&failed, PreflightVerdict::Error);
        let detail = format!(
            "{count} receivers; least received {received}; lost {lost}; late {late}; {} failed",
            failed.len()
        );
        check(5, verdict, detail, failed)
    }

    /// PF-6: the DSCP of the test flow packets at each receiver
    /// (`rx-more` key 2) equals the system's media DSCP. A receiver that
    /// does not report it gives a warning.
    fn dscp(&self, cx: &Context<'_>) -> PreflightResult {
        let expected = cx.config.dscp_media;
        let (mut differ, mut silent, mut matched) = (Vec::new(), Vec::new(), 0);
        for device in self.receivers(cx) {
            let seen: Vec<_> = self
                .test_flow_samples(device)
                .iter()
                .filter_map(|f| f.last.more.and_then(|more| more.dscp))
                .collect();
            if seen.is_empty() {
                silent.push(device);
            } else if seen.iter().all(|dscp| *dscp == expected) {
                matched += 1;
            } else {
                differ.push(device);
            }
        }
        let detail = format!(
            "media DSCP {}; {matched} match; {} differ; {} do not report",
            expected.get(),
            differ.len(),
            silent.len()
        );
        if differ.is_empty() {
            check(
                6,
                verdict_of(&silent, PreflightVerdict::Warning),
                detail,
                silent,
            )
        } else {
            check(6, PreflightVerdict::Error, detail, differ)
        }
    }

    /// PF-7: over the run, no committed flow at a device under test or the
    /// master counts a late copy, and each minimum arrival margin is at
    /// least max(5 µs, L / 10), with L of the RX half.
    fn margin(&self, cx: &Context<'_>) -> PreflightResult {
        let mut failed = Vec::new();
        let (mut flows, mut late, mut smallest) = (0, 0, None::<i32>);
        let tested = self.devices.iter().chain([&cx.master]);
        for device in tested.collect::<BTreeSet<_>>() {
            let Some(samples) = self.samples.get(device) else {
                continue;
            };
            let mut passes = true;
            for (flow, values) in &samples.flows {
                flows += 1;
                let flow_late = values.last.late.saturating_sub(values.first.late);
                late += flow_late;
                smallest = match (smallest, values.min_margin_us) {
                    (Some(a), Some(b)) => Some(a.min(b)),
                    (a, b) => a.or(b),
                };
                let latency = cx
                    .tables
                    .get(device)
                    .and_then(|t| t.rx.iter().find(|rx| rx.id == *flow))
                    .map(|rx| rx.declared_latency);
                let margin_ok = match (values.min_margin_us, latency) {
                    (Some(margin), Some(latency)) => margin_passes(margin, latency, cx.rate),
                    _ => true,
                };
                passes &= flow_late == 0 && margin_ok;
            }
            if !passes {
                failed.push(*device);
            }
        }
        let smallest = smallest.map_or_else(|| String::from("none"), |m| format!("{m} us"));
        let detail = format!(
            "{flows} flows; smallest margin {smallest}; late {late}; {} failed",
            failed.len()
        );
        check(
            7,
            verdict_of(&failed, PreflightVerdict::Error),
            detail,
            failed,
        )
    }

    /// PF-8, in an A/B system only: no A/B receiver counts a path mismatch
    /// during the run. A receiver that sends no counters fails.
    fn path_independence(&self, cx: &Context<'_>) -> Option<PreflightResult> {
        if !cx.ab(cx.master) {
            return None;
        }
        let receivers: Vec<DeviceId> = self.receivers(cx).filter(|d| cx.ab(*d)).collect();
        if receivers.is_empty() {
            return None;
        }
        let mut failed = Vec::new();
        let mut mismatches = 0;
        for device in &receivers {
            match self.samples.get(device).and_then(|s| s.counters) {
                Some((first, last)) => {
                    let delta = last.path_mismatch.saturating_sub(first.path_mismatch);
                    mismatches += delta;
                    if delta > 0 {
                        failed.push(*device);
                    }
                }
                None => failed.push(*device),
            }
        }
        let detail = format!(
            "{} A/B receivers; {mismatches} path mismatches; {} failed",
            receivers.len(),
            failed.len()
        );
        Some(check(
            8,
            verdict_of(&failed, PreflightVerdict::Error),
            detail,
            failed,
        ))
    }
}

/// PF-3: a warning when the master is host class while a hardware-class
/// master-capable device is registered ([TIME-33]).
fn master_class(cx: &Context<'_>) -> PreflightResult {
    let better: Vec<DeviceId> = cx
        .profiles
        .iter()
        .filter(|(d, p)| {
            **d != cx.master
                && p.capabilities.master_capable
                && p.capabilities.latency_class == LatencyClass::Hardware
        })
        .map(|(d, _)| *d)
        .collect();
    match cx.class(cx.master) {
        Some(LatencyClass::Host) if !better.is_empty() => check(
            3,
            PreflightVerdict::Warning,
            format!(
                "the master is host class; {} hardware-class master-capable devices",
                better.len()
            ),
            alloc::vec![cx.master],
        ),
        Some(LatencyClass::Host) => check(
            3,
            PreflightVerdict::Pass,
            String::from("the master is host class; no hardware-class master-capable device"),
            Vec::new(),
        ),
        _ => check(
            3,
            PreflightVerdict::Pass,
            String::from("the master is hardware class"),
            Vec::new(),
        ),
    }
}

/// The foreign Announce sources of the last [`FOREIGN_HOLD`] (PF-2,
/// [NET-24]): at most [`FOREIGN_LIMIT`] of them, so memory and the cost of
/// each poll stay bounded under a flood of forged sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Foreign {
    /// When each source was last seen.
    seen: BTreeMap<ForeignSource, Instant>,
    /// Announce messages of sources that did not fit, and when the last one
    /// came. The count goes back to 0 when none came for [`FOREIGN_HOLD`].
    more: Option<(u32, Instant)>,
}

impl Foreign {
    /// Notes `source` at `now`. Returns true when the PF-2 result changes:
    /// the source is new, or it is the first that did not fit.
    pub(crate) fn note(&mut self, now: Instant, source: ForeignSource) -> bool {
        if let Some(seen) = self.seen.get_mut(&source) {
            *seen = now;
            return false;
        }
        if self.seen.len() < FOREIGN_LIMIT {
            self.seen.insert(source, now);
            return true;
        }
        let count = self.more.map_or(0, |(count, _)| count);
        self.more = Some((count.saturating_add(1), now));
        count == 0
    }

    /// Forgets the sources not seen for [`FOREIGN_HOLD`]. Returns true when
    /// one went.
    pub(crate) fn expire(&mut self, now: Instant) -> bool {
        let fresh = |seen: Instant| now.saturating_since(seen) < FOREIGN_HOLD;
        let before = self.seen.len();
        self.seen.retain(|_, seen| fresh(*seen));
        let more = self.more.take_if(|(_, last)| !fresh(*last)).is_some();
        self.seen.len() != before || more
    }

    /// When the oldest source expires.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.seen
            .values()
            .chain(self.more.as_ref().map(|(_, last)| last))
            .min()
            .map(|seen| seen.saturating_add(FOREIGN_HOLD))
    }

    /// PF-2: pass with no source, else a warning that lists each source's
    /// clockIdentity and IPv4 address.
    fn result(&self) -> PreflightResult {
        if self.seen.is_empty() {
            return check(
                2,
                PreflightVerdict::Pass,
                String::from("no foreign Announce in the last 60 s"),
                Vec::new(),
            );
        }
        let mut detail = match self.more {
            None => format!("{} foreign Announce sources:", self.seen.len()),
            Some((count, _)) => format!(
                "more than {} foreign Announce sources ({count} Announce messages not listed):",
                self.seen.len()
            ),
        };
        for source in self.seen.keys() {
            // Writing to a String does not fail.
            let _ = write!(detail, " {}@{}", source.clock, source.address);
        }
        check(2, PreflightVerdict::Warning, detail, Vec::new())
    }
}

/// The preflight state of a master: the run in progress, the results of
/// the last run, and the PF-2 sources.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Preflight {
    /// Runs started under this master: `preflight-record` key 0.
    pub(crate) runs: u32,
    pub(crate) run: Option<Run>,
    /// The results of the last finished run.
    pub(crate) results: Vec<PreflightResult>,
    pub(crate) foreign: Foreign,
    /// When the test flows of the run go ([`TEST_FLOW_DURATION`]).
    pub(crate) stop_test_flows: Option<Instant>,
}

impl Preflight {
    /// Starts run `runs + 1` at `now`.
    pub(crate) fn start(&mut self, now: Instant, devices: Vec<DeviceId>, flows: BTreeSet<FlowId>) {
        self.runs = self.runs.wrapping_add(1);
        self.run = Some(Run::new(now, devices, flows));
        self.results.clear();
        self.stop_test_flows = Some(now.saturating_add(TEST_FLOW_DURATION));
    }

    /// When the preflight next has timer work: the end of the test flows,
    /// the end of the run, the expiry of a PF-2 source.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        [
            self.stop_test_flows,
            self.run.as_ref().map(|run| run.ends),
            self.foreign.next_deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// The value of Query kind preflight ([ROUTE-69], [NET-24]): the run's
    /// state and results, with the current PF-2 and PF-4 results.
    pub(crate) fn record(&self) -> PreflightRecord {
        let state = match (&self.run, self.runs) {
            (Some(_), _) => PreflightState::Running,
            (None, 0) => PreflightState::Idle,
            (None, _) => PreflightState::Done,
        };
        let mut results: Vec<PreflightResult> = self
            .results
            .iter()
            .filter(|r| r.check != 2 && r.check != 4)
            .cloned()
            .chain([self.foreign.result(), igmp_querier()])
            .collect();
        results.sort_by_key(|r| r.check);
        PreflightRecord {
            run: self.runs,
            state,
            results,
        }
    }
}

/// PF-4 is not measured: the master has no input for IGMP general queries.
/// It is a warning, never a pass.
fn igmp_querier() -> PreflightResult {
    check(
        4,
        PreflightVerdict::Warning,
        String::from("not measured: the master has no input for IGMP general queries"),
        Vec::new(),
    )
}

/// Pass when nothing failed, else `fail`.
fn verdict_of(failed: &[DeviceId], fail: PreflightVerdict) -> PreflightVerdict {
    if failed.is_empty() {
        PreflightVerdict::Pass
    } else {
        fail
    }
}

/// One result. The text is cut to the 256 bytes of `preflight-result`
/// key 2.
fn check(
    check: u8,
    verdict: PreflightVerdict,
    mut detail: String,
    failed: Vec<DeviceId>,
) -> PreflightResult {
    if detail.len() > DETAIL_LIMIT {
        let mut cut = DETAIL_LIMIT - 3;
        while !detail.is_char_boundary(cut) {
            cut -= 1;
        }
        detail.truncate(cut);
        detail.push_str("...");
    }
    PreflightResult {
        check,
        verdict,
        detail,
        failed: (!failed.is_empty()).then_some(failed),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PF-7 at 96 kHz with L = 16 samples (166.7 µs): the threshold is
    /// 16.67 µs, so 16 µs fails and 17 µs passes. A small L uses the 5 µs
    /// floor.
    #[test]
    fn margin_threshold() {
        assert!(!margin_passes(16, 16, SampleRate::Hz96000));
        assert!(margin_passes(17, 16, SampleRate::Hz96000));
        assert!(!margin_passes(4, 1, SampleRate::Hz96000));
        assert!(margin_passes(5, 1, SampleRate::Hz96000));
    }
}
