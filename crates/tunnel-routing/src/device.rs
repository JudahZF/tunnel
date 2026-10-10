//! The device side of routing: the accepted epoch, staged transactions,
//! the swap at T and multicast group membership (05 sections 3, 7 and 9).

use alloc::collections::{BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::net::Ipv4Addr;
use core::time::Duration;

use tunnel_types::cbor::{self, CborError};
use tunnel_types::{
    Change, DeviceId, DeviceTable, Epoch, ErrorBody, ErrorCode, Grandmaster, Instant, MediaTime,
    Path, Stage, StageChanges, TableVersion, TxnId,
};

use crate::table::{DeviceContext, StageError, validate_stage};
use crate::time::Now;

/// Staged expiry: 5 s from the first Stage chunk ([ROUTE-51]).
pub const STAGED_EXPIRY: Duration = Duration::from_secs(5);

/// The immediate answer to a Commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommitReply {
    /// Reply `CommitAck` now. `late` is true when the Commit came at or after
    /// T.
    Ack {
        /// `CommitAck` key 1.
        late: bool,
    },
    /// The device swaps at T and replies then with
    /// [`DeviceOutput::CommitAck`]. Commit is a long request, so the
    /// control layer holds the request in progress ([CTL-32]).
    Wait,
    /// Reply `UNKNOWN_TXN`.
    UnknownTxn,
}

/// Actions for the device's control, media and storage layers. Process
/// them in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DeviceOutput {
    /// Join a multicast group on the interface of a path ([WIRE-21]).
    Join {
        /// The path.
        path: Path,
        /// The group.
        group: Ipv4Addr,
    },
    /// Leave a multicast group on the interface of a path ([WIRE-21]).
    Leave {
        /// The path.
        path: Path,
        /// The group.
        group: Ipv4Addr,
    },
    /// The swap of [ROUTE-53]: from media time `at`, every packet with a
    /// timestamp at or after `at` uses `table`, and earlier packets use the
    /// old table. The device stores `table` within 1 s ([ROUTE-30]).
    Commit {
        /// The new committed table, with its new version.
        table: DeviceTable,
        /// T.
        at: MediaTime,
    },
    /// Send `CommitAck` for a Commit that waited for T.
    CommitAck {
        /// `CommitAck` key 0.
        txn: TxnId,
        /// `CommitAck` key 1: false, because the swap waited for T.
        late: bool,
    },
    /// Store `E_acc` before the device answers any master command of this
    /// epoch ([ROUTE-08], [ROUTE-09], [ROUTE-11]).
    StoreAcceptedEpoch(Epoch),
    /// Send Register to this master ([ROUTE-09], [ROUTE-10], [DISC-29]).
    Register(DeviceId),
}

/// The next times at which [`DeviceRouting::poll`] has work.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Deadline {
    /// The staged expiry, on the monotonic clock.
    pub mono: Option<Instant>,
    /// The commit time T, or the time to leave a held group, in media
    /// time.
    pub media: Option<MediaTime>,
}

/// The staging state of [ROUTE-51].
#[derive(Clone, Debug, Default)]
enum Staging {
    #[default]
    Idle,
    Receiving {
        epoch: Epoch,
        txn: TxnId,
        expires: Instant,
        total: u32,
        data: Vec<u8>,
    },
    Staged(Staged),
    CommitWait {
        staged: Staged,
        at: MediaTime,
    },
}

#[derive(Clone, Debug)]
struct Staged {
    epoch: Epoch,
    txn: TxnId,
    expires: Instant,
    table: DeviceTable,
    /// The stage holds a `[5]` clock role change.
    sets_clock_role: bool,
}

/// A complete validated Stage, before the device accepts it
/// ([`DeviceRouting::on_stage_checked`]).
#[derive(Clone, Copy, Debug)]
pub struct StageCandidate<'a> {
    /// The version that the table takes at its swap: the Stage's epoch and
    /// transaction. `table.version` is still the committed version.
    pub target: TableVersion,
    /// The result table ([ROUTE-52]).
    pub table: &'a DeviceTable,
    /// The committed table.
    pub committed: &'a DeviceTable,
}

/// The staged transaction, when there is one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StagedTxn {
    /// Validated and staged: a Cancel, the expiry or a change of authority
    /// can still discard it.
    Staged(TableVersion),
    /// Committed and waiting for T (`COMMIT_WAIT`): nothing discards it.
    CommitWait(TableVersion, MediaTime),
}

impl Staged {
    /// The version that the table takes at the swap.
    const fn version(&self) -> TableVersion {
        TableVersion {
            epoch: self.epoch,
            txn: self.txn,
        }
    }
}

/// A group that the device keeps joined until media time `until`, for the
/// old map of a removed flow ([WIRE-21], [ROUTE-54]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Held {
    path: Path,
    group: Ipv4Addr,
    until: MediaTime,
}

/// The device side of routing.
///
/// Holds the committed table, the accepted epoch `E_acc` and the staging
/// state, and gives [`DeviceOutput`]s. Implements:
///
/// - [ROUTE-08], [ROUTE-09], [ROUTE-10], [ROUTE-11]: the accepted epoch and
///   the accepted master ([`on_grandmaster`](Self::on_grandmaster),
///   [`take_master_role`](Self::take_master_role)), and [CTL-29]
///   ([`check_command`](Self::check_command)).
/// - `STALE_TXN` of [ROUTE-13].
/// - [ROUTE-51]: the staging state machine, with [CTL-46] and [CTL-47] for
///   chunks.
/// - [ROUTE-52]: validation, through [`validate_stage`].
/// - [ROUTE-53]: the swap at T, also late.
/// - [ROUTE-54], [WIRE-21]: joins at validation, leaves at cancel or expiry
///   and at T + L.
/// - [ROUTE-32] step 2: joins for the restored table.
#[derive(Clone, Debug)]
pub struct DeviceRouting {
    table: DeviceTable,
    staging: Staging,
    last_staged: Option<(Epoch, TxnId)>,
    e_acc: Epoch,
    grandmaster: Option<Grandmaster>,
    accepted: Option<(DeviceId, Epoch)>,
    held: Vec<Held>,
    joined: BTreeSet<(Path, Ipv4Addr)>,
    max_stage_bytes: usize,
    outputs: VecDeque<DeviceOutput>,
}

impl DeviceRouting {
    /// Starts the device with its restored committed table and stored
    /// `E_acc` ([ROUTE-32]). Gives a Join for each group of the table.
    /// `max_stage_bytes` is the largest `stage-changes` value that the
    /// device can hold ([CTL-47]).
    pub fn new(table: DeviceTable, e_acc: Epoch, max_stage_bytes: usize) -> Self {
        let mut device = Self {
            table,
            staging: Staging::Idle,
            last_staged: None,
            e_acc,
            grandmaster: None,
            accepted: None,
            held: Vec::new(),
            joined: BTreeSet::new(),
            max_stage_bytes,
            outputs: VecDeque::new(),
        };
        device.sync_groups();
        device
    }

    /// Returns the committed table.
    pub fn table(&self) -> &DeviceTable {
        &self.table
    }

    /// Returns `E_acc`.
    pub fn accepted_epoch(&self) -> Epoch {
        self.e_acc
    }

    /// Returns the accepted master and its epoch.
    pub fn accepted_master(&self) -> Option<(DeviceId, Epoch)> {
        self.accepted
    }

    /// Returns the table that the device swaps to at T, and T, while a
    /// committed transaction waits for T (`COMMIT_WAIT`, [ROUTE-51]). The
    /// media engine installs RX maps when the Commit arrives and selects
    /// them by timestamp ([ROUTE-53], [WIRE-26]), so it needs the table
    /// before the swap.
    pub fn pending_commit(&self) -> Option<(&DeviceTable, MediaTime)> {
        match &self.staging {
            Staging::CommitWait { staged, at } => Some((&staged.table, *at)),
            _ => None,
        }
    }

    /// The staged or committing transaction, with the version that its
    /// table takes at the swap. `None` while idle or receiving chunks.
    pub fn staged(&self) -> Option<StagedTxn> {
        match &self.staging {
            Staging::Staged(staged) => Some(StagedTxn::Staged(staged.version())),
            Staging::CommitWait { staged, at } => {
                Some(StagedTxn::CommitWait(staged.version(), *at))
            }
            Staging::Idle | Staging::Receiving { .. } => None,
        }
    }

    /// Sets the clock role after a change by the clock state machine
    /// ([TIME-18], [ROUTE-04]). The table version does not change; the
    /// caller stores the table ([ROUTE-30]).
    pub fn set_clock_role(&mut self, role: tunnel_types::ClockRole) {
        self.table.clock_role = role;
    }

    /// Returns the next output.
    pub fn poll_output(&mut self) -> Option<DeviceOutput> {
        self.outputs.pop_front()
    }

    /// Updates the current grandmaster G, as the PTP clock state machine
    /// reports it. Implements the table of [ROUTE-09] and [ROUTE-10]:
    ///
    /// - no G, or G claiming: accept no master;
    /// - G established with `e > E_acc`: store `E_acc = e`, accept G;
    /// - `e = E_acc`: accept G;
    /// - `e < E_acc`: accept no master, and send Register to G.
    ///
    /// When the accepted master or its epoch changes, a staged or receiving
    /// transaction is discarded, and the device registers with the new
    /// master. In the `e < E_acc` row, the device registers again each time
    /// G changes, also when only its control addresses change.
    pub fn on_grandmaster(&mut self, grandmaster: Option<Grandmaster>) {
        let previous = core::mem::replace(&mut self.grandmaster, grandmaster);
        let accepted = match grandmaster {
            Some(g) if g.established && g.epoch >= self.e_acc => {
                if g.epoch > self.e_acc {
                    self.e_acc = g.epoch;
                    self.outputs
                        .push_back(DeviceOutput::StoreAcceptedEpoch(g.epoch));
                }
                Some((g.device, g.epoch))
            }
            Some(g) if g.established => {
                if previous != grandmaster {
                    self.outputs.push_back(DeviceOutput::Register(g.device));
                }
                None
            }
            _ => None,
        };
        if accepted != self.accepted {
            self.accepted = accepted;
            self.discard_staged();
            if let Some((master, _)) = accepted {
                self.outputs.push_back(DeviceOutput::Register(master));
            }
        }
    }

    /// Takes the master role with `epoch` ([ROUTE-11]): stores it as
    /// `E_acc`. The clock state machine stores it as `E_s`.
    pub fn take_master_role(&mut self, epoch: Epoch) {
        self.e_acc = self.e_acc.max(epoch);
        self.outputs
            .push_back(DeviceOutput::StoreAcceptedEpoch(self.e_acc));
        self.on_grandmaster(None);
    }

    /// Checks a master command ([CTL-29]): the sender must be the accepted
    /// master, and `epoch` its Announce epoch.
    ///
    /// # Errors
    ///
    /// The Error body to reply: `STALE_EPOCH` with key 4 = `E_acc` when
    /// `epoch` is below `E_acc`, or the sender is the grandmaster with an
    /// Announce epoch below `E_acc`. Else `WRONG_MASTER`.
    pub fn check_command(&self, sender: DeviceId, epoch: Epoch) -> Result<(), ErrorBody> {
        if self.accepted == Some((sender, epoch)) {
            return Ok(());
        }
        let stale_grandmaster = self
            .grandmaster
            .is_some_and(|g| g.device == sender && g.epoch < self.e_acc);
        if epoch < self.e_acc || stale_grandmaster {
            Err(ErrorBody::stale_epoch(self.e_acc))
        } else {
            Err(ErrorCode::WrongMaster.into())
        }
    }

    /// Handles one Stage body with the master's `epoch`, as the control
    /// layer decoded it. Returns the next expected offset for `StageAck`;
    /// it equals the total when the device validated and staged the
    /// transaction.
    ///
    /// Implements the Stage rows of [ROUTE-51], [ROUTE-13], [CTL-46] and
    /// [CTL-47]. The last chunk is checked as deterministic CBOR
    /// ([CTL-39]), decoded and validated ([ROUTE-52]); on success the
    /// device joins the new groups ([ROUTE-54]).
    ///
    /// A chunk with a non-zero offset for a transaction that is not
    /// receiving gets `BAD_CHUNK` (CTL-46 gives no other code).
    ///
    /// # Errors
    ///
    /// The code for the Error reply: `BUSY`, `STALE_TXN`, `TOO_LARGE`,
    /// `BAD_CHUNK`, `MALFORMED`, `UNKNOWN_VALUE`, or a ROUTE-52 code.
    pub fn on_stage(
        &mut self,
        now: Now,
        epoch: Epoch,
        chunk: &Stage,
        ctx: &DeviceContext<'_>,
    ) -> Result<u32, ErrorCode> {
        self.on_stage_checked(now, epoch, chunk, ctx, |_| Ok(()))
    }

    /// As [`Self::on_stage`], and `check` sees the complete validated
    /// table of the last chunk before the device stages it: the data plane
    /// prepares for it there. An error from `check` refuses the Stage like
    /// a validation error: nothing is staged, no group is joined, and the
    /// error is the reply.
    ///
    /// # Errors
    ///
    /// As [`Self::on_stage`], and the error of `check`.
    pub fn on_stage_checked(
        &mut self,
        now: Now,
        epoch: Epoch,
        chunk: &Stage,
        ctx: &DeviceContext<'_>,
        check: impl FnOnce(&StageCandidate<'_>) -> Result<(), ErrorCode>,
    ) -> Result<u32, ErrorCode> {
        if matches!(self.staging, Staging::CommitWait { .. }) {
            return Err(ErrorCode::Busy);
        }
        let end = u32::try_from(chunk.data.len())
            .ok()
            .and_then(|len| chunk.offset.checked_add(len))
            .filter(|end| *end <= chunk.total && !chunk.data.is_empty())
            .ok_or(ErrorCode::BadChunk)?;
        if chunk.offset == 0 {
            if self.is_stale(epoch, chunk.txn) {
                return Err(ErrorCode::StaleTxn);
            }
            if usize::try_from(chunk.total).map_or(true, |total| total > self.max_stage_bytes) {
                return Err(ErrorCode::TooLarge);
            }
            self.discard_staged();
            self.last_staged = Some((epoch, chunk.txn));
            self.staging = Staging::Receiving {
                epoch,
                txn: chunk.txn,
                expires: now.mono.saturating_add(STAGED_EXPIRY),
                total: chunk.total,
                data: chunk.data.clone(),
            };
        } else {
            match &mut self.staging {
                Staging::Receiving {
                    txn, total, data, ..
                } if *txn == chunk.txn
                    && *total == chunk.total
                    && usize::try_from(chunk.offset).is_ok_and(|o| o == data.len()) =>
                {
                    data.extend_from_slice(&chunk.data);
                }
                _ => return Err(ErrorCode::BadChunk),
            }
        }
        if end < chunk.total {
            return Ok(end);
        }
        self.finish_stage(ctx, check).map(|()| chunk.total)
    }

    /// ROUTE-13: a transaction ID that is not higher than the last staged
    /// one in this epoch, or than the committed version's in this epoch.
    fn is_stale(&self, epoch: Epoch, txn: TxnId) -> bool {
        let staged = self
            .last_staged
            .is_some_and(|(e, t)| e == epoch && txn <= t);
        let committed = self.table.version.epoch == epoch && txn <= self.table.version.txn;
        staged || committed
    }

    /// Decodes and validates a complete stage, and stages it when `check`
    /// accepts it.
    fn finish_stage(
        &mut self,
        ctx: &DeviceContext<'_>,
        check: impl FnOnce(&StageCandidate<'_>) -> Result<(), ErrorCode>,
    ) -> Result<(), ErrorCode> {
        let Staging::Receiving {
            epoch,
            txn,
            expires,
            data,
            ..
        } = core::mem::take(&mut self.staging)
        else {
            return Err(ErrorCode::Internal);
        };
        let decoded = cbor::check_deterministic(&data)
            .and_then(|()| cbor::decode::<StageChanges>(&data))
            .map_err(|e| match e {
                CborError::UnknownValue => ErrorCode::UnknownValue,
                _ => ErrorCode::Malformed,
            })?;
        let table = validate_stage(&self.table, &decoded.0, ctx).map_err(StageError::code)?;
        check(&StageCandidate {
            target: TableVersion { epoch, txn },
            table: &table,
            committed: &self.table,
        })?;
        self.staging = Staging::Staged(Staged {
            epoch,
            txn,
            expires,
            table,
            sets_clock_role: decoded
                .0
                .iter()
                .any(|c| matches!(c, Change::SetClockRole(_))),
        });
        self.sync_groups();
        Ok(())
    }

    /// Handles Commit(`txn`, T) ([ROUTE-51], [ROUTE-53]). When T has passed,
    /// the device swaps at once and reports the commit late.
    pub fn on_commit(&mut self, now: Now, txn: TxnId, at: MediaTime) -> CommitReply {
        match core::mem::take(&mut self.staging) {
            Staging::Staged(staged) if staged.txn == txn => {
                if now.media >= at {
                    self.swap(staged, at);
                    CommitReply::Ack { late: true }
                } else {
                    self.staging = Staging::CommitWait { staged, at };
                    CommitReply::Wait
                }
            }
            Staging::CommitWait { staged, at } if staged.txn == txn => {
                self.staging = Staging::CommitWait { staged, at };
                CommitReply::Wait
            }
            other => {
                self.staging = other;
                CommitReply::UnknownTxn
            }
        }
    }

    /// Handles Cancel(`txn`) ([ROUTE-51]): discards the receiving or staged
    /// transaction with that ID and leaves its groups. The reply is Ack in
    /// all cases.
    ///
    /// A transaction in `COMMIT_WAIT` is committed ([ROUTE-50]) and still
    /// swaps at T; a Cancel does not discard it.
    pub fn on_cancel(&mut self, txn: TxnId) {
        let current = match &self.staging {
            Staging::Receiving { txn, .. } | Staging::Staged(Staged { txn, .. }) => Some(*txn),
            Staging::Idle | Staging::CommitWait { .. } => None,
        };
        if current == Some(txn) {
            self.discard_staged();
        }
    }

    /// Runs the timers: the staged expiry ([ROUTE-51]), the swap at T
    /// ([ROUTE-53]) and the end of held groups ([ROUTE-54]).
    pub fn poll(&mut self, now: Now) {
        match &self.staging {
            Staging::Receiving { expires, .. } | Staging::Staged(Staged { expires, .. })
                if *expires <= now.mono =>
            {
                self.discard_staged();
            }
            Staging::CommitWait { at, .. } if *at <= now.media => {
                if let Staging::CommitWait { staged, at } = core::mem::take(&mut self.staging) {
                    let txn = staged.txn;
                    self.swap(staged, at);
                    self.outputs
                        .push_back(DeviceOutput::CommitAck { txn, late: false });
                }
            }
            _ => {}
        }
        let before = self.held.len();
        self.held.retain(|h| h.until > now.media);
        if self.held.len() != before {
            self.sync_groups();
        }
    }

    /// Returns when [`poll`](Self::poll) next has work.
    pub fn next_deadline(&self) -> Deadline {
        let (mono, commit) = match &self.staging {
            Staging::Idle => (None, None),
            Staging::Receiving { expires, .. } | Staging::Staged(Staged { expires, .. }) => {
                (Some(*expires), None)
            }
            Staging::CommitWait { at, .. } => (None, Some(*at)),
        };
        let held = self.held.iter().map(|h| h.until).min();
        Deadline {
            mono,
            media: commit.into_iter().chain(held).min(),
        }
    }

    /// Swaps in a staged table at T ([ROUTE-53]). Groups that only the old
    /// table used stay joined until T + L of the old RX half ([WIRE-21]).
    fn swap(&mut self, staged: Staged, at: MediaTime) {
        let version = staged.version();
        let mut table = staged.table;
        table.version = version;
        if !staged.sets_clock_role {
            table.clock_role = self.table.clock_role;
        }
        let old = core::mem::replace(&mut self.table, table);
        let kept = table_groups(&self.table);
        for rx in &old.rx {
            let until = at
                .checked_add(u64::from(rx.declared_latency))
                .unwrap_or(MediaTime(u64::MAX));
            for (path, group) in rx_groups(rx) {
                if !kept.contains(&(path, group)) {
                    self.held.push(Held { path, group, until });
                }
            }
        }
        self.outputs.push_back(DeviceOutput::Commit {
            table: self.table.clone(),
            at,
        });
        self.sync_groups();
    }

    /// Discards a receiving or staged transaction and leaves its groups.
    fn discard_staged(&mut self) {
        if matches!(self.staging, Staging::Receiving { .. } | Staging::Staged(_)) {
            self.staging = Staging::Idle;
            self.sync_groups();
        }
    }

    /// Joins and leaves groups so that the device is a member of exactly
    /// the groups that a committed, staged or held RX half uses
    /// ([WIRE-21]).
    fn sync_groups(&mut self) {
        let mut wanted = table_groups(&self.table);
        if let Staging::Staged(staged) | Staging::CommitWait { staged, .. } = &self.staging {
            wanted.extend(table_groups(&staged.table));
        }
        wanted.extend(self.held.iter().map(|h| (h.path, h.group)));
        for &(path, group) in wanted.difference(&self.joined) {
            self.outputs.push_back(DeviceOutput::Join { path, group });
        }
        for &(path, group) in self.joined.difference(&wanted) {
            self.outputs.push_back(DeviceOutput::Leave { path, group });
        }
        self.joined = wanted;
    }
}

/// The groups of one RX half: key 7 on path A, key 8 on path B.
fn rx_groups(rx: &tunnel_types::FlowRx) -> impl Iterator<Item = (Path, Ipv4Addr)> {
    rx.group_a
        .map(|g| (Path::A, g))
        .into_iter()
        .chain(rx.group_b.map(|g| (Path::B, g)))
}

/// The groups that the RX halves of a table use.
fn table_groups(table: &DeviceTable) -> BTreeSet<(Path, Ipv4Addr)> {
    table.rx.iter().flat_map(rx_groups).collect()
}
