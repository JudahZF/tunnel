//! The clock state machine of 02 section 7, sans-IO.
//!
//! Inputs are received PTP messages with their receive timestamps, transmit
//! timestamps of sent event messages, timer expiry, link changes, clock
//! role and system settings. Outputs are messages to send, clock actions,
//! state changes, authority and epoch events, and values to store. The
//! caller drains outputs with [`ClockMachine::poll_output`] after each
//! input, applies them in order, and calls [`ClockMachine::handle_timeout`]
//! at [`ClockMachine::poll_timeout`].
//!
//! The machine knows two clocks, both owned by the caller:
//!
//! - [`Instant`], a monotonic nanosecond counter, for every timer.
//! - The local PTP clock, which the machine disciplines with
//!   [`ClockAction`]s. Receive and transmit timestamps are readings of it.
//!
//! The off state (not adopted) has no machine: [`ClockMachine::start`] is
//! row 1 (adoption completes) and row 4 (power-on), and dropping the
//! machine is row 3 (release: stop PTP, time is no longer valid). The open
//! profile ([`Profile::Open`]) needs no adoption: its machine starts in row
//! 4. It follows, or with [`OpenMaster`] settings it is master while its
//! own data set is the best.

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::net::Ipv4Addr;
use core::time::Duration;

use tunnel_types::constants::{
    ANNOUNCE_INTERVAL, PTP_EVENT_PORT, PTP_GENERAL_PORT, PTP_MULTICAST_GROUP, SYNC_DITHER,
    T_LISTEN, T_SETTLE,
};
use tunnel_types::{
    ClockRole, ClockState, ControlAddresses, DeviceId, Epoch, Grandmaster, Instant, LatencyClass,
    LinkState, Path, PtpTimestamp, SystemConfig, SystemId, SystemKey,
};

use crate::bmca::{ForeignMaster, ForeignMasters, index};
use crate::dataset::{
    CLOCK_ACCURACY_UNKNOWN, CLOCK_CLASS_MASTER_CAPABLE, ClockDataSet, ClockQuality,
    OFFSET_SCALED_LOG_VARIANCE, TIME_SOURCE_INTERNAL_OSCILLATOR, accepts_priority1,
};
use crate::message::{
    Announce, Body, Correction, Flags, Header, Message, MessageType, PortIdentity, SDO_ID,
};
use crate::servo::{DelayFilter, FrequencyAdjust, PPT, Servo, Tuning};
use crate::timing::{
    ANNOUNCE_RECEIPT_TIMEOUT, DELAY_REQ_INTERVAL_MIN, Intervals, LOCK_COUNT, LOG_INTERVAL_MAX,
    LOG_INTERVAL_MIN, log_interval, nanos_of,
};
use crate::tlv::{AnnounceContext, AnnounceError, TunnelTlv, VerifiedAnnounce, seal_announce};

/// The most [`Output::ForeignAnnounce`] reports in one second. Announce
/// messages are not authenticated, so a flood of forged ones must not flood
/// the master's control thread (PF-2, [NET-24]). Real foreign masters send
/// 1 to 8 Announce messages per second each.
const FOREIGN_REPORTS_PER_SECOND: u8 = 32;

/// Host class: after a change of the parent port ([AB-19]) the servo
/// windows fill again on the new port, and the lock holds at most this long
/// on the Sync estimate alone ([TIME-54]). 8 Syncs take 1 s, and 8
/// `Delay_Req` exchanges at most 2 s.
const PORT_CHANGE_FILL: Duration = Duration::from_secs(3);

/// Open profile: the Sync interval before the parent's first Sync. 2 s is
/// the longest that the AES67 media profile and the IEEE 1588 default
/// profile allow (logSyncInterval 1), so `T_sync_rx` does not expire before
/// a slow master's first Sync.
const OPEN_FIRST_SYNC_INTERVAL: Duration = Duration::from_secs(2);

/// Open profile: good Syncs in a row that lock the clock (row 10), twice
/// the 32 Sync intervals (KP / KI of the host loop) in which the integral
/// term settles. Until it settles, the projection of the older Syncs
/// biases `offset_f` low. The Tunnel profile's [`LOCK_COUNT`] relies on
/// the delay floor, which takes about 190 Syncs to settle at its rates. A
/// master with other rates or a quiet path can settle it far sooner. In
/// the simulation (6 master configurations × 24 seeds), 8 let followers of
/// a 1 s Sync lock up to 168 µs off, and 64 kept every Locked sample
/// within 40 µs.
const OPEN_LOCK_COUNT: u8 = 64;

/// The PTP profile that a clock state machine runs.
#[derive(Clone, Debug)]
pub enum Profile {
    /// The Tunnel profile of an adopted device (02 sections 4 to 7): only
    /// valid Tunnel Announce messages count ([TIME-23]), `Delay_Req` goes
    /// by unicast ([TIME-09]), and a master-capable device claims and
    /// serves the system with epochs and authority.
    Tunnel {
        /// The system ID.
        system_id: SystemId,
        /// The system key.
        key: SystemKey,
        /// Whether the device is master-capable (capabilities key 1).
        master_capable: bool,
        /// The control socket addresses for the Tunnel TLV. A path B
        /// address makes this an A/B device with PTP port 2 on path B
        /// ([AB-16]).
        control: ControlAddresses,
    },
    /// A clock of the IEEE 1588 default profile, such as an AES67
    /// media-profile clock, on path A. It needs no system key, so it runs
    /// without adoption. Without `master` it is a slave-only follower.
    /// With `master` it also takes part in the BMCA with its own data set.
    ///
    /// Every Announce of the domain counts in the BMCA, from the
    /// grandmaster or from a boundary clock, and its TLVs are ignored. The
    /// Announce timers follow the sender's logMessageInterval, `Delay_Req`
    /// goes to the multicast group, and its spacing respects the parent's
    /// logMinDelayReqInterval. There are no epochs, no authority and
    /// nothing to store. Sync, the servo and the clock states are those of
    /// the Tunnel profile, with the timers scaled to the parent's Sync and
    /// `Delay_Req` intervals: `T_sync_rx`, the loop gains, and the servo's
    /// `Delay_Req` ages and timeouts. Sample counts do not scale, so a
    /// master with long intervals locks later, and the lock needs
    /// [`OPEN_LOCK_COUNT`] good Syncs.
    ///
    /// A clock with `master` listens for announceReceiptTimeout (3) of its
    /// Announce intervals. When no foreign master is better, it sets its
    /// clock from the real-time clock (if the clock is not valid yet) and
    /// goes to the master state at once: a grandmaster has no
    /// qualification time. As master it sends plain Announce messages (no
    /// TLV) and two-step Sync and `Follow_Up` to the multicast group, at
    /// its own intervals, and answers each `Delay_Req` with a multicast
    /// `Delay_Resp`. A better foreign master that qualifies (2 Announce
    /// messages in 4 of its Announce intervals) makes it follow at once.
    /// When the records of every better master end (3 of their Announce
    /// intervals), it is master again, on its own time base.
    Open {
        /// The master settings, or `None` for a slave-only follower.
        master: Option<OpenMaster>,
    },
}

/// The master settings of an open-profile clock ([`Profile::Open`]).
///
/// The [`Default`] suits a PC with software timestamps on an AES67
/// network: priority1 250 and clockClass 248, so any real grandmaster
/// wins, and the default intervals of the AES67 media profile (AES67-2018
/// Annex A): Announce every 2 s, Sync and `Delay_Req` every 125 ms. The
/// announceReceiptTimeout is 3, the AES67 default, and is fixed.
///
/// Each logMessageInterval is limited to −7 to 5 (about 8 ms to 32 s).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct OpenMaster {
    /// priority1.
    pub priority1: u8,
    /// priority2.
    pub priority2: u8,
    /// clockClass, clockAccuracy and offsetScaledLogVariance.
    pub quality: ClockQuality,
    /// logAnnounceInterval.
    pub log_announce_interval: i8,
    /// logSyncInterval.
    pub log_sync_interval: i8,
    /// logMinDelayReqInterval, which each `Delay_Resp` carries.
    pub log_min_delay_req_interval: i8,
}

impl Default for OpenMaster {
    /// priority1 250, priority2 128, clockClass 248, clockAccuracy `0xFE`
    /// (unknown), offsetScaledLogVariance `0xFFFF` (not computed),
    /// logAnnounceInterval 1, logSyncInterval −3, logMinDelayReqInterval −3.
    fn default() -> Self {
        Self {
            priority1: 250,
            priority2: 128,
            quality: ClockQuality {
                clock_class: CLOCK_CLASS_MASTER_CAPABLE,
                clock_accuracy: CLOCK_ACCURACY_UNKNOWN,
                offset_scaled_log_variance: OFFSET_SCALED_LOG_VARIANCE,
            },
            log_announce_interval: 1,
            log_sync_interval: -3,
            log_min_delay_req_interval: -3,
        }
    }
}

impl Profile {
    /// Returns whether the device may become master: a master-capable
    /// device of the Tunnel profile, or an open-profile clock with master
    /// settings.
    const fn master_capable(&self) -> bool {
        matches!(
            self,
            Self::Tunnel {
                master_capable: true,
                ..
            } | Self::Open { master: Some(_) }
        )
    }

    /// Returns the parent's intervals until its messages give them: the
    /// Tunnel profile's, or in the open profile the longest Sync interval.
    const fn first_intervals(&self) -> Intervals {
        match self {
            Self::Tunnel { .. } => Intervals::TUNNEL,
            Self::Open { .. } => Intervals {
                sync: OPEN_FIRST_SYNC_INTERVAL,
                ..Intervals::TUNNEL
            },
        }
    }

    /// Returns the good Syncs in a row that lock the clock (row 10).
    const fn lock_count(&self) -> u8 {
        match self {
            Self::Tunnel { .. } => LOCK_COUNT,
            Self::Open { .. } => OPEN_LOCK_COUNT,
        }
    }

    /// Returns the logMessageInterval that the device sends in a message
    /// type: the Tunnel profile's (02 section 4), or an open master's own.
    fn log_message_interval(&self, message_type: MessageType) -> i8 {
        let Self::Open {
            master: Some(master),
        } = self
        else {
            return message_type.log_message_interval();
        };
        let log = match message_type {
            MessageType::Announce => master.log_announce_interval,
            MessageType::Sync | MessageType::FollowUp => master.log_sync_interval,
            MessageType::DelayResp => master.log_min_delay_req_interval,
            MessageType::DelayReq => return message_type.log_message_interval(),
        };
        log.clamp(LOG_INTERVAL_MIN, LOG_INTERVAL_MAX)
    }

    /// Returns the interval of the master's Announce or Sync messages.
    fn master_interval(&self, message_type: MessageType) -> Duration {
        log_interval(self.log_message_interval(message_type))
    }

    /// Returns how long the device listens before it claims: `T_listen`
    /// ([TIME-26]), or in the open profile announceReceiptTimeout of its
    /// Announce intervals (clause 9.2.6.12).
    fn listen_time(&self) -> Duration {
        match self {
            Self::Tunnel { .. } => T_LISTEN,
            Self::Open { .. } => self
                .master_interval(MessageType::Announce)
                .saturating_mul(ANNOUNCE_RECEIPT_TIMEOUT),
        }
    }

    /// Returns whether PTP port 2 runs on path B: only on an A/B device of
    /// the Tunnel profile ([AB-16]).
    const fn has_path_b(&self) -> bool {
        matches!(
            self,
            Self::Tunnel {
                control: ControlAddresses { b: Some(_), .. },
                ..
            }
        )
    }
}

/// The settings of a clock state machine. They are fixed for its life,
/// except `transparent_clocks` ([`ClockMachine::set_system_config`]).
#[derive(Clone, Debug)]
pub struct ClockConfig {
    /// The device ID: the PTP clockIdentity.
    pub device_id: DeviceId,
    /// The PTP profile, with the system settings of the Tunnel profile.
    pub profile: Profile,
    /// The system's PTP domainNumber, 0 to 127.
    pub domain: u8,
    /// The latency class (capabilities key 0).
    pub latency_class: LatencyClass,
    /// `system-config` key 7: selects the bounds A and S (02 section 8).
    pub transparent_clocks: bool,
    /// The TAI − UTC offset in seconds, if the device knows it. It sets
    /// currentUtcOffset and currentUtcOffsetValid ([TIME-21]).
    pub utc_offset: Option<i16>,
    /// A random seed from the caller, different on each device. It spaces
    /// `Delay_Req` messages ([TIME-09]) and dithers Sync messages
    /// ([TIME-53]).
    pub seed: u64,
}

/// The values that the device stores in non-volatile memory ([TIME-19]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StoredClock {
    /// priority1 and priority2.
    pub role: ClockRole,
    /// `E_s`: the highest epoch seen in a valid Tunnel Announce or used as
    /// master ([TIME-24]).
    pub epoch: Epoch,
}

/// A received PTP datagram.
#[derive(Clone, Copy, Debug)]
pub struct Received<'a> {
    /// The path (PTP port) it arrived on.
    pub path: Path,
    /// The IPv4 source address.
    pub source: Ipv4Addr,
    /// The UDP payload.
    pub bytes: &'a [u8],
    /// The local PTP clock at reception. Event messages need it.
    pub timestamp: Option<PtpTimestamp>,
}

/// Where a datagram goes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Target {
    /// The PTP multicast group 224.0.1.129, with the system's PTP TTL.
    Multicast,
    /// One device, with TTL 64.
    Unicast(Ipv4Addr),
}

impl Target {
    /// Returns the destination IPv4 address.
    pub const fn address(self) -> Ipv4Addr {
        match self {
            Self::Multicast => PTP_MULTICAST_GROUP,
            Self::Unicast(address) => address,
        }
    }
}

/// The PTP message class, which selects the UDP port.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MessageClass {
    /// Event messages, UDP port 319.
    Event,
    /// General messages, UDP port 320.
    General,
}

impl MessageClass {
    /// Returns the destination UDP port.
    pub const fn port(self) -> u16 {
        match self {
            Self::Event => PTP_EVENT_PORT,
            Self::General => PTP_GENERAL_PORT,
        }
    }
}

/// Names a sent event message whose transmit timestamp the machine needs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TxTimestampKey {
    /// The path it was sent on.
    pub path: Path,
    /// Sync or `Delay_Req`.
    pub message_type: MessageType,
    /// Its sequenceId.
    pub sequence_id: u16,
}

/// A datagram to send, with the system's PTP DSCP ([TIME-08]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transmit {
    /// The path (PTP port) to send on.
    pub path: Path,
    /// The destination.
    pub to: Target,
    /// The message class: the destination UDP port.
    pub class: MessageClass,
    /// The UDP payload.
    pub bytes: Vec<u8>,
    /// When set, report the transmit timestamp (the local PTP clock when
    /// the message left) with [`ClockMachine::handle_tx_timestamp`].
    pub timestamp: Option<TxTimestampKey>,
}

/// An action on the local PTP clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClockAction {
    /// Add `delta_ns` nanoseconds to the local PTP clock (02 section 7.4,
    /// rows 9 and 11). The caller must restart media as [TIME-36] says.
    Step {
        /// The step, in nanoseconds.
        delta_ns: i128,
    },
    /// Run the local PTP clock at its nominal rate × (1 + adjustment).
    Frequency(FrequencyAdjust),
    /// Set the local PTP clock from the local real-time clock, as TAI
    /// (rows 2 and 6). Time is valid from now on ([TIME-37]).
    SetFromRealTimeClock,
}

/// A change of the Tunnel master role ([ROUTE-14]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Authority {
    /// Start authority with epoch `E_m` ([ROUTE-15]). `E_s` and `E_acc` are
    /// `epoch`: the [`Output::Store`] before it carries `E_s`.
    Start {
        /// `E_m`.
        epoch: Epoch,
    },
    /// Stop authority at once ([ROUTE-16], [TIME-29]).
    Stop,
    /// The master moved to a new epoch: store it as `E_acc` and restart the
    /// rebuild (rows 18 and 19, [ROUTE-12]).
    NewEpoch {
        /// The new `E_m`.
        epoch: Epoch,
    },
}

/// An Announce on the system's domain that failed [TIME-22] checks 1 to 6,
/// received in the master state. The master counts these for preflight
/// check PF-2 ([TIME-23]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ForeignAnnounce {
    /// The path it arrived on.
    pub path: Path,
    /// Its sourcePortIdentity.
    pub source: PortIdentity,
    /// Its IPv4 source address.
    pub address: Ipv4Addr,
    /// The check that failed.
    pub error: AnnounceError,
}

/// An output of the clock state machine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Output {
    /// Send a datagram.
    Transmit(Transmit),
    /// Act on the local PTP clock.
    Clock(ClockAction),
    /// The clock state changed (`status` key 2).
    State(ClockState),
    /// The Tunnel master role or epoch changed.
    Authority(Authority),
    /// Store these values before any later output takes effect
    /// ([TIME-18], [TIME-24], [ROUTE-11]).
    Store(StoredClock),
    /// The current grandmaster G of [ROUTE-09] changed, or its epoch or
    /// established flag changed.
    Grandmaster(Option<Grandmaster>),
    /// A foreign or forged Announce, for preflight ([TIME-23]).
    ForeignAnnounce(ForeignAnnounce),
}

/// [`ClockMachine::create_system`] needs a master-capable device (02
/// section 7.4, row 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the device is not master-capable")]
pub struct NotMasterCapable;

/// A clock role with a priority1 that the device must not take
/// ([TIME-17]). Reply `CAPABILITY` to the Stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("priority1 {0} is not valid for this device")]
pub struct RoleRejected(pub u8);

/// The selected master and the port it is selected on (02 section 7.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Parent {
    identity: DeviceId,
    path: Path,
    /// When the parent or its port was selected: `T_sync_rx` runs from here
    /// until the first Sync.
    since: Instant,
}

/// The BMCA state decision (clause 9.3.3) for an ordinary clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Recommendation {
    /// SLAVE with this foreign master as parent: "selects F".
    Follow(DeviceId),
    /// MASTER: "recommends own clock".
    OwnClock,
    /// LISTENING: a slaveOnly clock with no foreign master.
    Listen,
}

/// The timestamps of one Sync: t1, t2 and the summed correction in
/// nanoseconds.
#[derive(Clone, Copy, Debug)]
struct SyncTimes {
    t1: PtpTimestamp,
    t2: PtpTimestamp,
    correction: i64,
}

/// A two-step Sync that waits for its `Follow_Up`.
#[derive(Clone, Copy, Debug)]
struct PendingSync {
    sequence_id: u16,
    t2: PtpTimestamp,
    correction: Correction,
}

/// A sent `Delay_Req` that waits for its `Delay_Resp`.
#[derive(Clone, Copy, Debug)]
struct PendingDelayReq {
    sequence_id: u16,
    t3: Option<PtpTimestamp>,
}

/// The state of one PTP port.
#[derive(Clone, Copy, Debug, Default)]
struct Port {
    up: bool,
    announce_sequence: u16,
    sync_sequence: u16,
    delay_req_sequence: u16,
    /// Master: the Sync that waits for its transmit timestamp.
    follow_up: Option<u16>,
    /// Follower: the IPv4 address of the parent's Sync ([TIME-09]).
    sync_source: Option<Ipv4Addr>,
    /// Follower: when the parent's last Sync arrived on this port.
    sync_seen: Option<Instant>,
    two_step: Option<PendingSync>,
    last_sync: Option<SyncTimes>,
    delay_req: Option<PendingDelayReq>,
    delay_req_due: Option<Instant>,
    delay: DelayFilter,
}

impl Port {
    /// Forgets what this port learned from the parent.
    fn forget_parent(&mut self) {
        self.sync_source = None;
        self.sync_seen = None;
        self.forget_timeline(true);
    }

    /// Forgets timestamps of the old timeline after a clock step. The path
    /// delay does not depend on the offset, so it stays, except in the host
    /// class (`noisy`, [TIME-54]): an exchange across a time jump mixes two
    /// timelines, and its long window would keep that for minutes.
    fn forget_timeline(&mut self, noisy: bool) {
        self.two_step = None;
        self.last_sync = None;
        self.delay_req = None;
        if noisy {
            self.delay = DelayFilter::default();
        }
    }
}

/// The clock state machine of one adopted device (02 section 7), or of an
/// open-profile clock ([`Profile::Open`]). It implements [TIME-25].
#[derive(Clone, Debug)]
pub struct ClockMachine {
    config: ClockConfig,
    stored: StoredClock,
    state: ClockState,
    /// `E_m`, while in the master state.
    master_epoch: Epoch,
    time_valid: bool,
    ports: [Port; 2],
    foreign: ForeignMasters,
    parent: Option<Parent>,
    servo: Servo,
    good_count: u8,
    bad_count: u8,
    /// Consecutive Syncs with |`offset_f`| > S in the locked state (row 11).
    over_count: u8,
    listen_until: Option<Instant>,
    settle_until: Option<Instant>,
    announce_due: Option<Instant>,
    /// The next Sync: its grid point plus a random dither ([TIME-53]).
    sync_due: Option<Instant>,
    /// The grid point of `sync_due`. `None` starts a new grid at
    /// `sync_due`.
    sync_grid: Option<Instant>,
    random: u64,
    outputs: VecDeque<Output>,
    reported: Option<Grandmaster>,
    /// `offset_f` with the largest magnitude since the last Status.
    status_offset: Option<i128>,
    /// Host class: the end of the lock on the Sync estimate alone after a
    /// change of the parent port ([AB-19], [TIME-54]). The first change
    /// after the offset last qualified sets it; later changes do not move
    /// it (R5-2).
    port_grace: Option<Instant>,
    /// The start of the current second of foreign Announce reports, and the
    /// reports in it.
    foreign_reports: (Instant, u8),
    /// The parent's Sync interval and the shortest `Delay_Req` interval:
    /// fixed in the Tunnel profile; in the open profile from the parent's
    /// Sync, and its logMinDelayReqInterval when that is longer than
    /// [`DELAY_REQ_INTERVAL_MIN`].
    intervals: Intervals,
}

impl ClockMachine {
    fn new(config: ClockConfig, stored: StoredClock) -> Self {
        let mut ports = [Port::default(); 2];
        ports[0].up = true;
        ports[1].up = config.profile.has_path_b();
        // xorshift needs a non-zero state.
        let random = if config.seed == 0 {
            0x9e37_79b9_7f4a_7c15
        } else {
            config.seed
        };
        let servo = Servo::new(Tuning::of(config.latency_class));
        let intervals = config.profile.first_intervals();
        Self {
            config,
            stored,
            state: ClockState::Listening,
            master_epoch: Epoch(0),
            time_valid: false,
            ports,
            foreign: ForeignMasters::default(),
            parent: None,
            servo,
            good_count: 0,
            bad_count: 0,
            over_count: 0,
            listen_until: None,
            settle_until: None,
            announce_due: None,
            sync_due: None,
            sync_grid: None,
            random,
            outputs: VecDeque::new(),
            reported: None,
            status_offset: None,
            port_grace: None,
            foreign_reports: (Instant::ZERO, 0),
            intervals,
        }
    }

    /// Starts the machine in the listening state, with every configured
    /// path up: at power-on with a stored system key (row 4), or when
    /// adoption completes (row 1). Report links that are down with
    /// [`set_link`](Self::set_link).
    ///
    /// Implements the boot rule of [TIME-19]: a stored priority1 of 1
    /// becomes 128, and a device that is not master-capable uses 255. A
    /// changed value is stored ([`Output::Store`]). Time is not valid until
    /// the clock is set. The open profile stores nothing and takes its
    /// data set from [`OpenMaster`], so `stored` only seeds the role that
    /// [`stored`](Self::stored) reports.
    pub fn start(config: ClockConfig, stored: StoredClock, now: Instant) -> Self {
        let mut machine = Self::new(config, stored);
        let priority1 = match (
            machine.config.profile.master_capable(),
            stored.role.priority1,
        ) {
            (false, _) => ClockRole::PRIORITY1_NOT_MASTER_CAPABLE,
            (true, ClockRole::PRIORITY1_MASTER) => ClockRole::PRIORITY1_MASTER_CAPABLE,
            (true, priority1) => priority1,
        };
        if priority1 != stored.role.priority1 {
            machine.set_priority1(priority1);
        }
        machine.listen_until = Some(now.saturating_add(machine.config.profile.listen_time()));
        machine
    }

    /// Creates a system: the device enters the master state at once with
    /// epoch 1 and priority1 1 (02 section 7.4, row 2). Outputs store the
    /// values, set the clock from the real-time clock and start authority.
    /// The first Announce and Sync go out at the next
    /// [`handle_timeout`](Self::handle_timeout).
    ///
    /// # Errors
    ///
    /// [`NotMasterCapable`] when the device is not master-capable, or runs
    /// the open profile, which has no system.
    pub fn create_system(
        config: ClockConfig,
        priority2: u8,
        now: Instant,
    ) -> Result<Self, NotMasterCapable> {
        if !matches!(
            config.profile,
            Profile::Tunnel {
                master_capable: true,
                ..
            }
        ) {
            return Err(NotMasterCapable);
        }
        let epoch = Epoch(1);
        let stored = StoredClock {
            role: ClockRole {
                priority1: ClockRole::PRIORITY1_MASTER,
                priority2,
            },
            epoch,
        };
        let mut machine = Self::new(config, stored);
        machine.master_epoch = epoch;
        machine.store();
        machine.push(Output::Clock(ClockAction::SetFromRealTimeClock));
        machine.time_valid = true;
        machine.push(Output::Authority(Authority::Start { epoch }));
        machine.set_state(ClockState::Master);
        machine.announce_due = Some(now);
        machine.sync_due = Some(now);
        machine.sync_grid = None;
        Ok(machine)
    }

    // ------------------------------------------------------------ inputs

    /// Handles a received PTP datagram. Messages that are malformed, of
    /// another domain or sdoId, of a type the profile does not use
    /// ([TIME-13]), or Announce messages that the profile does not count
    /// (in the Tunnel profile, those that are not valid Tunnel Announce
    /// messages, [TIME-23]) are ignored.
    pub fn handle_message(&mut self, now: Instant, received: Received<'_>) {
        self.run_timers(now);
        if self.port_up(received.path) {
            self.dispatch(now, received);
        }
        self.report_grandmaster();
    }

    /// Handles the transmit timestamp of a Sync or `Delay_Req` that an
    /// [`Output::Transmit`] asked for.
    pub fn handle_tx_timestamp(&mut self, now: Instant, key: TxTimestampKey, at: PtpTimestamp) {
        self.run_timers(now);
        let port = index(key.path);
        match key.message_type {
            MessageType::Sync
                if self.state_is_master()
                    && self.ports[port].follow_up == Some(key.sequence_id) =>
            {
                self.ports[port].follow_up = None;
                self.send_follow_up(key.path, key.sequence_id, at);
            }
            MessageType::DelayReq if self.following() => {
                let request = self.ports[port]
                    .delay_req
                    .as_mut()
                    .filter(|request| request.sequence_id == key.sequence_id);
                if let Some(request) = request {
                    request.t3 = Some(at);
                }
            }
            _ => {}
        }
        self.report_grandmaster();
    }

    /// Runs the timers that are due and sends the messages that are due.
    /// `clock` is the local PTP clock now: it sets the origin timestamps.
    pub fn handle_timeout(&mut self, now: Instant, clock: PtpTimestamp) {
        self.run_timers(now);
        if self.state_is_master() {
            if let Some(due) = self.announce_due.filter(|&due| now >= due) {
                let interval = self.config.profile.master_interval(MessageType::Announce);
                self.announce_due = Some(next_due(due, now, interval));
                self.send_announces(clock);
            }
            if let Some(due) = self.sync_due.filter(|&due| now >= due) {
                // [TIME-53]: a fixed grid plus a new random dither for each
                // Sync. A follower that stamps Syncs at a NAPI poll then sees
                // an independent deferral on each Sync, even when its poll
                // grid holds its phase against the Sync grid for seconds.
                let interval = self.config.profile.master_interval(MessageType::Sync);
                let grid = next_due(self.sync_grid.unwrap_or(due), now, interval);
                self.sync_grid = Some(grid);
                self.sync_due = Some(grid.saturating_add(self.random_below(SYNC_DITHER)));
                self.send_syncs(clock);
            }
        }
        if self.following() {
            self.send_delay_reqs(now, clock);
        }
        self.report_grandmaster();
    }

    /// Reports the link state of a path. A link-up after every path was
    /// down restarts listening (row 4; row 4a for a master). A link-down
    /// drops the Announce records of the path; the parent port moves to the
    /// other path or the clock enters holdover ([AB-19], [AB-20]). While
    /// every link is down the device does not claim.
    pub fn set_link(&mut self, now: Instant, path: Path, up: bool) {
        if !self.port_configured(path) {
            return;
        }
        self.run_timers(now);
        let any_up_before = self.any_link_up();
        let port = &mut self.ports[index(path)];
        if port.up != up {
            port.up = up;
            if up && !any_up_before {
                self.listen(now);
            } else if !up {
                port.forget_parent();
                self.foreign.clear_path(path);
                self.run_timers(now);
            }
        }
        self.report_grandmaster();
    }

    /// Applies a committed clock role (05, change `[5, clock-role]`). The
    /// open profile has no clock role: its data set comes from
    /// [`OpenMaster`].
    ///
    /// # Errors
    ///
    /// [`RoleRejected`] when priority1 is not valid for the device
    /// ([TIME-17]). Nothing changes.
    pub fn set_clock_role(&mut self, now: Instant, role: ClockRole) -> Result<(), RoleRejected> {
        if !accepts_priority1(self.config.profile.master_capable(), role.priority1) {
            return Err(RoleRejected(role.priority1));
        }
        self.run_timers(now);
        if role != self.stored.role {
            self.stored.role = role;
            self.store();
        }
        self.decide(now);
        self.report_grandmaster();
        Ok(())
    }

    /// Applies a committed `system-config`. Only key 7 (transparent clocks)
    /// changes the clock: it selects the bounds A and S (02 section 8).
    pub fn set_system_config(&mut self, config: &SystemConfig) {
        self.config.transparent_clocks = config.transparent_clocks;
    }

    /// Notes an epoch `e` that the master read from a device: the envelope
    /// epoch of a Register or Status, or `STALE_EPOCH` key 4. In the master
    /// state with `e > E_m`, `E_m` becomes max(e, `E_s`) + 1 ([ROUTE-12]).
    pub fn note_device_epoch(&mut self, now: Instant, epoch: Epoch) {
        self.run_timers(now);
        if self.master_epoch().is_some_and(|master| epoch > master) {
            self.raise_epoch(epoch);
        }
        self.report_grandmaster();
    }

    // ------------------------------------------------------------ outputs and queries

    /// Returns the next output, in order.
    pub fn poll_output(&mut self) -> Option<Output> {
        self.outputs.pop_front()
    }

    /// Returns the next deadline. Call [`handle_timeout`](Self::handle_timeout)
    /// when the monotonic clock reaches it. An earlier call does no harm.
    pub fn poll_timeout(&self) -> Option<Instant> {
        let master = self.state_is_master();
        let following = self.following();
        let sync_rx = matches!(self.state, ClockState::Acquiring | ClockState::Locked)
            .then(|| self.parent.map(|parent| self.sync_deadline(parent)))
            .flatten();
        let delay_req = |path| {
            self.ports[index(path)]
                .delay_req_due
                .filter(|_| following && self.port_configured(path))
        };
        [
            self.foreign.next_deadline(),
            self.listen_until,
            self.settle_until,
            self.announce_due.filter(|_| master),
            self.sync_due.filter(|_| master),
            sync_rx,
            delay_req(Path::A),
            delay_req(Path::B),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Returns the clock state (`status` key 2).
    pub const fn state(&self) -> ClockState {
        self.state
    }

    /// Returns whether the clock carries system time (02 section 7.2,
    /// `time_valid`). Media runs only while it does ([TIME-37]).
    pub const fn time_valid(&self) -> bool {
        self.time_valid
    }

    /// Returns the stored values.
    pub const fn stored(&self) -> StoredClock {
        self.stored
    }

    /// Returns `E_m` in the master state of the Tunnel profile. `None` in
    /// the open profile, which has no epochs.
    pub fn master_epoch(&self) -> Option<Epoch> {
        (self.state == ClockState::Master && matches!(self.config.profile, Profile::Tunnel { .. }))
            .then_some(self.master_epoch)
    }

    /// Returns the current grandmaster G of [ROUTE-09]: the parent while
    /// the device follows it and its Announce records live. `None` in the
    /// open profile, whose masters carry no Tunnel TLV.
    pub fn grandmaster(&self) -> Option<Grandmaster> {
        let parent = self.parent.filter(|_| self.following())?;
        let tlv = self.foreign.get(parent.identity)?.tlv?;
        Some(Grandmaster {
            device: parent.identity,
            epoch: tlv.epoch,
            established: tlv.established,
            control: tlv.control,
        })
    }

    /// Returns the grandmasterIdentity of the parent while the device
    /// follows it and its Announce records live, in either profile.
    pub fn grandmaster_identity(&self) -> Option<DeviceId> {
        let parent = self.parent.filter(|_| self.following())?;
        self.foreign
            .get(parent.identity)
            .map(|master| master.data.identity)
    }

    /// Returns the parent port while the device follows a parent ([AB-19]).
    pub fn parent_path(&self) -> Option<Path> {
        self.parent
            .filter(|_| self.following())
            .map(|parent| parent.path)
    }

    /// Returns the link state of each path (`status` key 5, [AB-15]).
    pub fn links(&self) -> LinkState {
        LinkState {
            a: self.ports[0].up,
            b: self.port_configured(Path::B).then_some(self.ports[1].up),
        }
    }

    /// Returns the own data set that the device announces and compares:
    /// [TIME-16] in the Tunnel profile, the [`OpenMaster`] settings of an
    /// open master, or slave-only for an open follower.
    pub const fn own_data_set(&self) -> ClockDataSet {
        match &self.config.profile {
            Profile::Open {
                master: Some(master),
            } => ClockDataSet {
                priority1: master.priority1,
                quality: master.quality,
                priority2: master.priority2,
                identity: self.config.device_id,
            },
            profile => ClockDataSet::tunnel(
                self.config.device_id,
                self.config.latency_class,
                profile.master_capable(),
                self.stored.role,
            ),
        }
    }

    /// Returns the Status offset (`status` key 3) and starts a new Status
    /// interval: the `offset_f` with the largest magnitude since the last
    /// call, in nanoseconds, local time minus master time, saturated to
    /// 32 bits. 0 in the claiming and master states, and when no Sync
    /// arrived. Implements [TIME-30].
    pub fn take_status_offset(&mut self) -> i32 {
        let offset = self.status_offset.take().unwrap_or(0);
        if self.state_is_master() {
            return 0;
        }
        let limited = offset.clamp(i128::from(i32::MIN), i128::from(i32::MAX));
        i32::try_from(limited).unwrap_or_default()
    }

    // ------------------------------------------------------------ messages

    fn dispatch(&mut self, now: Instant, received: Received<'_>) {
        let Ok(message) = Message::decode(received.bytes) else {
            return;
        };
        let header = message.header;
        match message.body {
            Body::Announce(announce) => self.on_announce(now, received, &header, &announce),
            _ if header.domain != self.config.domain || header.sdo_id != SDO_ID => {}
            Body::Sync { origin_timestamp } => {
                self.on_sync(now, received, &header, origin_timestamp);
            }
            Body::FollowUp {
                precise_origin_timestamp,
            } => self.on_follow_up(now, received, &header, precise_origin_timestamp),
            Body::DelayReq { .. } => self.on_delay_req(received, &header),
            Body::DelayResp {
                receive_timestamp,
                requesting_port,
            } => self.on_delay_resp(now, received, &header, receive_timestamp, requesting_port),
        }
    }

    fn on_announce(
        &mut self,
        now: Instant,
        received: Received<'_>,
        header: &Header,
        announce: &Announce,
    ) {
        let Profile::Tunnel { system_id, key, .. } = &self.config.profile else {
            // Clause 9.3.2.5: not the device's own Announce, and stepsRemoved
            // below 255. The sender may be a boundary clock.
            if header.domain == self.config.domain
                && header.sdo_id == SDO_ID
                && header.source.clock != self.config.device_id
                && announce.steps_removed < 255
            {
                let interval = log_interval(header.log_message_interval);
                self.foreign.record(
                    now,
                    received.path,
                    header,
                    announce.grandmaster,
                    None,
                    interval,
                );
                self.decide(now);
            }
            return;
        };
        let context = AnnounceContext {
            key,
            system_id: *system_id,
            domain: self.config.domain,
            own_id: self.config.device_id,
            reference_epoch: self.reference_epoch(),
        };
        match context.validate(received.bytes) {
            Ok(valid) => self.on_valid_announce(now, received.path, &valid),
            Err(error) => {
                let foreign = error.check().is_some_and(|check| check <= 6);
                if foreign
                    && self.state == ClockState::Master
                    && header.domain == self.config.domain
                    && self.take_foreign_report(now)
                {
                    self.push(Output::ForeignAnnounce(ForeignAnnounce {
                        path: received.path,
                        source: header.source,
                        address: received.source,
                        error,
                    }));
                }
            }
        }
    }

    /// Takes one foreign Announce report from the budget of the current
    /// second ([`FOREIGN_REPORTS_PER_SECOND`]). Returns false when the
    /// budget is spent.
    fn take_foreign_report(&mut self, now: Instant) -> bool {
        let (start, sent) = &mut self.foreign_reports;
        if now.saturating_since(*start) >= Duration::from_secs(1) {
            *start = now;
            *sent = 0;
        }
        let allowed = *sent < FOREIGN_REPORTS_PER_SECOND;
        *sent += u8::from(allowed);
        allowed
    }

    /// Returns the reference epoch of [TIME-22] check 8.
    fn reference_epoch(&self) -> Option<Epoch> {
        match self.state {
            ClockState::Acquiring | ClockState::Locked | ClockState::Holdover => self
                .parent
                .and_then(|parent| self.foreign.get(parent.identity)?.tlv)
                .map(|tlv| tlv.epoch),
            ClockState::Master => Some(self.master_epoch),
            ClockState::Listening | ClockState::Claiming => None,
        }
    }

    fn on_valid_announce(&mut self, now: Instant, path: Path, valid: &VerifiedAnnounce) {
        let tlv = valid.tlv;
        // TIME-26: never take over an established master with a stale
        // priority1 of 1.
        if self.state == ClockState::Listening
            && tlv.established
            && self.stored.role.priority1 == ClockRole::PRIORITY1_MASTER
        {
            self.set_priority1(ClockRole::PRIORITY1_MASTER_CAPABLE);
        }
        // TIME-24.
        if tlv.epoch > self.stored.epoch {
            self.stored.epoch = tlv.epoch;
            self.store();
        }
        self.foreign.record(
            now,
            path,
            &valid.header,
            valid.announce.grandmaster,
            Some(tlv),
            ANNOUNCE_INTERVAL,
        );
        if self.state == ClockState::Master && tlv.established && tlv.epoch > self.master_epoch {
            // Row 17: an established master with a higher epoch wins,
            // whatever BMCA says.
            self.follow(now, valid.announce.grandmaster.identity);
            return;
        }
        self.decide(now);
        let same_established = tlv.established && tlv.epoch == self.master_epoch;
        let higher_claimer = !tlv.established && tlv.epoch > self.master_epoch;
        if self.state == ClockState::Master && (same_established || higher_claimer) {
            // Rows 18 and 19: BMCA still recommends own clock.
            self.raise_epoch(self.stored.epoch);
        }
    }

    fn on_sync(
        &mut self,
        now: Instant,
        received: Received<'_>,
        header: &Header,
        origin: PtpTimestamp,
    ) {
        let Some(t2) = received.timestamp else {
            return;
        };
        if !self.accepts_from_parent(received.path, header.source) {
            return;
        }
        if let Some(interval) = self.parent_interval(header) {
            self.intervals.sync = interval;
        }
        let port = &mut self.ports[index(received.path)];
        port.sync_seen = Some(now);
        port.sync_source = Some(received.source);
        if header.flags.contains(Flags::TWO_STEP) {
            port.two_step = Some(PendingSync {
                sequence_id: header.sequence_id,
                t2,
                correction: header.correction,
            });
        } else {
            let times = SyncTimes {
                t1: origin,
                t2,
                correction: header.correction.nanos(),
            };
            self.on_sync_times(now, received.path, times);
        }
    }

    fn on_follow_up(
        &mut self,
        now: Instant,
        received: Received<'_>,
        header: &Header,
        t1: PtpTimestamp,
    ) {
        if !self.accepts_from_parent(received.path, header.source) {
            return;
        }
        let pending = self.ports[index(received.path)]
            .two_step
            .take_if(|pending| pending.sequence_id == header.sequence_id);
        if let Some(pending) = pending {
            let times = SyncTimes {
                t1,
                t2: pending.t2,
                // TIME-11: the corrections of the Sync and the Follow_Up.
                correction: pending
                    .correction
                    .nanos()
                    .saturating_add(header.correction.nanos()),
            };
            self.on_sync_times(now, received.path, times);
        }
    }

    fn on_delay_req(&mut self, received: Received<'_>, header: &Header) {
        let Some(receive_timestamp) = received.timestamp else {
            return;
        };
        if !self.state_is_master() {
            return;
        }
        // TIME-09: answer each Delay_Req with a unicast Delay_Resp, with
        // its unicastFlag set (clause 13.3.2.8). The open profile answers
        // to the multicast group, as IEEE 1588 default-profile clocks
        // expect. The correctionField carries the Delay_Req's (clause
        // 11.3.2).
        let mut response = self.header(MessageType::DelayResp, received.path, header.sequence_id);
        response.correction = header.correction;
        let to = match self.config.profile {
            Profile::Tunnel { .. } => {
                response.flags = Flags::UNICAST;
                Target::Unicast(received.source)
            }
            Profile::Open { .. } => Target::Multicast,
        };
        let message = Message {
            header: response,
            body: Body::DelayResp {
                receive_timestamp,
                requesting_port: header.source,
            },
        };
        self.push(Output::Transmit(Transmit {
            path: received.path,
            to,
            class: MessageClass::General,
            bytes: message.encode(),
            timestamp: None,
        }));
    }

    fn on_delay_resp(
        &mut self,
        now: Instant,
        received: Received<'_>,
        header: &Header,
        t4: PtpTimestamp,
        requesting: PortIdentity,
    ) {
        if !self.accepts_from_parent(received.path, header.source)
            || requesting != self.port_identity(received.path)
        {
            return;
        }
        // The parent's logMinDelayReqInterval, when longer than ours, spaces
        // our Delay_Req messages.
        if let Some(interval) = self.parent_interval(header) {
            self.intervals.delay_req = interval.max(DELAY_REQ_INTERVAL_MIN);
        }
        // The offset rate is known only while the servo tracks the parent:
        // locked, or in the host class LOCK_COUNT Syncs in a row within bound
        // A since the last clear of the servo windows, also before a lock;
        // and not while a time jump fills the window.
        let tracks = self.state == ClockState::Locked || self.servo.tracks();
        let rate = (tracks && self.over_count == 0).then(|| self.servo.offset_rate());
        let parent_port = self
            .parent
            .is_some_and(|parent| parent.path == received.path);
        let port = &mut self.ports[index(received.path)];
        let request = port
            .delay_req
            .take_if(|request| request.sequence_id == header.sequence_id);
        if let (Some(PendingDelayReq { t3: Some(t3), .. }), Some(sync)) = (request, port.last_sync)
        {
            // TIME-11, clause 11.3: E2E mean path delay with the
            // corrections of the Sync, Follow_Up and Delay_Resp. The
            // offset changed from t2 to t3; the follower-to-master leg
            // carries the offset at t3 with the opposite sign, so add the
            // change back.
            let master_to_follower = sync.t2.nanos_since(sync.t1) - i128::from(sync.correction);
            let follower_to_master = t4.nanos_since(t3) - i128::from(header.correction.nanos());
            // TIME-54: the host class also gets an offset from t4 − t3.
            if parent_port {
                self.servo.push_reverse(nanos(t3), follower_to_master);
            }
            let change = rate.map_or(0, |rate| rate * t3.nanos_since(sync.t2) / PPT);
            let floor_rose = self.ports[index(received.path)].delay.push(
                i128::midpoint(master_to_follower, follower_to_master + change),
                rate.is_some(),
                self.servo.noisy(),
                now,
                self.intervals,
            );
            // TIME-54, row 11a: the delay floor rose, so a lock rested on
            // the old one. Count good Syncs again on the new floor.
            if floor_rose && parent_port {
                self.good_count = 0;
                if self.state == ClockState::Locked {
                    self.bad_count = 0;
                    self.set_state(ClockState::Acquiring);
                }
            }
        }
    }

    /// Returns whether a Sync, `Follow_Up` or `Delay_Resp` comes from the
    /// parent's port on `path` (clause 9): the sourcePortIdentity of its
    /// Announce there, or while none lives, a port of the parent's clock.
    /// In the Tunnel profile that port is the grandmaster's own ([TIME-22]
    /// check 6); in the open profile it may be a boundary clock's.
    fn accepts_from_parent(&self, path: Path, source: PortIdentity) -> bool {
        self.following()
            && self.parent.is_some_and(|parent| {
                match self
                    .foreign
                    .get(parent.identity)
                    .and_then(|master| master.source(path))
                {
                    Some(known) => known == source,
                    None => parent.identity == source.clock,
                }
            })
    }

    /// Open profile: returns the interval that the logMessageInterval of a
    /// message from the parent gives. `None` in the Tunnel profile, whose
    /// intervals are fixed (02 section 4, [TIME-09]), and for 0x7F, which
    /// gives none (clause 13.3.2.14).
    fn parent_interval(&self, header: &Header) -> Option<Duration> {
        (matches!(self.config.profile, Profile::Open { .. }) && header.log_message_interval != 0x7F)
            .then(|| log_interval(header.log_message_interval))
    }

    // ------------------------------------------------------------ servo

    fn on_sync_times(&mut self, now: Instant, path: Path, times: SyncTimes) {
        self.ports[index(path)].last_sync = Some(times);
        let Some(parent) = self.parent else {
            return;
        };
        if path != parent.path {
            // AB-19: change the parent port only when the parent port lost
            // Sync; never back while it works.
            if self.state == ClockState::Holdover || now >= self.sync_deadline(parent) {
                self.switch_path(now, path);
            } else {
                return;
            }
        }
        self.servo_sample(now, path, times);
    }

    /// Rows 9, 10, 11 and 11b for one Sync from the parent on the parent
    /// port.
    fn servo_sample(&mut self, now: Instant, path: Path, times: SyncTimes) {
        let t2 = nanos(times.t2);
        self.servo.push(
            t2,
            t2 - nanos(times.t1) - i128::from(times.correction),
            self.intervals,
        );
        let noisy = self.servo.noisy();
        let delay = &mut self.ports[index(path)].delay;
        let floor_current = !noisy || delay.refresh(now, self.intervals);
        let path_delay = delay.mean_path_delay();
        let Some(offset) = self.servo.offset(path_delay) else {
            return;
        };
        // TIME-54: a host-class offset qualifies only from both directions
        // on a current delay floor. The Sync estimate alone still slews,
        // and keeps the lock while the windows fill after a change of the
        // parent port ([AB-19]), until the first such change's deadline.
        let both = !noisy || self.servo.weighs_both();
        let qualified = floor_current && both;
        if qualified {
            self.port_grace = None;
        }
        let filling = self.port_grace.is_some_and(|until| now < until);
        if self.state == ClockState::Locked && !(floor_current && (both || filling)) {
            // Row 11b.
            self.good_count = 0;
            self.set_state(ClockState::Acquiring);
        }
        if self
            .status_offset
            .is_none_or(|largest| offset.abs() > largest.abs())
        {
            self.status_offset = Some(offset);
        }
        let bound = nanos_of(
            self.config
                .latency_class
                .accuracy_bound(self.config.transparent_clocks),
        );
        let threshold = self.step_threshold();
        let full = self.servo.is_full();
        match self.state {
            ClockState::Acquiring | ClockState::Holdover => {
                if !self.time_valid || (full && offset.abs() > threshold) {
                    self.step_clock(offset);
                } else {
                    self.slew(offset);
                    // Row 10. The servo follows the rate on either
                    // estimate, so that a first delay floor can settle. A
                    // good Sync counts only on both directions, and the
                    // lock needs a current floor (R5-1).
                    let within = full && offset.abs() <= bound;
                    self.servo.note(within);
                    self.good_count = if within && both {
                        self.good_count.saturating_add(1)
                    } else {
                        0
                    };
                    if self.good_count >= self.config.profile.lock_count() && floor_current {
                        self.bad_count = 0;
                        self.over_count = 0;
                        self.set_state(ClockState::Locked);
                    } else {
                        self.set_state(ClockState::Acquiring);
                    }
                }
            }
            ClockState::Locked => {
                self.over_count = if offset.abs() > threshold {
                    self.over_count.saturating_add(1)
                } else {
                    0
                };
                self.bad_count = if offset.abs() > bound {
                    self.bad_count.saturating_add(1)
                } else {
                    0
                };
                if self.over_count >= LOCK_COUNT {
                    self.step_clock(offset);
                } else {
                    self.slew(offset);
                    if self.bad_count >= LOCK_COUNT {
                        self.good_count = 0;
                        self.set_state(ClockState::Acquiring);
                    }
                }
            }
            ClockState::Listening | ClockState::Claiming | ClockState::Master => {}
        }
    }

    /// Row 9: step the clock by `offset_f`. Implements [TIME-34].
    fn step_clock(&mut self, offset: i128) {
        if let Some(adjust) = self.servo.step() {
            self.push(Output::Clock(ClockAction::Frequency(adjust)));
        }
        self.push(Output::Clock(ClockAction::Step { delta_ns: -offset }));
        self.time_valid = true;
        self.good_count = 0;
        self.bad_count = 0;
        self.over_count = 0;
        self.port_grace = None;
        let noisy = self.servo.noisy();
        for port in &mut self.ports {
            port.forget_timeline(noisy);
        }
        self.set_state(ClockState::Acquiring);
    }

    fn slew(&mut self, offset: i128) {
        let locked = self.state == ClockState::Locked;
        if let Some(adjust) = self
            .servo
            .slew(offset, self.step_threshold(), locked, self.intervals)
        {
            self.push(Output::Clock(ClockAction::Frequency(adjust)));
        }
    }

    /// Free-runs at the frequency estimate ([TIME-35], [TIME-49]).
    fn hold_frequency(&mut self) {
        self.servo.clear_window();
        self.port_grace = None;
        if let Some(adjust) = self.servo.hold() {
            self.push(Output::Clock(ClockAction::Frequency(adjust)));
        }
    }

    fn step_threshold(&self) -> i128 {
        nanos_of(
            self.config
                .latency_class
                .step_threshold(self.config.transparent_clocks),
        )
    }

    // ------------------------------------------------------------ transitions

    fn run_timers(&mut self, now: Instant) {
        self.foreign.prune(now);
        self.decide(now);
        self.check_sync_timeout(now);
        match self.state {
            ClockState::Listening if self.listen_until.is_some_and(|until| now >= until) => {
                self.listen_until = None;
                // Rows 6 and 7.
                if self.any_link_up() && self.recommendation() == Recommendation::OwnClock {
                    self.claim(now);
                }
            }
            ClockState::Master if self.listen_until.is_some_and(|until| now >= until) => {
                // Row 4b: no other master in T_listen. Same epoch, same
                // authority: no rebuild.
                self.listen_until = None;
                self.announce_due = Some(now);
                self.sync_due = Some(now);
                self.sync_grid = None;
            }
            ClockState::Claiming if self.settle_until.is_some_and(|until| now >= until) => {
                // Row 15, but not while every link is down ([TIME-51]): the
                // device stays claiming until link-up, and row 4 applies.
                if self.any_link_up() {
                    self.become_master();
                } else {
                    self.settle_until = None;
                }
            }
            _ => {}
        }
    }

    /// Runs the BMCA state decision and the transitions it drives: rows 5,
    /// 8, 13, 14 and 16.
    fn decide(&mut self, now: Instant) {
        use ClockState::{Acquiring, Claiming, Holdover, Listening, Locked, Master};
        let parent = self.parent.map(|parent| parent.identity);
        match (self.state, self.recommendation()) {
            (Listening | Claiming | Master, Recommendation::Follow(identity)) => {
                self.follow(now, identity);
            }
            (Acquiring | Locked | Holdover, Recommendation::Follow(identity))
                if parent != Some(identity) =>
            {
                self.follow(now, identity);
            }
            (Acquiring | Locked | Holdover, Recommendation::OwnClock) if self.any_link_up() => {
                self.claim(now);
            }
            _ => {}
        }
    }

    /// The BMCA state decision of clause 9.3.3 for an ordinary clock, over
    /// the Announce messages that the profile counts.
    fn recommendation(&self) -> Recommendation {
        let parent = self
            .parent
            .filter(|_| self.following())
            .map(|parent| parent.identity);
        let master_capable = self.config.profile.master_capable();
        match self.foreign.best(parent) {
            Some(best) if !master_capable || best.data < self.own_data_set() => {
                Recommendation::Follow(best.data.identity)
            }
            _ if master_capable => Recommendation::OwnClock,
            _ => Recommendation::Listen,
        }
    }

    /// Rows 5, 8, 14, 16 and 17: select `identity` as parent.
    fn follow(&mut self, now: Instant, identity: DeviceId) {
        let from = self.state;
        if self.master_epoch().is_some() {
            self.push(Output::Authority(Authority::Stop));
        }
        if matches!(from, ClockState::Listening | ClockState::Master)
            && self.stored.role.priority1 == ClockRole::PRIORITY1_MASTER
        {
            self.set_priority1(ClockRole::PRIORITY1_MASTER_CAPABLE);
        }
        self.stop_master_duties();
        self.listen_until = None;
        let path = self
            .foreign
            .get(identity)
            .map_or(Path::A, ForeignMaster::preferred_path);
        self.parent = Some(Parent {
            identity,
            path,
            since: now,
        });
        self.servo.clear_window();
        self.port_grace = None;
        self.good_count = 0;
        self.bad_count = 0;
        self.over_count = 0;
        self.intervals = self.config.profile.first_intervals();
        for path in [Path::A, Path::B] {
            let interval = self.delay_req_interval();
            let port = &mut self.ports[index(path)];
            port.forget_parent();
            port.delay_req_due = Some(now.saturating_add(interval));
        }
        self.set_state(ClockState::Acquiring);
    }

    /// Rows 6 and 13: claim the master role. In the open profile the
    /// device is master at once, with no epoch and no authority.
    fn claim(&mut self, now: Instant) {
        if !self.time_valid {
            self.push(Output::Clock(ClockAction::SetFromRealTimeClock));
            self.time_valid = true;
            self.servo.restart();
        }
        self.forget_parent();
        self.hold_frequency();
        self.listen_until = None;
        self.announce_due = Some(now);
        self.sync_due = Some(now);
        self.sync_grid = None;
        match self.config.profile {
            Profile::Tunnel { .. } => {
                self.settle_until = Some(now.saturating_add(T_SETTLE));
                self.set_state(ClockState::Claiming);
            }
            Profile::Open { .. } => self.set_state(ClockState::Master),
        }
    }

    /// Row 15: take the master role with epoch `E_s` + 1. At `E_s` = 2^32 − 1
    /// there is no higher epoch, so the device stays claiming.
    fn become_master(&mut self) {
        self.settle_until = None;
        let Some(epoch) = self.stored.epoch.checked_next() else {
            return;
        };
        self.master_epoch = epoch;
        self.stored = StoredClock {
            role: ClockRole {
                priority1: ClockRole::PRIORITY1_MASTER,
                ..self.stored.role
            },
            epoch,
        };
        self.store();
        self.push(Output::Authority(Authority::Start { epoch }));
        self.set_state(ClockState::Master);
    }

    /// Rows 18 and 19, and [ROUTE-12]: `E_m` := max(floor, `E_s`) + 1.
    fn raise_epoch(&mut self, floor: Epoch) {
        let Some(epoch) = floor.max(self.stored.epoch).checked_next() else {
            return;
        };
        self.master_epoch = epoch;
        self.stored.epoch = epoch;
        self.store();
        self.push(Output::Authority(Authority::NewEpoch { epoch }));
    }

    /// Row 4: listen before claim after a link-up ([TIME-26]). Row 4a: a
    /// master keeps its authority and epoch, and listens with no Announce
    /// or Sync. A better or newer master makes it follow (rows 16 and 17).
    fn listen(&mut self, now: Instant) {
        self.stop_master_duties();
        self.listen_until = Some(now.saturating_add(self.config.profile.listen_time()));
        if self.state == ClockState::Master {
            return;
        }
        self.forget_parent();
        self.hold_frequency();
        self.set_state(ClockState::Listening);
    }

    /// Row 12, [AB-19] and [AB-20]: the parent port lost Sync for
    /// `T_sync_rx`. Move to the other port if it still has the parent's
    /// Sync, else enter holdover.
    fn check_sync_timeout(&mut self, now: Instant) {
        if !matches!(self.state, ClockState::Acquiring | ClockState::Locked) {
            return;
        }
        let Some(parent) = self.parent else {
            return;
        };
        if now < self.sync_deadline(parent) {
            return;
        }
        let other = match parent.path {
            Path::A => Path::B,
            Path::B => Path::A,
        };
        let other_has_sync = self.port_up(other)
            && self.ports[index(other)].sync_seen.is_some_and(|seen| {
                now < seen.saturating_add(self.intervals.sync_receipt_timeout())
            });
        if other_has_sync {
            self.switch_path(now, other);
        } else {
            self.good_count = 0;
            self.bad_count = 0;
            self.over_count = 0;
            self.hold_frequency();
            // TIME-54: the host-class delay window restarts after holdover;
            // the master's timeline or the path may have changed meanwhile.
            if self.servo.noisy() {
                for port in &mut self.ports {
                    port.delay = DelayFilter::default();
                }
            }
            self.set_state(ClockState::Holdover);
        }
    }

    /// Returns when `T_sync_rx` expires on the parent port.
    fn sync_deadline(&self, parent: Parent) -> Instant {
        let seen = self.ports[index(parent.path)]
            .sync_seen
            .map_or(parent.since, |seen| seen.max(parent.since));
        seen.saturating_add(self.intervals.sync_receipt_timeout())
    }

    /// [AB-19]: a new parent port is not a step; the servo slews. A locked
    /// host-class follower keeps the lock on the Sync estimate alone until
    /// [`PORT_CHANGE_FILL`] after the first change since its offset last
    /// qualified ([TIME-54]).
    fn switch_path(&mut self, now: Instant, path: Path) {
        if let Some(parent) = &mut self.parent {
            parent.path = path;
            parent.since = now;
        }
        self.servo.clear_window();
        if self.servo.noisy() && self.state == ClockState::Locked && self.port_grace.is_none() {
            self.port_grace = Some(now.saturating_add(PORT_CHANGE_FILL));
        }
    }

    fn forget_parent(&mut self) {
        self.parent = None;
        for port in &mut self.ports {
            port.forget_parent();
        }
    }

    /// Stops Announce and Sync ([TIME-14]) and the claim timer.
    fn stop_master_duties(&mut self) {
        self.announce_due = None;
        self.sync_due = None;
        self.sync_grid = None;
        self.settle_until = None;
        for port in &mut self.ports {
            port.follow_up = None;
        }
    }

    // ------------------------------------------------------------ sending

    /// Sends Announce on every port that is up ([TIME-21], [TIME-27],
    /// [TIME-28], [AB-17]): with the Tunnel TLV, or in the open profile a
    /// plain Announce with no TLV.
    fn send_announces(&mut self, clock: PtpTimestamp) {
        let established = self.state == ClockState::Master;
        let epoch = if established {
            self.master_epoch
        } else {
            self.stored.epoch
        };
        let announce = Announce {
            origin_timestamp: clock,
            current_utc_offset: self.config.utc_offset.unwrap_or(0),
            grandmaster: self.own_data_set(),
            steps_removed: 0,
            time_source: TIME_SOURCE_INTERNAL_OSCILLATOR,
        };
        let flags = if self.config.utc_offset.is_some() {
            Flags::PTP_TIMESCALE | Flags::UTC_OFFSET_VALID
        } else {
            Flags::PTP_TIMESCALE
        };
        for path in [Path::A, Path::B] {
            if !self.port_up(path) {
                continue;
            }
            let sequence_id = next_sequence(&mut self.ports[index(path)].announce_sequence);
            let mut header = self.header(MessageType::Announce, path, sequence_id);
            header.flags = flags;
            let bytes = match &self.config.profile {
                Profile::Tunnel {
                    system_id,
                    key,
                    control,
                    ..
                } => {
                    let tlv = TunnelTlv {
                        system_id: *system_id,
                        epoch,
                        established,
                        control: *control,
                    };
                    seal_announce(&header, &announce, &tlv, key).into_bytes()
                }
                Profile::Open { .. } => Message {
                    header,
                    body: Body::Announce(announce),
                }
                .encode(),
            };
            self.push(Output::Transmit(Transmit {
                path,
                to: Target::Multicast,
                class: MessageClass::General,
                bytes,
                timestamp: None,
            }));
        }
    }

    /// Sends a two-step Sync on every port that is up. Two-step serves
    /// both classes ([TIME-10]). Its originTimestamp is an estimate.
    fn send_syncs(&mut self, clock: PtpTimestamp) {
        for path in [Path::A, Path::B] {
            if !self.port_up(path) {
                continue;
            }
            let port = &mut self.ports[index(path)];
            let sequence_id = next_sequence(&mut port.sync_sequence);
            port.follow_up = Some(sequence_id);
            let mut header = self.header(MessageType::Sync, path, sequence_id);
            header.flags = Flags::TWO_STEP;
            let message = Message {
                header,
                body: Body::Sync {
                    origin_timestamp: clock,
                },
            };
            self.push(Output::Transmit(Transmit {
                path,
                to: Target::Multicast,
                class: MessageClass::Event,
                bytes: message.encode(),
                timestamp: Some(TxTimestampKey {
                    path,
                    message_type: MessageType::Sync,
                    sequence_id,
                }),
            }));
        }
    }

    fn send_follow_up(&mut self, path: Path, sequence_id: u16, sent: PtpTimestamp) {
        let message = Message {
            header: self.header(MessageType::FollowUp, path, sequence_id),
            body: Body::FollowUp {
                precise_origin_timestamp: sent,
            },
        };
        self.push(Output::Transmit(Transmit {
            path,
            to: Target::Multicast,
            class: MessageClass::General,
            bytes: message.encode(),
            timestamp: None,
        }));
    }

    /// Sends a `Delay_Req` on each port where the parent's Sync arrives, so
    /// each port has a path delay ([AB-19]): by unicast to the parent's
    /// Sync address in the Tunnel profile ([TIME-09]), to the multicast
    /// group in the open profile, as IEEE 1588 default-profile masters
    /// expect.
    fn send_delay_reqs(&mut self, now: Instant, clock: PtpTimestamp) {
        for path in [Path::A, Path::B] {
            let due = self.ports[index(path)].delay_req_due;
            if !self.port_configured(path) || due.is_none_or(|due| now < due) {
                continue;
            }
            let interval = self.delay_req_interval();
            let source = self.port_identity(path);
            let port = &mut self.ports[index(path)];
            port.delay_req_due = Some(now.saturating_add(interval));
            let (true, Some(master)) = (port.up, port.sync_source) else {
                continue;
            };
            let sequence_id = next_sequence(&mut port.delay_req_sequence);
            port.delay_req = Some(PendingDelayReq {
                sequence_id,
                t3: None,
            });
            let mut header = Header::new(
                MessageType::DelayReq,
                self.config.domain,
                source,
                sequence_id,
            );
            let to = match self.config.profile {
                Profile::Tunnel { .. } => {
                    // Unicast, so unicastFlag is set (clause 13.3.2.8).
                    header.flags = Flags::UNICAST;
                    Target::Unicast(master)
                }
                Profile::Open { .. } => Target::Multicast,
            };
            let message = Message {
                header,
                body: Body::DelayReq {
                    origin_timestamp: clock,
                },
            };
            self.push(Output::Transmit(Transmit {
                path,
                to,
                class: MessageClass::Event,
                bytes: message.encode(),
                timestamp: Some(TxTimestampKey {
                    path,
                    message_type: MessageType::DelayReq,
                    sequence_id,
                }),
            }));
        }
    }

    /// Returns a random `Delay_Req` interval from the minimum to twice
    /// that: 125 ms to 250 ms unless the parent asks for more. Each
    /// interval is at least the minimum, so the mean is above it.
    fn delay_req_interval(&mut self) -> Duration {
        let min = self.intervals.delay_req;
        min.saturating_add(self.random_below(min))
    }

    /// Returns a uniformly random duration below `span` (xorshift64).
    fn random_below(&mut self, span: Duration) -> Duration {
        let mut x = self.random;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.random = x;
        let span = u64::try_from(span.as_nanos()).unwrap_or(u64::MAX);
        Duration::from_nanos(x.checked_rem(span).unwrap_or(0))
    }

    // ------------------------------------------------------------ helpers

    /// Returns a header from the port on `path`, with the logMessageInterval
    /// that the profile sends.
    fn header(&self, message_type: MessageType, path: Path, sequence_id: u16) -> Header {
        let mut header = Header::new(
            message_type,
            self.config.domain,
            self.port_identity(path),
            sequence_id,
        );
        header.log_message_interval = self.config.profile.log_message_interval(message_type);
        header
    }

    fn push(&mut self, output: Output) {
        self.outputs.push_back(output);
    }

    fn set_state(&mut self, state: ClockState) {
        if state != self.state {
            self.state = state;
            self.push(Output::State(state));
        }
    }

    /// Changes priority1 and stores it ([TIME-18]).
    fn set_priority1(&mut self, priority1: u8) {
        self.stored.role.priority1 = priority1;
        self.store();
    }

    /// Stores the clock role and `E_s` ([TIME-18], [TIME-24]). The open
    /// profile keeps neither.
    fn store(&mut self) {
        if matches!(self.config.profile, Profile::Tunnel { .. }) {
            self.push(Output::Store(self.stored));
        }
    }

    fn report_grandmaster(&mut self) {
        let current = self.grandmaster();
        if current != self.reported {
            self.reported = current;
            self.push(Output::Grandmaster(current));
        }
    }

    const fn following(&self) -> bool {
        matches!(
            self.state,
            ClockState::Acquiring | ClockState::Locked | ClockState::Holdover
        )
    }

    const fn state_is_master(&self) -> bool {
        matches!(self.state, ClockState::Claiming | ClockState::Master)
    }

    const fn port_configured(&self, path: Path) -> bool {
        matches!(path, Path::A) || self.config.profile.has_path_b()
    }

    const fn port_up(&self, path: Path) -> bool {
        self.port_configured(path) && self.ports[index(path)].up
    }

    const fn any_link_up(&self) -> bool {
        self.port_up(Path::A) || self.port_up(Path::B)
    }

    /// Returns the sourcePortIdentity of a port: port 1 on path A, port 2
    /// on path B ([AB-16]).
    const fn port_identity(&self, path: Path) -> PortIdentity {
        PortIdentity {
            clock: self.config.device_id,
            port: match path {
                Path::A => 1,
                Path::B => 2,
            },
        }
    }
}

/// Returns the next due time of a periodic message. A late timer does not
/// send a burst.
fn next_due(due: Instant, now: Instant, interval: Duration) -> Instant {
    let next = due.saturating_add(interval);
    if next <= now {
        now.saturating_add(interval)
    } else {
        next
    }
}

/// Returns the current sequenceId and advances it (clause 7.3.7).
fn next_sequence(sequence: &mut u16) -> u16 {
    let current = *sequence;
    *sequence = current.wrapping_add(1);
    current
}

/// Returns a PTP time in nanoseconds. Every PTP time fits: 2^48 s is about
/// 2^78 ns.
fn nanos(time: PtpTimestamp) -> i128 {
    i128::try_from(time.as_nanos()).unwrap_or(i128::MAX)
}

#[cfg(test)]
mod tests {
    use core::net::SocketAddrV4;

    use super::*;

    const MS: u64 = 1_000_000;

    /// The send times of a lone master's Syncs over 100 s.
    fn sync_times(seed: u64) -> Vec<u64> {
        let config = ClockConfig {
            device_id: DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 1]),
            profile: Profile::Tunnel {
                system_id: SystemId([0x3b; 16]),
                key: SystemKey::from_bytes([0x42; 32]),
                master_capable: true,
                control: ControlAddresses {
                    a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 1), 5141),
                    b: None,
                },
            },
            domain: 84,
            latency_class: LatencyClass::Host,
            transparent_clocks: false,
            utc_offset: Some(37),
            seed,
        };
        let mut machine = ClockMachine::create_system(config, 128, Instant::ZERO).unwrap();
        let clock = PtpTimestamp::new(1_790_000_000, 0).unwrap();
        let mut times = Vec::new();
        while let Some(now) = machine
            .poll_timeout()
            .filter(|now| now.as_nanos() < 100_000 * MS)
        {
            machine.handle_timeout(now, clock);
            while let Some(output) = machine.poll_output() {
                if let Output::Transmit(Transmit {
                    timestamp: Some(key),
                    ..
                }) = output
                    && key.message_type == MessageType::Sync
                {
                    times.push(now.as_nanos());
                    // The two-step Follow_Up.
                    machine.handle_tx_timestamp(now, key, clock);
                }
            }
        }
        times
    }

    /// [TIME-53]: each Sync leaves 0 to 1 ms after its point on a 125 ms
    /// grid that does not drift, so each interval is 124 ms to 126 ms and
    /// the mean is 125 ms. The dither covers its range, differs between
    /// seeds and repeats for a seed.
    #[test]
    fn syncs_are_dithered_on_a_fixed_grid() {
        let times = sync_times(7);
        assert_eq!(times.len(), 800);
        let dithers: Vec<u64> = (0..)
            .zip(&times)
            .map(|(k, &at)| at - k * 125 * MS)
            .collect();
        assert!(dithers.iter().all(|&dither| dither < MS));
        assert!(dithers.iter().any(|&dither| dither < MS / 10));
        assert!(dithers.iter().any(|&dither| dither > 9 * MS / 10));
        assert!(
            times
                .windows(2)
                .all(|pair| (124 * MS..=126 * MS).contains(&(pair[1] - pair[0])))
        );
        assert_eq!(sync_times(7), times);
        assert_ne!(sync_times(8), times);
    }
}
