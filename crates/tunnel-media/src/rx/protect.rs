//! Protected groups on a receiver (03-redundancy.md section 9): the side
//! that each group plays, the cut at a group slot, arming, the switch
//! command and the split-mix alarm.
//!
//! The receiver finds each group slot and its validity (AB-23); this module
//! holds the per-group decisions. It has a fixed capacity, so the per-cycle
//! path does not allocate ([PROF-36]).

use alloc::vec::Vec;

use tunnel_types::{GroupId, ProtectState, Side};

/// Whether a missing main slot makes a cut (AB-27, AB-30).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Arming {
    Armed,
    /// Disarmed since T, in flow sample time. `None`: since the first group
    /// slot that the receiver decides, after a restore or a clock step
    /// (AB-30).
    Disarmed(Option<u64>),
}

/// The decisions of one group on this receiver.
#[derive(Clone, Copy, Debug)]
struct GroupState {
    id: GroupId,
    /// The side from the cut of the current block on, and the side of the
    /// next group slots.
    side: Side,
    /// The side of the current block's presentation before `cut`.
    before: Side,
    /// The block offset of a cut in the current block (AB-28).
    cut: Option<usize>,
    /// An accepted `ProtectSwitch` that waits for the next group slot
    /// (AB-31).
    command: Option<Side>,
    armed: Arming,
    /// The T of commits that disarm the group (AB-30), in order. A device
    /// holds one staged transaction, so two are enough.
    disarms: [Option<u64>; 2],
    /// When the split-mix alarm rises, in media time (AB-33).
    split_due: Option<u64>,
    split: bool,
}

impl GroupState {
    const fn new(id: GroupId) -> Self {
        Self {
            id,
            side: Side::Main,
            before: Side::Main,
            cut: None,
            command: None,
            armed: Arming::Disarmed(None),
            disarms: [None; 2],
            split_due: None,
            split: false,
        }
    }
}

/// One group slot as the receiver sees it at its deadline (AB-23).
#[derive(Clone, Copy, Debug)]
pub(super) struct GroupSlot {
    /// The flow sample time t of the slot.
    pub(super) time: u64,
    /// The block offset at which its first sample is presented.
    pub(super) offset: usize,
    /// Every main RX half of the group accepted a copy of slot t.
    pub(super) main: bool,
    /// Every backup RX half of the group accepted a copy of slot t.
    pub(super) backup: bool,
}

/// The groups of a receiver, in group ID order.
#[derive(Debug)]
pub(super) struct Groups {
    list: Vec<GroupState>,
    /// A state of [`Self::states`] changed since [`Self::take_changed`].
    changed: bool,
}

impl Groups {
    /// No groups and no room: the allocating API makes room as it goes.
    pub(super) const fn new() -> Self {
        Self {
            list: Vec::new(),
            changed: false,
        }
    }

    /// Room for `groups` groups, so that later changes do not allocate.
    pub(super) fn with_capacity(groups: usize) -> Self {
        Self {
            list: Vec::with_capacity(groups),
            changed: false,
        }
    }

    /// Makes room for one more group. Allocates; for the allocating API.
    pub(super) fn reserve(&mut self) {
        self.list.reserve(1);
    }

    fn find(&self, id: GroupId) -> Result<usize, usize> {
        self.list.binary_search_by_key(&id, |group| group.id)
    }

    fn get_mut(&mut self, id: GroupId) -> Option<&mut GroupState> {
        let at = self.find(id).ok()?;
        self.list.get_mut(at)
    }

    /// The groups' IDs, in order.
    pub(super) fn ids(&self) -> impl Iterator<Item = GroupId> + '_ {
        self.list.iter().map(|group| group.id)
    }

    /// A new group: side main, disarmed until its first decided slot
    /// (AB-30: the commit that creates its first halves, or a restore).
    /// Within capacity only: a receiver never holds more groups than flows.
    pub(super) fn add(&mut self, id: GroupId) {
        if let Err(at) = self.find(id)
            && self.list.len() < self.list.capacity()
        {
            self.list.insert(at, GroupState::new(id));
            self.changed = true;
        }
    }

    /// AB-30: a commit at `at` puts or removes a main RX half of the group.
    /// A new group starts disarmed anyway.
    pub(super) fn disarm_at(&mut self, id: GroupId, at: u64) {
        match self.get_mut(id) {
            Some(group) => {
                if !group.disarms.contains(&Some(at)) {
                    if group.disarms[0].is_none() {
                        group.disarms[0] = Some(at);
                    } else {
                        group.disarms[1] = Some(at);
                    }
                }
            }
            None => self.add(id),
        }
    }

    /// AB-30: a clock step disarms every group until its next decided slot.
    /// The side stays.
    pub(super) fn disarm_all(&mut self) {
        for group in &mut self.list {
            group.armed = Arming::Disarmed(None);
            group.disarms = [None; 2];
        }
        self.changed = true;
    }

    /// AB-31 and AB-33: an accepted `ProtectSwitch`. The cut waits for the
    /// next group slot; side main arms the group; any command clears the
    /// split-mix alarm and stops its timer. No effect for a group that this
    /// receiver does not have.
    pub(super) fn command(&mut self, id: GroupId, side: Side) {
        if let Some(group) = self.get_mut(id) {
            group.command = Some(side);
            if side == Side::Main {
                group.armed = Arming::Armed;
            }
            group.split = false;
            group.split_due = None;
            self.changed = true;
        }
    }

    /// Keeps the groups for which `keep` is true.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(GroupId) -> bool) {
        let before = self.list.len();
        self.list.retain(|group| keep(group.id));
        self.changed |= self.list.len() != before;
    }

    /// True when a state of [`Self::states`] changed since the last call.
    pub(super) fn take_changed(&mut self) -> bool {
        core::mem::take(&mut self.changed)
    }

    /// Starts a block at media time `now`: no cut yet, and the split-mix
    /// alarm rises when its timer is due (AB-33).
    pub(super) fn begin_block(&mut self, now: u64) {
        for group in &mut self.list {
            group.before = group.side;
            group.cut = None;
            if group.split_due.is_some_and(|due| due <= now) {
                group.split = true;
                group.split_due = None;
                self.changed = true;
            }
        }
    }

    /// Decides one group slot at its deadline, media time `now`
    /// ([AB-27] to [AB-31]). `second` is the system rate in samples.
    /// Returns the slot time when the receiver cut to the backup by itself:
    /// the caller sends `ProtectReport` at once.
    pub(super) fn decide(
        &mut self,
        id: GroupId,
        slot: GroupSlot,
        now: u64,
        second: u64,
    ) -> Option<u64> {
        let group = self.get_mut(id)?;
        let before = (group.side, group.armed == Arming::Armed);
        let t = slot.time;
        // AB-30: the commits whose T this slot has reached.
        for at in group.disarms {
            if at.is_some_and(|at| t >= at) {
                group.armed = Arming::Disarmed(at);
            }
        }
        group.disarms = group.disarms.map(|at| at.filter(|&at| t < at));
        if group.armed == Arming::Disarmed(None) {
            group.armed = Arming::Disarmed(Some(t));
        }
        let mut reported = None;
        if let Some(side) = group.command.take() {
            group.side = side;
        } else if group.side == Side::Main {
            if let Arming::Disarmed(Some(since)) = group.armed
                && ((t >= since && slot.main) || now >= since.saturating_add(second))
            {
                group.armed = Arming::Armed;
            }
            if group.armed == Arming::Armed && !slot.main && slot.backup {
                group.side = Side::Backup;
                group.split_due = Some(now.saturating_add(second));
                reported = Some(t);
            }
        }
        if group.side != group.before {
            group.cut = Some(slot.offset);
        }
        let after = (group.side, group.armed == Arming::Armed);
        self.changed |= before != after;
        reported
    }

    /// The side that plays at block offset `offset`. A group that this
    /// receiver does not have plays the main.
    pub(super) fn side_at(&self, id: GroupId, offset: usize) -> Side {
        self.find(id)
            .ok()
            .and_then(|at| self.list.get(at))
            .map_or(Side::Main, |group| match group.cut {
                Some(cut) if offset >= cut => group.side,
                _ => group.before,
            })
    }

    /// Status key 7 ([AB-34]): the side that the receiver plays, or must
    /// play from its next group slot after an accepted command.
    pub(super) fn states(&self) -> impl Iterator<Item = ProtectState> + '_ {
        self.list.iter().map(|group| ProtectState {
            group: group.id,
            side: group.command.unwrap_or(group.side),
            armed: group.armed == Arming::Armed,
            split: group.split,
        })
    }
}
