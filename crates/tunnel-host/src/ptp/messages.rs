//! Messages between the control driver and the PTP driver.
//!
//! The PTP driver runs the clock state machine (`tunnel_ptp::ClockMachine`)
//! and owns the software PTP clock. The control driver decides when the
//! machine runs (adoption, system creation, release) and applies committed
//! table changes to it. Authority, the grandmaster G and the clock state
//! come back as events.
//!
//! Persistence: the PTP driver writes each `Output::Store` of the machine
//! ([`crate::records`], `StoredClock`), and raises `E_acc` on
//! `Authority::Start` and `Authority::NewEpoch`
//! ([`crate::records::raise_accepted_epoch`]), before it applies any later
//! output. So `E_s` and `E_acc` are stored before the first Announce with
//! established = 1 ([ROUTE-11]).

use std::task::Waker;

use tunnel_ptp::{Authority, ClockConfig, ForeignAnnounce, StoredClock};
use tunnel_types::{
    ClockRole, ClockState, DeviceId, Epoch, Grandmaster, LinkState, Path, SystemConfig,
};

use crate::link::{self, Inbox, Mailbox};

/// A command from the control driver.
#[derive(Clone, Debug)]
pub enum PtpCommand {
    /// Run the machine of an adopted device in the listening state: row 4
    /// at boot, row 1 after adoption (02 section 7.4). Replaces a machine
    /// that runs. The driver joins 224.0.1.129 on each path ([TIME-12]).
    ///
    /// With `tunnel_ptp::Profile::Open` the machine is a clock of the IEEE
    /// 1588 default profile (AES67), which needs no adoption: send it at
    /// any time. It follows the best master, and with
    /// `tunnel_ptp::OpenMaster` settings it is master while no better
    /// master is on the network. It stores nothing and has no authority,
    /// so `stored` only seeds the role that it reports.
    Start {
        /// The machine's configuration.
        config: ClockConfig,
        /// The stored clock role and `E_s`.
        stored: StoredClock,
    },
    /// Row 2: the device created a system and is master with epoch 1
    /// ([DISC-10] step 7). Answered by [`PtpEvent::NotMasterCapable`] when
    /// the machine refuses.
    CreateSystem {
        /// The machine's configuration.
        config: ClockConfig,
        /// The stored priority2.
        priority2: u8,
    },
    /// Row 3, release: drop the machine, send no more PTP ([TIME-15]), leave
    /// the PTP group and make the clock not valid. Emits
    /// `Authority::Stop` first when the machine was master.
    Stop,
    /// A committed `[5, clock-role]`, at its commit time.
    SetClockRole(ClockRole),
    /// A committed `system-config`, at its commit time: key 3 (PTP DSCP),
    /// key 6 (multicast TTL) and key 7 (transparent clocks).
    SetSystemConfig(SystemConfig),
    /// An epoch from Register, Status or `STALE_EPOCH` key 4 ([ROUTE-12]).
    NoteDeviceEpoch(Epoch),
    /// Ask for the Status values. Answered by [`PtpEvent::Status`]; starts a
    /// new Status interval of the offset ([TIME-30]).
    TakeStatus,
}

/// An event for the control driver, in the order of the machine's outputs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtpEvent {
    /// Start or stop authority, or a new epoch ([ROUTE-14] to [ROUTE-16],
    /// [ROUTE-12]). `E_s` and `E_acc` are already stored.
    Authority(Authority),
    /// G changed ([ROUTE-09]). Give it to `DeviceRouting::on_grandmaster`
    /// and `AuthorityView`.
    Grandmaster(Option<Grandmaster>),
    /// The clock state changed (`status` key 2).
    State(ClockState),
    /// The machine stored a new clock role or `E_s` (already persisted).
    /// The control driver copies the role into its table ([TIME-18],
    /// [ROUTE-04]).
    Stored(StoredClock),
    /// A foreign Announce seen while master, for PF-2 ([NET-24]).
    ForeignAnnounce(ForeignAnnounce),
    /// The answer to [`PtpCommand::TakeStatus`]; `None` while no machine
    /// runs.
    Status(Option<PtpStatus>),
    /// [`PtpCommand::CreateSystem`] was refused: the device is not
    /// master-capable.
    NotMasterCapable,
    /// [`PtpCommand::SetClockRole`] was refused: priority1 is not valid for
    /// the device ([TIME-17]).
    RoleRejected(ClockRole),
}

/// The PTP values of one Status ([ROUTE-62]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct PtpStatus {
    /// `status` key 2.
    pub state: ClockState,
    /// `status` key 3: the offset of this interval ([TIME-30]).
    pub offset_ns: i32,
    /// `status` key 5 ([AB-15]).
    pub links: LinkState,
    /// The path of the parent port, while following ([AB-19]).
    pub parent_path: Option<Path>,
    /// The grandmasterIdentity of the parent, while following it.
    pub grandmaster: Option<DeviceId>,
}

/// The control driver's ends of the PTP channels.
#[derive(Debug)]
pub struct PtpControlEnds {
    /// Commands to the PTP driver.
    pub commands: Mailbox<PtpCommand>,
    /// Events from the PTP driver.
    pub events: Inbox<PtpEvent>,
}

/// The PTP driver's ends of the PTP channels.
#[derive(Debug)]
pub struct PtpDriverEnds {
    /// Commands from the control driver.
    pub commands: Inbox<PtpCommand>,
    /// Events to the control driver.
    pub events: Mailbox<PtpEvent>,
}

/// Makes the PTP channels. `ptp` wakes the PTP driver; `control` wakes the
/// control driver.
pub fn wire(ptp: Waker, control: Waker) -> (PtpControlEnds, PtpDriverEnds) {
    let (command_box, command_inbox) = link::channel(ptp);
    let (event_box, event_inbox) = link::channel(control);
    (
        PtpControlEnds {
            commands: command_box,
            events: event_inbox,
        },
        PtpDriverEnds {
            commands: command_inbox,
            events: event_box,
        },
    )
}
