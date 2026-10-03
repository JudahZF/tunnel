//! Foreign master records and the choice of the best foreign master
//! (IEEE 1588 clauses 9.3.2.5 and 9.3.3), over valid Tunnel Announce
//! messages only ([TIME-23]).

use alloc::vec::Vec;

use tunnel_types::{ControlAddresses, DeviceId, Epoch, Instant, Path};

use crate::dataset::ClockDataSet;
use crate::message::PortIdentity;
use crate::timing::{FOREIGN_MASTER_TIME_WINDOW, T_ANNOUNCE_RX};
use crate::tlv::VerifiedAnnounce;

/// Returns the port index of a path: 0 for path A, 1 for path B.
pub(crate) const fn index(path: Path) -> usize {
    match path {
        Path::A => 0,
        Path::B => 1,
    }
}

/// The Announce record of one foreign master on one port.
#[derive(Clone, Copy, Debug)]
struct PortRecord {
    source: PortIdentity,
    last: Instant,
    /// The receive time of the Announce before `last`, while it is inside
    /// the foreign master time window.
    previous: Option<Instant>,
    sequence_id: u16,
}

impl PortRecord {
    /// [`FOREIGN_MASTER_THRESHOLD`](crate::timing::`FOREIGN_MASTER_THRESHOLD`)
    /// is 2: the port is qualified while the Announce before the last one
    /// is inside the window.
    fn qualified(&self) -> bool {
        self.previous.is_some()
    }
}

/// One foreign master: one candidate, however many ports see it ([AB-18]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct ForeignMaster {
    /// The data set of its last valid Announce.
    pub(crate) data: ClockDataSet,
    /// The TLV epoch of its last valid Announce.
    pub(crate) epoch: Epoch,
    /// The established flag of its last valid Announce.
    pub(crate) established: bool,
    /// The control addresses of its last valid Announce.
    pub(crate) control: ControlAddresses,
    ports: [Option<PortRecord>; 2],
}

impl ForeignMaster {
    /// Returns the sourcePortIdentity that this master uses on `path`.
    pub(crate) fn source(&self, path: Path) -> Option<PortIdentity> {
        self.ports[index(path)].map(|port| port.source)
    }

    fn qualified(&self) -> bool {
        self.ports.iter().flatten().any(PortRecord::qualified)
    }

    /// Returns the parent port to select. Implements the selection rule of
    /// [AB-19]: path A if the master is qualified on path A, else path B.
    /// A master that is qualified on neither path (a parent that row 17
    /// selected from one Announce) is selected on a path that sees it.
    pub(crate) fn preferred_path(&self) -> Path {
        match self.ports {
            [Some(a), _] if a.qualified() => Path::A,
            [_, Some(b)] if b.qualified() => Path::B,
            [Some(_), _] => Path::A,
            _ => Path::B,
        }
    }
}

/// The foreign master records of a clock.
#[derive(Clone, Debug, Default)]
pub(crate) struct ForeignMasters(Vec<ForeignMaster>);

impl ForeignMasters {
    /// Records a valid Tunnel Announce that arrived on `path` at `now`.
    pub(crate) fn record(&mut self, now: Instant, path: Path, valid: &VerifiedAnnounce) {
        let identity = valid.announce.grandmaster.identity;
        let position = self
            .0
            .iter()
            .position(|master| master.data.identity == identity);
        let master = if let Some(position) = position {
            &mut self.0[position]
        } else {
            self.0.push(ForeignMaster {
                data: valid.announce.grandmaster,
                epoch: valid.tlv.epoch,
                established: valid.tlv.established,
                control: valid.tlv.control,
                ports: [None; 2],
            });
            let last = self.0.len() - 1;
            &mut self.0[last]
        };
        master.data = valid.announce.grandmaster;
        master.epoch = valid.tlv.epoch;
        master.established = valid.tlv.established;
        master.control = valid.tlv.control;

        let source = valid.header.source;
        let sequence_id = valid.header.sequence_id;
        let port = &mut master.ports[index(path)];
        match port {
            // A copy of the last Announce is not a distinct message.
            Some(record) if record.source == source && record.sequence_id == sequence_id => {}
            Some(record) if record.source == source => {
                *record = PortRecord {
                    source,
                    last: now,
                    previous: Some(record.last),
                    sequence_id,
                };
            }
            _ => {
                *port = Some(PortRecord {
                    source,
                    last: now,
                    previous: None,
                    sequence_id,
                });
            }
        }
    }

    /// Drops the port records whose last Announce is `T_announce_rx` old,
    /// the masters with no port left, and the qualifying Announce that left
    /// the window.
    pub(crate) fn prune(&mut self, now: Instant) {
        for master in &mut self.0 {
            for port in &mut master.ports {
                if port.is_some_and(|record| now >= record.last.saturating_add(T_ANNOUNCE_RX)) {
                    *port = None;
                }
                if let Some(record) = port
                    && record.previous.is_some_and(|previous| {
                        now >= previous.saturating_add(FOREIGN_MASTER_TIME_WINDOW)
                    })
                {
                    record.previous = None;
                }
            }
        }
        self.0
            .retain(|master| master.ports.iter().any(Option::is_some));
    }

    /// Drops every record of `path`, after its link went down.
    pub(crate) fn clear_path(&mut self, path: Path) {
        for master in &mut self.0 {
            master.ports[index(path)] = None;
        }
        self.0
            .retain(|master| master.ports.iter().any(Option::is_some));
    }

    /// Returns the record of a foreign master.
    pub(crate) fn get(&self, identity: DeviceId) -> Option<&ForeignMaster> {
        self.0
            .iter()
            .find(|master| master.data.identity == identity)
    }

    /// Returns `E_best`: the best qualified foreign master. The current
    /// parent is a candidate while its records live, also below the
    /// threshold, so a parent never drops out of the election between two
    /// Announce messages.
    pub(crate) fn best(&self, parent: Option<DeviceId>) -> Option<&ForeignMaster> {
        self.0
            .iter()
            .filter(|master| master.qualified() || Some(master.data.identity) == parent)
            .min_by_key(|master| master.data)
    }

    /// Returns the next time at which a record expires or a qualifying
    /// Announce leaves the window.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        self.0
            .iter()
            .flat_map(|master| master.ports.iter().flatten())
            .flat_map(|record| {
                [
                    Some(record.last.saturating_add(T_ANNOUNCE_RX)),
                    record
                        .previous
                        .map(|previous| previous.saturating_add(FOREIGN_MASTER_TIME_WINDOW)),
                ]
            })
            .flatten()
            .min()
    }
}
