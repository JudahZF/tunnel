//! The control driver's handle to the network thread.

use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::task::Waker;

use rtrb::{Consumer, Producer};
use tunnel_media::{FlowError, PreparedRx, PreparedTx};
use tunnel_routing::table::required_rx_buffer;
use tunnel_types::{
    DeviceTable, FlowId, FlowRx, FlowTx, GroupId, MediaTime, Path, ProtectState, SampleRate, Side,
};

use super::driver::handoff::{
    Capacity, Command, Commit, ControlEnds, Cut, DEFAULT_CYCLE, Garbage, Media, ProtectSnapshot,
    Segment,
};
use super::packet::RxBackend;
use super::types::{MediaError, MediaStats};
use crate::net::Memberships;

/// The control driver's handle to the media driver.
///
/// Every method runs on the caller's thread and never waits for the network
/// thread. It builds the new flow objects there (allocation is allowed
/// here), and hands them over through wait-free single-producer,
/// single-consumer rings. Objects that the network thread retires come back
/// the same way and are freed here ([PROF-36]). Multicast joins and leaves
/// run here too: the network thread only takes the ready group readers.
#[derive(Debug)]
pub struct MediaHandle {
    commands: Producer<Command>,
    garbage: Consumer<Garbage>,
    reports: Consumer<MediaStats>,
    empties: Producer<MediaStats>,
    cuts: Consumer<Cut>,
    states: Consumer<ProtectSnapshot>,
    /// The newest protected states.
    protection: Vec<ProtectState>,
    waker: Waker,
    capacity: Capacity,
    /// The group memberships of the media socket of each path.
    memberships: [Option<Box<dyn Memberships>>; 2],
    /// The groups that the table wants, and whether each is joined. A join
    /// that the OS refused is tried again at each later call.
    groups: BTreeMap<(Path, Ipv4Addr), bool>,
    /// The rate and the committed flow halves, while media runs.
    running: Option<Committed>,
}

/// What the network thread runs, as the handle last gave it.
#[derive(Debug)]
struct Committed {
    rate: SampleRate,
    rx: BTreeMap<FlowId, FlowRx>,
    tx: BTreeMap<FlowId, FlowTx>,
}

impl MediaHandle {
    pub(super) fn new(
        commands: Producer<Command>,
        ends: ControlEnds,
        waker: Waker,
        capacity: Capacity,
        memberships: [Option<Box<dyn Memberships>>; 2],
    ) -> Self {
        let ControlEnds {
            garbage,
            reports,
            empties,
            cuts,
            states,
        } = ends;
        Self {
            commands,
            garbage,
            reports,
            empties,
            cuts,
            states,
            protection: Vec::new(),
            waker,
            capacity,
            memberships,
            groups: BTreeMap::new(),
            running: None,
        }
    }

    /// Adoption or system creation: media starts at the system rate. Each
    /// RX flow can hold `tunnel_routing::table::required_rx_buffer(rate)`
    /// samples per channel; the control driver gives Stage validation the
    /// same value (`DeviceContext::rx_buffer_samples`, [PROF-05]). Media
    /// sends and presents only while the PTP clock is valid ([TIME-37]).
    ///
    /// # Errors
    ///
    /// [`MediaError::Busy`] when the network thread does not take changes.
    pub fn start(&mut self, rate: SampleRate) -> Result<(), MediaError> {
        self.collect();
        self.send(Command::Replace(Box::new(Media::new(rate, self.capacity))))?;
        self.leave_all();
        self.waker.wake_by_ref();
        self.running = Some(Committed {
            rate,
            rx: BTreeMap::new(),
            tx: BTreeMap::new(),
        });
        Ok(())
    }

    /// Release: removes every flow and leaves every group. The app still
    /// runs and gets zeros ([DISC-35], [DISC-07]).
    ///
    /// When the network thread does not take changes, nothing changes
    /// there: it is stalled.
    pub fn stop(&mut self) {
        self.collect();
        self.leave_all();
        if let Some(running) = self.running.take() {
            let empty = Media::new(running.rate, self.capacity);
            if self.send(Command::Replace(Box::new(empty))).is_ok() {
                self.waker.wake_by_ref();
            }
        }
    }

    /// Installs the flows of `table` from commit time `at` ([ROUTE-53]):
    /// RX maps are selected by timestamp ([WIRE-25], [WIRE-26]); TX layouts
    /// switch at the first packet at or after `at` ([WIRE-24]); the media
    /// DSCP of `table.system_config` applies from `at` ([NET-04]).
    ///
    /// Call it once per transaction, when the device accepts the Commit:
    /// with `DeviceRouting::pending_commit` on `CommitReply::Wait`, or with
    /// `DeviceRouting::table` after a late swap (`CommitReply::Ack`). At
    /// boot, call it with the restored table and `MediaTime(0)`
    /// ([ROUTE-32] step 2).
    ///
    /// Only the halves that differ from the last committed table go to the
    /// network thread, so unchanged flows run on untouched.
    ///
    /// # Errors
    ///
    /// [`MediaError::NotStarted`], [`MediaError::Busy`], and
    /// [`MediaError::Layout`]. On an error nothing changes.
    pub fn commit(&mut self, table: &DeviceTable, at: MediaTime) -> Result<(), MediaError> {
        self.commit_with(table, at, RxBackend::Cpu)
    }

    /// As [`Self::commit`], and `backend` owns the table's RX flows from
    /// `at`: the datagrams with a timestamp at or after `at` that the CPU
    /// receiver accepts go to it, and it presents from the first cycle at
    /// or after `at`. The CPU receiver gets the table's flows also when it
    /// does not own them: it judges their datagrams, and a later change of
    /// owner needs no new layout.
    ///
    /// With no packet backend in the driver, the CPU owns every table.
    ///
    /// # Errors
    ///
    /// As [`Self::commit`].
    pub fn commit_with(
        &mut self,
        table: &DeviceTable,
        at: MediaTime,
        backend: RxBackend,
    ) -> Result<(), MediaError> {
        self.collect();
        let running = self.running.as_ref().ok_or(MediaError::NotStarted)?;
        if !at.is_commit_aligned() {
            return Err(MediaError::Layout(FlowError::Misaligned(at)));
        }
        let limit = required_rx_buffer(running.rate);
        let commit = Commit {
            at,
            rx: table
                .rx
                .iter()
                .filter(|flow| running.rx.get(&flow.id) != Some(*flow))
                .map(|flow| {
                    PreparedRx::new(flow, at, limit).map(|rx| rx.after(running.rx.values()))
                })
                .collect::<Result<_, _>>()
                .map_err(MediaError::Layout)?,
            tx: table
                .tx
                .iter()
                .filter(|flow| running.tx.get(&flow.id) != Some(*flow))
                .map(|flow| PreparedTx::new(flow, at))
                .collect::<Result<_, _>>()
                .map_err(MediaError::Layout)?,
            remove_rx: running
                .rx
                .keys()
                .filter(|id| !table.rx.iter().any(|flow| flow.id == **id))
                .copied()
                .collect(),
            remove_tx: running
                .tx
                .keys()
                .filter(|id| !table.tx.iter().any(|flow| flow.id == **id))
                .copied()
                .collect(),
            cycle: table
                .rx
                .iter()
                .map(|flow| flow.packet_time)
                .chain(table.tx.iter().map(|flow| flow.packet_time))
                .min()
                .unwrap_or(DEFAULT_CYCLE),
            dscp: table.system_config.dscp_media,
            owner: Segment {
                from: at,
                backend,
                // The table holds each flow ID once ([ROUTE-52]).
                flows: {
                    let mut flows: Vec<FlowId> = table.rx.iter().map(|flow| flow.id).collect();
                    flows.sort_unstable();
                    flows
                },
                retain: table
                    .rx
                    .iter()
                    .map(|flow| {
                        2 * u64::from(flow.declared_latency) + u64::from(flow.packet_time.samples())
                    })
                    .max()
                    .unwrap_or(0),
            },
        };
        self.send(Command::Commit(Box::new(commit)))?;
        if let Some(running) = &mut self.running {
            running.rx = table
                .rx
                .iter()
                .map(|flow| (flow.id, flow.clone()))
                .collect();
            running.tx = table
                .tx
                .iter()
                .map(|flow| (flow.id, flow.clone()))
                .collect();
        }
        Ok(())
    }

    /// Gives the table committed at `at` another owner, from `at` or at
    /// once when `at` has passed. The control driver uses it when the
    /// packet backend could not arm a table: the CPU owns it instead. The
    /// CPU receiver judged the table's datagrams all along, so it presents
    /// their samples at once; a backend that takes over has none of the
    /// earlier samples.
    ///
    /// # Errors
    ///
    /// [`MediaError::NotStarted`] and [`MediaError::Busy`].
    pub fn set_backend(&mut self, at: MediaTime, backend: RxBackend) -> Result<(), MediaError> {
        self.collect();
        self.running.as_ref().ok_or(MediaError::NotStarted)?;
        self.send(Command::Backend { at, backend })?;
        self.waker.wake_by_ref();
        Ok(())
    }

    /// An accepted `ProtectSwitch` for a protected group (03 AB-31): the
    /// receiver cuts to `side` at the first group slot whose deadline is
    /// after the network thread takes the command, its next cycle. Side
    /// main also arms the group; every command clears the split-mix alarm.
    /// A group with no RX half here is not changed.
    ///
    /// # Errors
    ///
    /// [`MediaError::NotStarted`] and [`MediaError::Busy`].
    pub fn protect_switch(&mut self, group: GroupId, side: Side) -> Result<(), MediaError> {
        self.collect();
        self.running.as_ref().ok_or(MediaError::NotStarted)?;
        self.send(Command::ProtectSwitch { group, side })
    }

    /// The protected groups that the receiver cut to the backup by itself
    /// since the last call, each with the media time of the first sample
    /// that it played from the backup (03 AB-27). The control driver sends
    /// `ProtectReport` for each at once; the network thread wakes it
    /// ([`super::types::MediaConfig::cut_waker`]).
    pub fn cuts(&mut self) -> impl Iterator<Item = (GroupId, MediaTime)> + '_ {
        std::iter::from_fn(|| self.cuts.pop().ok())
    }

    /// The state of each protected group with RX halves here, in group
    /// order: `status` key 7 (03 AB-34). The network thread sends a new
    /// snapshot at each change and with each telemetry report; this is the
    /// newest. Empty before media starts.
    pub fn protect_states(&mut self) -> &[ProtectState] {
        if let Some(snapshot) = std::iter::from_fn(|| self.states.pop().ok()).last() {
            self.protection = snapshot.into_iter().map_while(|state| state).collect();
        }
        &self.protection
    }

    /// Joins a multicast group on a path (`DeviceOutput::Join`,
    /// [WIRE-21]), here on the caller's thread ([PROF-36]). A join that the
    /// OS refuses stays wanted and is tried again at each later call of the
    /// handle (the control driver calls [`Self::stats`] every second).
    ///
    /// # Errors
    ///
    /// [`MediaError::NotStarted`].
    pub fn join(&mut self, path: Path, group: Ipv4Addr) -> Result<(), MediaError> {
        self.running.as_ref().ok_or(MediaError::NotStarted)?;
        self.groups.entry((path, group)).or_insert(false);
        self.collect();
        Ok(())
    }

    /// Leaves a multicast group on a path (`DeviceOutput::Leave`), at once.
    ///
    /// # Errors
    ///
    /// [`MediaError::NotStarted`].
    pub fn leave(&mut self, path: Path, group: Ipv4Addr) -> Result<(), MediaError> {
        self.running.as_ref().ok_or(MediaError::NotStarted)?;
        self.collect();
        if self.groups.remove(&(path, group)) == Some(true)
            && let Some(memberships) = self.path_memberships(path)
        {
            // The group socket closes when the network thread gives its
            // reader back, which also leaves; an error here changes nothing.
            let _ = memberships.leave(group);
        }
        Ok(())
    }

    /// The joined groups, for tests and diagnostics.
    pub fn joined(&self) -> impl Iterator<Item = (Path, Ipv4Addr)> + '_ {
        self.groups
            .iter()
            .filter(|(_, joined)| **joined)
            .map(|(key, _)| *key)
    }

    /// The newest telemetry report of the network thread, or `None` when
    /// none came since the last call. The network thread makes one report
    /// per second; each report's RX margins cover the time since the
    /// report before it.
    ///
    /// Call it about once per second (the Status timer). The reports wait in
    /// a small ring: while nobody takes them, the network thread stops
    /// making them (and keeps the margins for the next one), so the first
    /// call after a longer gap gives the newest report that waited, which
    /// can be older than one second.
    pub fn stats(&mut self) -> Option<MediaStats> {
        self.collect();
        let mut newest = None;
        while let Ok(report) = self.reports.pop() {
            if let Some(older) = newest.replace(report) {
                self.recycle(older);
            }
        }
        let report = newest?;
        let copy = report.clone();
        self.recycle(report);
        Some(copy)
    }

    fn send(&mut self, command: Command) -> Result<(), MediaError> {
        self.commands.push(command).map_err(|_| MediaError::Busy)
    }

    /// Gives a telemetry buffer back to the network thread: it keeps its
    /// capacity, so the network thread never allocates one.
    fn recycle(&mut self, report: MediaStats) {
        // The ring has room for every buffer.
        let _ = self.empties.push(report);
    }

    /// Frees what the network thread retired, and joins the wanted groups
    /// that are not joined yet.
    fn collect(&mut self) {
        while self.garbage.pop().is_ok() {}
        let Self {
            memberships,
            groups,
            ..
        } = self;
        for ((path, group), joined) in groups.iter_mut().filter(|(_, joined)| !**joined) {
            if let Some(memberships) = &mut memberships[usize::from(*path == Path::B)] {
                *joined = memberships.join(*group).is_ok();
            }
        }
    }

    fn path_memberships(&mut self, path: Path) -> Option<&mut Box<dyn Memberships>> {
        self.memberships[usize::from(path == Path::B)].as_mut()
    }

    /// Leaves every group: release or a new adoption ([DISC-35]).
    fn leave_all(&mut self) {
        let groups = std::mem::take(&mut self.groups);
        for ((path, group), joined) in groups {
            if let Some(memberships) = self.path_memberships(path).filter(|_| joined) {
                let _ = memberships.leave(group);
            }
        }
    }
}
