//! The PTP driver.

use std::fmt;
use std::net::SocketAddrV4;
use std::num::NonZeroU8;
use std::sync::Arc;
use std::time::Duration;

use tunnel_ptp::{
    Authority, ClockAction, ClockMachine, MessageClass, Output, Received, Transmit, TxTimestampKey,
};
use tunnel_types::constants::{DSCP_PTP_DEFAULT, PTP_MULTICAST_GROUP, PTP_MULTICAST_TTL_DEFAULT};
use tunnel_types::{ClockState, Dscp, Instant, Path, PtpTimestamp, SystemConfig};

use super::hardware::{FabricAction, TX_TIMESTAMP_POLL, TX_TIMESTAMP_TIMEOUT, TimeBase};
use super::messages::{PtpCommand, PtpDriverEnds, PtpEvent, PtpStatus};
use crate::clock::Clock;
use crate::config::Ports;
use crate::driver::Driver;
use crate::mac::frame::EventKey;
use crate::mac::timestamps::Miss;
use crate::net::{BindAt, BindSpec, MAX_DATAGRAM, Net, NetError, SocketId};
use crate::ptp_clock::PtpClockWriter;
use crate::records;
use crate::store::Store;

/// How often a running machine checks the link state of its paths
/// ([AB-19], [AB-20]).
const LINK_CHECK: Duration = Duration::from_millis(100);

/// TAI − UTC in seconds since 2017, for a device that does not know it
/// (`ClockConfig::utc_offset` is `None`). The timescale is TAI (02 section
/// 2.1), so `SetFromRealTimeClock` always adds an offset.
const TAI_MINUS_UTC: i16 = 37;

/// What the PTP driver needs.
pub struct PtpSetup {
    /// The device's ports: the driver uses `ptp_event` and `ptp_general`.
    pub ports: Ports,
    /// Its ends of the PTP channels ([`super::messages::wire`]).
    pub ends: PtpDriverEnds,
    /// The software PTP clock that it disciplines. Keep a
    /// [`PtpClockWriter::reader`] for the other drivers before you move it
    /// here.
    pub clock: PtpClockWriter,
    /// The host clock, for `SetFromRealTimeClock`.
    pub host_clock: Arc<dyn Clock>,
    /// The device's store: the driver persists `StoredClock` and raises
    /// `E_acc` ([`crate::records`]).
    pub store: Arc<dyn Store>,
    /// Software timestamps (host class) or MAC timestamps and the fabric
    /// clock (hardware class, [`super::hardware`]).
    pub time: TimeBase,
}

/// Runs `tunnel_ptp::ClockMachine` over the PTP event and general sockets
/// of each path, with software timestamps, or with MAC timestamps on a
/// hardware-class device ([`TimeBase::Hardware`]).
///
/// It binds the four sockets at construction (port errors are fatal,
/// [PROF-29]) but sends nothing until [`super::messages::PtpCommand::Start`]
/// or `CreateSystem` ([TIME-15]). It maps every clock action to the
/// [`PtpClockWriter`], keeps `time_valid` in it, reports link changes from
/// [`Net::link_up`] to the machine, gives receive and transmit timestamps
/// as local PTP times, and forwards authority, G and state as
/// [`super::messages::PtpEvent`]s.
///
/// Socket I/O follows the Tunnel PTP profile (02 section 4): it joins
/// 224.0.1.129 on each path while a machine runs ([TIME-12]), marks every
/// message with the system's PTP DSCP and sends multicast with the
/// system's PTP TTL (`system-config` keys 3 and 6, [TIME-08]); unicast uses
/// TTL 64 (the network layer's rule). The open profile
/// (`tunnel_ptp::Profile::Open`) runs on the same sockets; its `Delay_Req`
/// and `Delay_Resp` messages go to the group. An open master sets the
/// clock from the host's real-time clock as TAI and runs it free, so its
/// [`PtpClockWriter`] mapping is a media timeline as a follower's is.
pub struct PtpDriver {
    ports: Ports,
    paths: Vec<PathSockets>,
    ends: PtpDriverEnds,
    clock: PtpClockWriter,
    host_clock: Arc<dyn Clock>,
    store: Arc<dyn Store>,
    machine: Option<Running>,
    dscp: Dscp,
    ttl: NonZeroU8,
    time: TimeBase,
    /// Hardware class: the fabric timeline of the last seed or step.
    timeline: Option<u64>,
    /// Hardware class: the last STATE given to the fabric clock.
    fabric_state: Option<(ClockState, bool)>,
    /// Hardware class: sent event messages and when their TX timestamp is
    /// late.
    pending_tx: Vec<(TxTimestampKey, Instant)>,
}

/// The PTP sockets of one path (one PTP port, [AB-16]).
#[derive(Clone, Copy, Debug)]
struct PathSockets {
    path: Path,
    event: SocketId,
    general: SocketId,
    /// The link state last given to the machine.
    up: bool,
}

/// A clock state machine and what the driver keeps for it.
#[derive(Debug)]
struct Running {
    machine: ClockMachine,
    /// TAI − UTC for `SetFromRealTimeClock`.
    utc_offset: i16,
    /// When the machine next checks the links.
    link_check: Instant,
}

impl fmt::Debug for PtpDriver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PtpDriver")
            .field("ports", &self.ports)
            .field("paths", &self.paths)
            .field("clock", &self.clock.mapping())
            .field("time", &self.time)
            .field(
                "state",
                &self.machine.as_ref().map(|run| run.machine.state()),
            )
            .finish_non_exhaustive()
    }
}

impl PtpDriver {
    /// Binds the PTP sockets on each path.
    ///
    /// # Errors
    ///
    /// [`NetError::Bind`] when a PTP port cannot be bound ([PROF-29]).
    pub fn new(net: &mut dyn Net, setup: PtpSetup) -> Result<Self, NetError> {
        let interfaces = net.interfaces();
        let mut paths = Vec::with_capacity(2);
        for path in [Path::A, Path::B] {
            if interfaces.get(path).is_none() {
                continue;
            }
            // Event message timestamps feed the servo ([PROF-13]).
            let mut bind = |port, precise| {
                net.bind(&BindSpec {
                    at: BindAt::Path(path),
                    port,
                    dscp: DSCP_PTP_DEFAULT,
                    multicast_ttl: PTP_MULTICAST_TTL_DEFAULT,
                    dont_fragment: false,
                    wake: true,
                    precise,
                    batch: None,
                })
            };
            paths.push(PathSockets {
                path,
                event: bind(setup.ports.ptp_event, true)?,
                general: bind(setup.ports.ptp_general, false)?,
                up: true,
            });
        }
        Ok(Self {
            ports: setup.ports,
            paths,
            ends: setup.ends,
            clock: setup.clock,
            host_clock: setup.host_clock,
            store: setup.store,
            machine: None,
            dscp: DSCP_PTP_DEFAULT,
            ttl: PTP_MULTICAST_TTL_DEFAULT,
            time: setup.time,
            timeline: None,
            fabric_state: None,
            pending_tx: Vec::new(),
        })
    }

    /// Applies one command of the control driver.
    fn command(&mut self, now: Instant, net: &mut dyn Net, command: PtpCommand) {
        match command {
            PtpCommand::Start { config, stored } => {
                let utc_offset = config.utc_offset.unwrap_or(TAI_MINUS_UTC);
                let machine = ClockMachine::start(config, stored, now);
                self.run(now, net, machine, utc_offset);
            }
            PtpCommand::CreateSystem { config, priority2 } => {
                let utc_offset = config.utc_offset.unwrap_or(TAI_MINUS_UTC);
                match ClockMachine::create_system(config, priority2, now) {
                    Ok(machine) => self.run(now, net, machine, utc_offset),
                    Err(_) => self.emit(PtpEvent::NotMasterCapable),
                }
            }
            PtpCommand::Stop => self.stop(net),
            PtpCommand::SetClockRole(role) => {
                if let Some(run) = &mut self.machine
                    && run.machine.set_clock_role(now, role).is_err()
                {
                    self.emit(PtpEvent::RoleRejected(role));
                }
            }
            PtpCommand::SetSystemConfig(config) => self.set_system_config(net, &config),
            PtpCommand::NoteDeviceEpoch(epoch) => {
                if let Some(run) = &mut self.machine {
                    run.machine.note_device_epoch(now, epoch);
                }
            }
            PtpCommand::TakeStatus => {
                let status = self.machine.as_mut().map(|run| PtpStatus {
                    state: run.machine.state(),
                    offset_ns: run.machine.take_status_offset(),
                    links: run.machine.links(),
                    parent_path: run.machine.parent_path(),
                    grandmaster: run.machine.grandmaster_identity(),
                });
                self.emit(PtpEvent::Status(status));
            }
        }
        self.apply_outputs(now, net);
    }

    /// Runs `machine` in place of the one that runs: rows 1, 2 and 4 of 02
    /// section 7.4. Joins the PTP group on each path ([TIME-12]) and tells
    /// the machine which links are down, because it starts with every link
    /// up.
    fn run(&mut self, now: Instant, net: &mut dyn Net, mut machine: ClockMachine, utc_offset: i16) {
        let joined = self.machine.is_some();
        self.end_authority();
        for sockets in &mut self.paths {
            sockets.up = net.link_up(sockets.path);
            if !sockets.up {
                machine.set_link(now, sockets.path, false);
            }
            if !joined {
                for socket in [sockets.event, sockets.general] {
                    if let Err(error) = net.join(socket, PTP_MULTICAST_GROUP) {
                        eprintln!(
                            "tunnel-ptp: cannot join the PTP group on {:?}: {error}",
                            sockets.path
                        );
                    }
                }
            }
        }
        self.machine = Some(Running {
            machine,
            utc_offset,
            link_check: now.saturating_add(LINK_CHECK),
        });
        // Hardware class: the fabric clock must have a time before the MAC
        // timestamps can be used, also while a follower acquires
        // (`fpga/clock/README.md`: SEED with system validity false). The
        // first step of acquisition then moves it to the master's time. The
        // software mirror takes the fabric clock's time, or the same seed:
        // steps are computed from the fabric clock, so a mirror with another
        // time would stay off by the difference.
        if let TimeBase::Hardware(hardware) = &mut self.time {
            match hardware.clock.now() {
                Some(time) => self.clock.set_time(now, time),
                None => {
                    if let Some(time) = self.real_time_clock() {
                        self.clock.set_time(now, time);
                        self.apply_fabric(FabricAction::Seed(time));
                    }
                }
            }
        }
    }

    /// Row 3, release: drops the machine, leaves the PTP group and makes
    /// the clock not valid ([TIME-15], [TIME-37]).
    fn stop(&mut self, net: &mut dyn Net) {
        if self.machine.is_none() {
            return;
        }
        self.end_authority();
        self.machine = None;
        self.pending_tx.clear();
        self.sync_fabric_state(ClockState::Listening, false);
        for sockets in &self.paths {
            for socket in [sockets.event, sockets.general] {
                // A failed leave only keeps PTP datagrams coming, which the
                // driver drops while no machine runs.
                let _ = net.leave(socket, PTP_MULTICAST_GROUP);
            }
        }
        self.clock.set_valid(false);
    }

    /// Emits `Authority::Stop` when the machine that is about to go is the
    /// Tunnel master ([ROUTE-16]). An open master has no authority.
    fn end_authority(&self) {
        if self
            .machine
            .as_ref()
            .is_some_and(|run| run.machine.master_epoch().is_some())
        {
            self.emit(PtpEvent::Authority(Authority::Stop));
        }
    }

    /// A committed `system-config`: PTP DSCP and TTL on every socket (keys
    /// 3 and 6), transparent clocks for the machine (key 7).
    fn set_system_config(&mut self, net: &mut dyn Net, config: &SystemConfig) {
        if let Some(run) = &mut self.machine {
            run.machine.set_system_config(config);
        }
        if (config.dscp_ptp, config.ptp_ttl) == (self.dscp, self.ttl) {
            return;
        }
        self.dscp = config.dscp_ptp;
        self.ttl = config.ptp_ttl;
        for sockets in &self.paths {
            for socket in [sockets.event, sockets.general] {
                if let Err(error) = net
                    .set_dscp(socket, self.dscp)
                    .and_then(|()| net.set_multicast_ttl(socket, self.ttl))
                {
                    eprintln!("tunnel-ptp: cannot set the PTP DSCP or TTL: {error}");
                }
            }
        }
    }

    /// Gives link changes to the machine ([AB-19], [AB-20]).
    fn check_links(&mut self, now: Instant, net: &mut dyn Net) {
        let Some(run) = &mut self.machine else {
            return;
        };
        if now < run.link_check {
            return;
        }
        run.link_check = now.saturating_add(LINK_CHECK);
        for sockets in &mut self.paths {
            let up = net.link_up(sockets.path);
            if up != sockets.up {
                sockets.up = up;
                run.machine.set_link(now, sockets.path, up);
            }
        }
        self.apply_outputs(now, net);
    }

    /// Gives every queued PTP datagram to the machine with its receive
    /// timestamp on the local PTP clock ([PROF-34]).
    fn read_sockets(&mut self, now: Instant, net: &mut dyn Net) {
        let mut buf = [0; MAX_DATAGRAM];
        for index in 0..self.paths.len() {
            let PathSockets {
                path,
                event,
                general,
                ..
            } = self.paths[index];
            for socket in [event, general] {
                while let Ok(Some(received)) = net.recv(socket, &mut buf) {
                    if self.machine.is_none() {
                        continue;
                    }
                    // The machine drops a Delay_Resp whose Delay_Req has no
                    // t3 yet: take the TX timestamps that came first.
                    if !self.pending_tx.is_empty() {
                        self.collect_tx_timestamps(now, net);
                    }
                    let bytes = &buf[..received.len];
                    let timestamp = self.rx_timestamp(path, socket == event, bytes, received.at);
                    let Some(run) = &mut self.machine else {
                        continue;
                    };
                    let source = *received.from.ip();
                    run.machine.handle_message(
                        now,
                        Received {
                            path,
                            source,
                            bytes,
                            timestamp,
                        },
                    );
                    self.apply_outputs(now, net);
                }
            }
        }
    }

    /// The receive timestamp of a datagram: the software time on the host
    /// class; on the hardware class the MAC timestamp of an event message
    /// of the current fabric timeline, and none for general messages
    /// (the machine uses receive timestamps only of Sync and `Delay_Req`).
    fn rx_timestamp(
        &self,
        path: Path,
        event: bool,
        bytes: &[u8],
        at: Instant,
    ) -> Option<PtpTimestamp> {
        let TimeBase::Hardware(hardware) = &self.time else {
            return self.clock.mapping().ptp(at);
        };
        let key = EventKey::of_message(bytes).filter(|_| event)?;
        let Some(matched) = hardware.timestamps.take_rx(path, &key) else {
            hardware.timestamps.note(Miss::Rx);
            return None;
        };
        if Some(matched.timeline) != self.timeline {
            hardware.timestamps.note(Miss::Stale);
            return None;
        }
        Some(matched.time)
    }

    /// Hardware class: gives the machine each TX timestamp that the MAC
    /// reported, and counts those that are late.
    fn collect_tx_timestamps(&mut self, now: Instant, net: &mut dyn Net) {
        let TimeBase::Hardware(hardware) = &self.time else {
            return;
        };
        let timeline = self.timeline;
        let mut found = Vec::new();
        self.pending_tx.retain(|&(key, late)| {
            let matched =
                hardware
                    .timestamps
                    .take_tx(key.path, key.message_type.code(), key.sequence_id);
            match matched {
                Some(matched) if Some(matched.timeline) == timeline => {
                    found.push((key, matched.time));
                    false
                }
                Some(_) => {
                    hardware.timestamps.note(Miss::Stale);
                    false
                }
                None if now >= late => {
                    hardware.timestamps.note(Miss::Tx);
                    false
                }
                None => true,
            }
        });
        if found.is_empty() {
            return;
        }
        if let Some(run) = &mut self.machine {
            for (key, at) in found {
                run.machine.handle_tx_timestamp(now, key, at);
            }
        }
        self.apply_outputs(now, net);
    }

    /// Hardware class: STATE to the fabric clock when the machine's state or
    /// `time_valid` changed.
    fn sync_fabric_state(&mut self, state: ClockState, valid: bool) {
        let TimeBase::Hardware(hardware) = &mut self.time else {
            return;
        };
        if self.fabric_state == Some((state, valid)) {
            return;
        }
        match hardware.clock.set_state(state, valid) {
            Ok(timeline) => {
                self.fabric_state = Some((state, valid));
                self.timeline = Some(timeline);
            }
            Err(error) => {
                eprintln!("tunnel-ptp: fabric clock state {state:?}: {error}");
                hardware.timestamps.note(Miss::ClockError);
            }
        }
    }

    /// Applies the machine's outputs in order. A store is written before
    /// the next output takes effect ([TIME-18], [ROUTE-11]). Then
    /// `time_valid` goes to the clock ([TIME-37]).
    fn apply_outputs(&mut self, now: Instant, net: &mut dyn Net) {
        while let Some(output) = self
            .machine
            .as_mut()
            .and_then(|run| run.machine.poll_output())
        {
            match output {
                Output::Transmit(transmit) => self.transmit(now, net, &transmit),
                Output::Clock(action) => self.act(now, action),
                Output::State(state) => {
                    let valid = self
                        .machine
                        .as_ref()
                        .is_some_and(|run| run.machine.time_valid());
                    self.sync_fabric_state(state, valid);
                    self.emit(PtpEvent::State(state));
                }
                Output::Authority(authority) => {
                    if let Authority::Start { epoch } | Authority::NewEpoch { epoch } = authority
                        && let Err(error) = records::raise_accepted_epoch(&*self.store, epoch)
                    {
                        eprintln!("tunnel-ptp: cannot store the accepted epoch: {error}");
                    }
                    self.emit(PtpEvent::Authority(authority));
                }
                Output::Store(stored) => {
                    if let Err(error) = records::save(&*self.store, &stored) {
                        eprintln!("tunnel-ptp: cannot store the clock role and epoch: {error}");
                    }
                    self.emit(PtpEvent::Stored(stored));
                }
                Output::Grandmaster(grandmaster) => self.emit(PtpEvent::Grandmaster(grandmaster)),
                Output::ForeignAnnounce(foreign) => self.emit(PtpEvent::ForeignAnnounce(foreign)),
            }
        }
        if let Some(run) = &self.machine {
            let (state, valid) = (run.machine.state(), run.machine.time_valid());
            self.clock.set_valid(valid);
            self.sync_fabric_state(state, valid);
        }
    }

    /// Sends one PTP datagram on its path and class, and gives the machine
    /// the transmit timestamp when it asked for it (two-step Sync,
    /// `Delay_Req` t3, [TIME-10]). A send error loses that message only.
    fn transmit(&mut self, now: Instant, net: &mut dyn Net, transmit: &Transmit) {
        let Some(sockets) = self
            .paths
            .iter()
            .find(|sockets| sockets.path == transmit.path)
        else {
            return;
        };
        let (socket, port) = match transmit.class {
            MessageClass::Event => (sockets.event, self.ports.ptp_event),
            MessageClass::General => (sockets.general, self.ports.ptp_general),
        };
        let to = SocketAddrV4::new(transmit.to.address(), port);
        let Ok(sent) = net.send(socket, to, &transmit.bytes) else {
            return;
        };
        if let TimeBase::Hardware(_) = self.time {
            if let Some(key) = transmit.timestamp {
                self.pending_tx
                    .push((key, now.saturating_add(TX_TIMESTAMP_TIMEOUT)));
            }
            return;
        }
        if let (Some(key), Some(at), Some(run)) = (
            transmit.timestamp,
            self.clock.mapping().ptp(sent),
            &mut self.machine,
        ) {
            run.machine.handle_tx_timestamp(now, key, at);
        }
    }

    /// Maps a clock action to the software PTP clock (section 5 of the
    /// host architecture; [PROF-34]) and, on the hardware class, to the
    /// fabric clock.
    fn act(&mut self, now: Instant, action: ClockAction) {
        let fabric = match action {
            ClockAction::Step { delta_ns } => {
                self.clock.step(now, delta_ns);
                Some(FabricAction::Step(delta_ns))
            }
            ClockAction::Frequency(adjust) => {
                self.clock.set_frequency(now, adjust);
                Some(FabricAction::Frequency(adjust))
            }
            ClockAction::SetFromRealTimeClock => {
                let ptp = self.real_time_clock();
                if let Some(ptp) = ptp {
                    self.clock.set_time(now, ptp);
                }
                ptp.map(FabricAction::Seed)
            }
        };
        if let Some(fabric) = fabric {
            self.apply_fabric(fabric);
        }
    }

    /// The real-time clock as TAI.
    fn real_time_clock(&self) -> Option<PtpTimestamp> {
        let offset = self
            .machine
            .as_ref()
            .map_or(TAI_MINUS_UTC, |run| run.utc_offset);
        let utc = i128::try_from(self.host_clock.utc().as_nanos()).unwrap_or(i128::MAX);
        let tai = utc + i128::from(offset) * 1_000_000_000;
        u128::try_from(tai)
            .ok()
            .and_then(|nanos| PtpTimestamp::from_nanos(nanos).ok())
    }

    /// Hardware class: one command to the fabric clock.
    fn apply_fabric(&mut self, action: FabricAction) {
        let TimeBase::Hardware(hardware) = &mut self.time else {
            return;
        };
        match hardware.clock.apply(action) {
            Ok(timeline) => self.timeline = Some(timeline),
            Err(error) => {
                eprintln!("tunnel-ptp: fabric clock {action:?}: {error}");
                hardware.timestamps.note(Miss::ClockError);
            }
        }
    }

    fn emit(&self, event: PtpEvent) {
        // A gone control driver means the device is shutting down.
        self.ends.events.send(event);
    }
}

impl Driver for PtpDriver {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant> {
        while let Some(command) = self.ends.commands.try_recv() {
            self.command(now, net, command);
        }
        self.check_links(now, net);
        self.collect_tx_timestamps(now, net);
        self.read_sockets(now, net);
        self.collect_tx_timestamps(now, net);
        let due = self.machine.as_ref()?.machine.poll_timeout();
        if due.is_some_and(|due| due <= now) {
            let fabric = match &mut self.time {
                TimeBase::Hardware(hardware) => hardware.clock.now(),
                TimeBase::Software => None,
            };
            let clock = fabric
                .or_else(|| self.clock.mapping().ptp(now))
                .unwrap_or_default();
            if let Some(run) = &mut self.machine {
                run.machine.handle_timeout(now, clock);
            }
            self.apply_outputs(now, net);
        }
        let run = self.machine.as_ref()?;
        let wake = run
            .machine
            .poll_timeout()
            .map_or(run.link_check, |due| due.min(run.link_check));
        Some(if self.pending_tx.is_empty() {
            wake
        } else {
            wake.min(now.saturating_add(TX_TIMESTAMP_POLL))
        })
    }
}
