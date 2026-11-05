//! The receiver: drop rules, A/B merge, receive buffers, presentation and
//! counters (01 section 7, 02 section 9, 03 section 4).

mod flow;
mod protect;
#[cfg(test)]
mod protect_tests;
mod ring;
mod slots;

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::time::Duration;

use tunnel_types::{
    ChannelRef, DeviceCounters, Dscp, FlowId, FlowRx, GroupId, MediaTime, PacketTime, Path,
    ProtectRef, ProtectState, PtpTimestamp, SampleRate, Side, TimeError,
};

pub use self::flow::{BlockSamples, FlowCounters, RxFlow, SelectedMap};
pub(crate) use self::flow::{HeldMap, RxBuffers};
use self::protect::{GroupSlot, Groups};
use crate::header::{HeaderError, MediaHeader};
use crate::layout::{FlowError, check_commit_time, check_rx};
use crate::retired::{Kind, Retired};
use crate::sample::Sample;

/// When and where a datagram arrived.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Arrival {
    /// The PTP time of the receive timestamp ([TIME-42]): the MAC timestamp
    /// on a hardware-class device, the most precise OS timestamp on a
    /// host-class device ([PROF-12], [PROF-13]).
    pub time: PtpTimestamp,
    /// The path of the interface that received the datagram ([AB-11]).
    pub interface: Path,
    /// The DSCP of the IPv4 header, if the I/O layer reads it (08 PF-6).
    pub dscp: Option<Dscp>,
}

/// The receiver's fixed internal time D from arrival to handoff
/// ([TIME-43]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InternalTime {
    /// Hardware class: a design constant that the device profile states
    /// ([PROF-12]).
    Hardware(Duration),
    /// Host class: (L mod B) samples, where B is the cycle size: the
    /// smallest packet time of the device's committed flows, or 12 when it
    /// has none ([PROF-15], 09 section 4.6).
    Host {
        /// The cycle size B.
        cycle: PacketTime,
    },
}

impl InternalTime {
    /// Returns the deadline of a packet: instant(t0 + L) − D. Implements
    /// [TIME-43] with D from [PROF-12] or [PROF-15]. For the host class
    /// this is instant(t0 + L − (L mod B)), the start of the cycle that
    /// hands off the packet's first sample.
    ///
    /// # Errors
    ///
    /// A [`TimeError`] when t0 + L is outside the media time or PTP range.
    pub fn deadline(
        self,
        timestamp: MediaTime,
        latency: u32,
        rate: SampleRate,
    ) -> Result<PtpTimestamp, TimeError> {
        let latency = u64::from(latency);
        match self {
            Self::Hardware(internal) => {
                let handoff = timestamp
                    .checked_add(latency)
                    .ok_or(TimeError::MediaTimeOverflow)?
                    .instant(rate)?;
                PtpTimestamp::from_nanos(handoff.as_nanos().saturating_sub(internal.as_nanos()))
            }
            Self::Host { cycle } => timestamp
                .checked_add(cycle.floor(latency))
                .ok_or(TimeError::MediaTimeOverflow)?
                .instant(rate),
        }
    }
}

/// Returns the arrival margin: deadline minus arrival time in µs, signed,
/// rounded down, and saturated to `i32`. Implements [TIME-44].
pub fn arrival_margin(deadline: PtpTimestamp, arrival: PtpTimestamp) -> i32 {
    let micros = deadline.nanos_since(arrival).div_euclid(1000);
    i32::try_from(micros).unwrap_or(if micros < 0 { i32::MIN } else { i32::MAX })
}

/// The buffer an RX half needs, in samples per channel: L + 2 × N, or with
/// the `committed` half that it replaces, the largest L of both plus 2 ×
/// the largest N of both ([TIME-45]).
fn required_buffer(flow: &FlowRx, committed: Option<&FlowRx>) -> u64 {
    let latency = |flow: &FlowRx| u64::from(flow.declared_latency);
    let samples = |flow: &FlowRx| u64::from(flow.packet_time.samples());
    let (l, n) = committed.map_or((latency(flow), samples(flow)), |old| {
        (
            latency(flow).max(latency(old)),
            samples(flow).max(samples(old)),
        )
    });
    l + 2 * n
}

/// An RX half made ready off the real-time path, for
/// [`Receiver::install`].
///
/// It holds every object that the change needs: the copy of the map, the
/// [WIRE-27] wait of each entry ([`Self::after`]), and the memory of a new
/// flow at the largest size that the buffer limit allows (ring, slot
/// records and room for held maps). So installing it allocates nothing,
/// and later changes of the flow never grow its memory ([PROF-36]).
#[derive(Debug)]
pub struct PreparedRx {
    map: HeldMap,
    buffers: RxBuffers,
}

impl PreparedRx {
    /// Checks `flow` and builds what installing it at commit time `at`
    /// needs. `buffer_limit` is the receiver's limit in samples per channel
    /// ([TIME-45]). Allocates.
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24, the
    /// errors of [`check_rx`], and [`FlowError::Buffer`] when L + 2 × N is
    /// above `buffer_limit`. The combined check of a replacement
    /// ([`Receiver::check`]) is Stage validation's.
    pub fn new(flow: &FlowRx, at: MediaTime, buffer_limit: u32) -> Result<Self, FlowError> {
        check_commit_time(at)?;
        check_rx(flow)?;
        let required = required_buffer(flow, None);
        if required > u64::from(buffer_limit) {
            return Err(FlowError::Buffer {
                required,
                available: buffer_limit,
            });
        }
        Ok(Self {
            map: HeldMap::new(flow, at.0),
            buffers: RxBuffers::full(buffer_limit),
        })
    }

    /// Makes each map entry wait for the flow of `previous`, the RX halves
    /// of the committed table before this commit, that presented its sink
    /// with a larger declared latency: that flow still presents the sink
    /// for its samples before the commit time ([WIRE-27]). Without this
    /// call both would present the sink for a short time. Allocates.
    #[must_use]
    pub fn after<'a>(mut self, previous: impl IntoIterator<Item = &'a FlowRx>) -> Self {
        let id = self.id();
        let holders: BTreeMap<ChannelRef, u32> = previous
            .into_iter()
            .filter(|flow| flow.id != id)
            .flat_map(|flow| {
                flow.map
                    .iter()
                    .map(|entry| (entry.sink, flow.declared_latency))
            })
            .collect();
        self.map.wait_for(|sink| holders.get(sink).copied());
        self
    }

    /// The flow ID.
    pub const fn id(&self) -> FlowId {
        self.map.id()
    }

    fn protect(&self) -> Option<ProtectRef> {
        self.map.flow().protect
    }

    const fn activation(&self) -> u64 {
        self.map.activation()
    }
}

/// [`Receiver::install`] has no room for another flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("the receiver has no room for another flow")]
pub struct ReceiverFull;

/// The rate and internal time that every flow of a receiver uses.
#[derive(Clone, Copy, Debug)]
struct Timing {
    rate: SampleRate,
    internal: InternalTime,
}

/// What the receiver did with a datagram: the drop rule that stopped it,
/// or acceptance ([WIRE-28]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Disposition {
    /// All checks passed. The slot is now accepted (counter: received).
    Accepted,
    /// Step 10: a copy of the slot was accepted before (counter: duplicate).
    Duplicate,
    /// Step 9: the copy arrived after its deadline (counter: late).
    Late,
    /// Step 5: the generation is not the applicable map's (device counter:
    /// wrong generation).
    WrongGeneration,
    /// Step 4: flow ID 0, no RX flow with this ID, or no map applies to the
    /// timestamp (device counter: unknown flow).
    UnknownFlow,
    /// Steps 1 to 3 and 6 to 8 (device counter: invalid).
    Invalid(Invalid),
}

/// The checks that count a datagram as invalid ([WIRE-28]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// Step 1: shorter than 16 bytes.
    Short,
    /// Step 2: version is not 0.
    Version,
    /// Step 3: type is not 0.
    Type,
    /// Step 6: the timestamp is not a multiple of N.
    Misaligned,
    /// Step 7: the length is not 16 + 3 × N × C.
    Length,
    /// Step 8: the packet arrived before instant(t0 − N) ([TIME-45]).
    Early,
}

/// The receive side of a device: its RX flows and device counters.
///
/// Sans-IO. Feed it every UDP datagram on the media port with
/// [`Self::receive`], move time on with [`Self::advance`], and read
/// samples with [`Self::present`]. Process events in time order: call
/// `advance(now)` after every datagram that arrived before `now`. A host
/// cycle (PROF-38) does this: read the queued datagrams, advance to the
/// cycle start, then present.
///
/// Memory is allocated when a flow is set up or its layout grows, never
/// per packet.
///
/// # Real-time use
///
/// A real-time thread must not allocate or free ([PROF-36]). Make the
/// receiver with [`Self::with_capacity`], build each change on another
/// thread with [`PreparedRx::new`], and give it to [`Self::install`]. Use
/// [`Self::remove_retiring`] and [`Self::advance_retiring`]: they hand each
/// object that the receiver stops using to a callback as [`Retired`], to be
/// dropped on another thread. [`Self::commit`], [`Self::remove`] and
/// [`Self::advance`] allocate and free in place.
#[derive(Debug)]
pub struct Receiver {
    timing: Timing,
    buffer_limit: u32,
    /// The flows in flow ID order.
    flows: Vec<RxFlow>,
    counters: DeviceCounters,
    /// The protected groups of the flows (03 section 9).
    groups: Groups,
}

impl Receiver {
    /// Returns a receiver with no flows.
    ///
    /// `buffer_limit` is the most samples per channel that the device can
    /// hold for one flow. A flow needs L + 2 × N ([TIME-45]). [PROF-05]
    /// gives the latencies a device must accept.
    pub const fn new(rate: SampleRate, internal: InternalTime, buffer_limit: u32) -> Self {
        Self {
            timing: Timing { rate, internal },
            buffer_limit,
            flows: Vec::new(),
            counters: DeviceCounters {
                invalid: 0,
                unknown_flow: 0,
                wrong_generation: 0,
                path_mismatch: 0,
            },
            groups: Groups::new(),
        }
    }

    /// Returns a receiver with no flows and room for `flows` flows, for
    /// [`Self::install`]. Removed flows hold their place until their last
    /// sample is presented, so give room for more than the most RX flows of
    /// one table. Allocates.
    pub fn with_capacity(
        rate: SampleRate,
        internal: InternalTime,
        buffer_limit: u32,
        flows: usize,
    ) -> Self {
        let mut receiver = Self::new(rate, internal, buffer_limit);
        receiver.flows.reserve_exact(flows);
        // Each group has at least two RX halves.
        receiver.groups = Groups::with_capacity(flows / 2 + 1);
        receiver
    }

    /// The position of flow `id`, or where it goes.
    fn find(&self, id: FlowId) -> Result<usize, usize> {
        self.flows.binary_search_by_key(&id, RxFlow::id)
    }

    fn get_mut(&mut self, id: FlowId) -> Option<&mut RxFlow> {
        let index = self.find(id).ok()?;
        self.flows.get_mut(index)
    }

    /// Sets D for every flow, for example when the host cycle size B
    /// changes after a commit ([PROF-15]).
    pub const fn set_internal_time(&mut self, internal: InternalTime) {
        self.timing.internal = internal;
    }

    /// Checks an RX layout at Stage: [`check_rx`] and the buffer limit
    /// ([TIME-45], [PROF-05], [ROUTE-52]).
    ///
    /// The flow needs L + 2 × N samples per channel. A put that replaces an
    /// RX half of the committed table needs the largest L of both layouts
    /// plus 2 × the largest N of both, because the ring holds samples of
    /// both maps during the change.
    ///
    /// # Errors
    ///
    /// The [`FlowError`] of the first broken rule. Its
    /// [`FlowError::error_code`] is the Stage error.
    pub fn check(&self, flow: &FlowRx) -> Result<(), FlowError> {
        check_rx(flow)?;
        let committed = self.flow(flow.id).and_then(RxFlow::committed);
        let required = required_buffer(flow, committed);
        if required > u64::from(self.buffer_limit) {
            return Err(FlowError::Buffer {
                required,
                available: self.buffer_limit,
            });
        }
        Ok(())
    }

    /// Puts an RX half that applies to packets with timestamps at or after
    /// the commit time `at` ([ROUTE-53]). A new flow starts there. A
    /// changed flow keeps its previous map for earlier timestamps until its
    /// presentation passes `at` + L ([WIRE-25]) and its last slot has its
    /// lost decision ([TIME-47]). It keeps its counters ([ROUTE-62]).
    ///
    /// Call it when the Commit arrives, with the commit time even when the
    /// commit is late ([WIRE-26]). Packets select their map by timestamp,
    /// so a map put before `at` takes effect at `at`.
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24, and the
    /// errors of [`Self::check`].
    pub fn commit(&mut self, flow: &FlowRx, at: MediaTime) -> Result<(), FlowError> {
        check_commit_time(at)?;
        self.check(flow)?;
        let limit = self.buffer_limit;
        self.groups.reserve();
        self.note_protect(flow.id, flow.protect, at.0);
        let mut map = HeldMap::new(flow, at.0);
        if let Some(before) = at.0.checked_sub(1) {
            map.wait_for(|sink| {
                self.flows
                    .iter()
                    .filter(|other| other.id() != flow.id)
                    .find_map(|other| other.latency_for(before, sink))
            });
        }
        match self.find(flow.id) {
            Ok(index) => {
                if let Some(held) = self.flows.get_mut(index) {
                    held.commit(map, limit);
                }
            }
            Err(index) => self.flows.insert(index, RxFlow::new(map, limit)),
        }
        Ok(())
    }

    /// Puts a prepared RX half, as [`Self::commit`] does, without
    /// allocating or freeing ([PROF-36]). Call it when the Commit arrives
    /// ([WIRE-26]).
    ///
    /// A change of a flow that the receiver holds uses the flow's memory;
    /// the replaced maps and the unused memory of `prepared` go to
    /// `retire`. A new flow takes the memory of `prepared`.
    ///
    /// # Errors
    ///
    /// [`ReceiverFull`] when `prepared` is a new flow and the receiver has
    /// no room for one more ([`Self::with_capacity`]). `prepared` then goes
    /// to `retire`.
    pub fn install<R: FnMut(Retired)>(
        &mut self,
        prepared: PreparedRx,
        retire: &mut R,
    ) -> Result<(), ReceiverFull> {
        let limit = self.buffer_limit;
        self.note_protect(prepared.id(), prepared.protect(), prepared.activation());
        match self.find(prepared.id()) {
            Ok(index) => {
                if let Some(flow) = self.flows.get_mut(index) {
                    flow.install(prepared.map, limit, retire);
                }
                retire(Retired(Kind::RxBuffers(prepared.buffers)));
            }
            Err(_) if self.flows.len() == self.flows.capacity() => {
                retire(Retired(Kind::RxPrepared(prepared)));
                return Err(ReceiverFull);
            }
            Err(index) => {
                let mut flow = RxFlow::with_buffers(prepared.id(), prepared.buffers);
                flow.install(prepared.map, limit, retire);
                self.flows.insert(index, flow);
            }
        }
        Ok(())
    }

    /// Removes an RX half at the commit time `at`. Packets with timestamps
    /// at or after `at` find no map. Samples before `at` are still
    /// presented, and the flow goes away once they are presented and
    /// counted ([ROUTE-53], [TIME-47]).
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24, and
    /// [`FlowError::UnknownFlow`] when the flow is not set up.
    pub fn remove(&mut self, id: FlowId, at: MediaTime) -> Result<(), FlowError> {
        self.remove_retiring(id, at, &mut drop)
    }

    /// Removes an RX half as [`Self::remove`] does, and gives the maps that
    /// it drops to `retire` instead of freeing them ([PROF-36]).
    ///
    /// # Errors
    ///
    /// The errors of [`Self::remove`].
    pub fn remove_retiring<R: FnMut(Retired)>(
        &mut self,
        id: FlowId,
        at: MediaTime,
        retire: &mut R,
    ) -> Result<(), FlowError> {
        check_commit_time(at)?;
        if self.find(id).is_err() {
            return Err(FlowError::UnknownFlow(id));
        }
        self.note_protect(id, None, at.0);
        self.get_mut(id)
            .ok_or(FlowError::UnknownFlow(id))?
            .remove(at.0, retire);
        Ok(())
    }

    /// AB-30: a commit at `at` gives flow `id` the protection `new`. A put
    /// or a removal of a main RX half disarms its group at T; a new group
    /// starts disarmed.
    fn note_protect(&mut self, id: FlowId, new: Option<ProtectRef>, at: u64) {
        let old = self
            .flow(id)
            .and_then(RxFlow::committed)
            .and_then(|flow| flow.protect);
        if old == new {
            return;
        }
        for protect in [old, new].into_iter().flatten() {
            match protect.side() {
                Side::Main => self.groups.disarm_at(protect.group(), at),
                Side::Backup => self.groups.add(protect.group()),
            }
        }
    }

    /// Applies the drop rules to one UDP datagram on the media port, in the
    /// order of [WIRE-28], merges A/B copies by slot ([AB-09], [AB-10]),
    /// and stores the samples of an accepted packet. Counts the result.
    ///
    /// Also records the arrival margin of every copy that passes steps 1 to
    /// 8 ([TIME-44]), counts those copies per interface path, and counts a
    /// path bit that does not match the interface ([AB-11]). The merge
    /// itself does not use the path.
    ///
    /// Never allocates and never panics.
    pub fn receive(&mut self, datagram: &[u8], arrival: &Arrival) -> Disposition {
        self.receive_storing(datagram, arrival, true)
    }

    /// Judges and counts one datagram exactly as [`Self::receive`] does,
    /// with the same disposition, counters, margins, slot records and lost
    /// decisions, but stores no sample: what this receiver presents of the
    /// slot reads as missing. For a host whose presentation of the slot
    /// comes from elsewhere (a packet backend).
    ///
    /// Never allocates and never panics.
    pub fn judge(&mut self, datagram: &[u8], arrival: &Arrival) -> Disposition {
        self.receive_storing(datagram, arrival, false)
    }

    fn receive_storing(&mut self, datagram: &[u8], arrival: &Arrival, store: bool) -> Disposition {
        let disposition = match MediaHeader::decode(datagram) {
            Ok(header) => {
                if header.path != arrival.interface {
                    self.counters.path_mismatch += 1;
                }
                let timing = self.timing;
                match self.get_mut(header.flow) {
                    Some(flow) => flow.receive(&header, datagram, arrival, timing, store),
                    None => Disposition::UnknownFlow,
                }
            }
            Err(HeaderError::Short(_)) => Disposition::Invalid(Invalid::Short),
            Err(HeaderError::Version(_)) => Disposition::Invalid(Invalid::Version),
            Err(HeaderError::Type(_)) => Disposition::Invalid(Invalid::Type),
            Err(HeaderError::FlowIdZero) => Disposition::UnknownFlow,
        };
        match disposition {
            Disposition::UnknownFlow => self.counters.unknown_flow += 1,
            Disposition::WrongGeneration => self.counters.wrong_generation += 1,
            Disposition::Invalid(_) => self.counters.invalid += 1,
            // The flow counts these.
            Disposition::Accepted | Disposition::Duplicate | Disposition::Late => {}
        }
        disposition
    }

    /// Moves time on to `now`: counts lost slots ([TIME-47]), releases
    /// maps whose presentation is over ([WIRE-25]), and drops removed flows
    /// that are fully presented and counted.
    pub fn advance(&mut self, now: PtpTimestamp) {
        self.advance_retiring(now, &mut drop);
    }

    /// Moves time on as [`Self::advance`] does, and gives the released maps
    /// and finished flows to `retire` instead of freeing them
    /// ([PROF-36]).
    pub fn advance_retiring<R: FnMut(Retired)>(&mut self, now: PtpTimestamp, retire: &mut R) {
        let rate = self.timing.rate;
        let media = |time: PtpTimestamp| time.to_media_time(rate).map_or(u64::MAX, |m| m.0);
        let current = media(now);
        let before = now
            .as_nanos()
            .checked_sub(1)
            .and_then(|nanos| PtpTimestamp::from_nanos(nanos).ok())
            .map(media);
        let mut retired = false;
        let mut retire = |item| {
            retired = true;
            retire(item);
        };
        let mut index = 0;
        while let Some(flow) = self.flows.get_mut(index) {
            flow.advance(current, before, &mut retire);
            if flow.is_finished(current) {
                retire(Retired(Kind::RxFlow(self.flows.remove(index))));
            } else {
                index += 1;
            }
        }
        if retired {
            let flows = &self.flows;
            self.groups
                .retain(|id| flows.iter().any(|flow| flow.has_group(id)));
        }
    }

    /// Returns the earliest instant at which [`Self::advance`] changes
    /// state, or `None` when no lost decision, map release or removal
    /// waits. A device that sleeps between events wakes at this time.
    pub fn next_deadline(&self) -> Option<PtpTimestamp> {
        self.flows
            .iter()
            .filter_map(|flow| flow.next_deadline(self.timing))
            .min()
    }

    /// Hands off every sample whose presentation time is `presentation`
    /// ([TIME-40]): for each flow, sample `presentation − L` goes to each
    /// sink that the applicable map pairs with its position ([WIRE-27]).
    /// A missing sample is zero ([TIME-48]).
    ///
    /// `sink` gets the sink channel and the sample, at most once per sink.
    /// When a commit moved a sink to a flow with a smaller declared latency,
    /// two maps target it for a short time; only the map with the earlier
    /// activation presents to it ([WIRE-27]). The new map knows from its
    /// commit ([`Self::commit`], [`PreparedRx::after`]) until when to leave
    /// the sink alone, so this needs no search across flows. A sink that no
    /// flow presents at this time gets no call: the caller presents zero
    /// there.
    ///
    /// Never allocates. The work is one map lookup per flow and one step per
    /// map entry ([PROF-38]).
    ///
    /// A protected half presents only while its group plays its side (03
    /// AB-26): the side after the last decision of
    /// [`Self::decide_groups`].
    pub fn present<F: FnMut(&ChannelRef, Sample)>(&self, presentation: MediaTime, mut sink: F) {
        let p = presentation.0;
        for flow in &self.flows {
            if let Some(presenting) = flow.presenting(p)
                && self.plays(presenting.flow(), usize::MAX)
            {
                flow.present(p, presenting, &mut sink);
            }
        }
    }

    /// True when RX half `flow` presents at block offset `offset`: it is
    /// not protected, or its group plays its role there (03 AB-26).
    fn plays(&self, flow: &FlowRx, offset: usize) -> bool {
        flow.protect
            .is_none_or(|p| self.groups.side_at(p.group(), offset) == p.side())
    }

    /// Presents one block without allocating, freeing, or changing RX state.
    ///
    /// `sink` gets a channel, its first cycle offset, and consecutive samples
    /// for one active map entry. Missing samples yield zero. Held entries and
    /// times with no applicable map make no call; the caller clears its
    /// buffers first. Callbacks visit flows in ID order, each flow's active
    /// map segments in time order, and entries in map order. Their final
    /// per-time writes match consecutive calls of [`Self::present`].
    ///
    /// `cycle` sets this call's block length only. It does not change RX
    /// timing, receive deadlines, or the device cycle size.
    ///
    /// # Errors
    ///
    /// [`TimeError::MediaTimeOverflow`] when the last presentation time does
    /// not fit in u64. No callback runs in that case.
    pub fn present_block<F>(
        &self,
        start: MediaTime,
        cycle: PacketTime,
        mut sink: F,
    ) -> Result<(), TimeError>
    where
        F: FnMut(&ChannelRef, usize, BlockSamples<'_>),
    {
        let count = usize::from(cycle.samples());
        start
            .checked_add(u64::from(cycle.samples()) - 1)
            .ok_or(TimeError::MediaTimeOverflow)?;
        let allow = |flow: &FlowRx, offset| self.plays(flow, offset);
        for flow in &self.flows {
            flow.present_block(start.0, count, &allow, &mut sink);
        }
        Ok(())
    }

    /// Decides the protected group slots whose first sample is presented
    /// in the block `start` to `start + cycle − 1` (03 AB-26 to AB-31,
    /// AB-33). Call it once per block, at the block's start, after the
    /// datagrams that arrived by then and [`Self::advance`], and before
    /// presenting the block: for a host-class receiver that start is the
    /// deadline of every such slot ([PROF-15]).
    ///
    /// On side main and armed, a group slot whose main slot is missing and
    /// whose backup slot is valid cuts the group to the backup at that
    /// slot's first sample, for every protected sink of the group at once
    /// (AB-28); `report` gets the group and the slot's media time, for
    /// `ProtectReport` (AB-27). A pending `ProtectSwitch` cuts at the
    /// first slot decided after it ([`Self::protect_switch`]). The cut is
    /// hard: no zeros, no fade.
    ///
    /// Never allocates. The work is one map lookup per flow and group.
    pub fn decide_groups<F: FnMut(GroupId, MediaTime)>(
        &mut self,
        start: MediaTime,
        cycle: PacketTime,
        mut report: F,
    ) {
        let now = start.0;
        let second = u64::from(self.timing.rate.hz());
        let count = usize::from(cycle.samples());
        self.groups.begin_block(now);
        for index in 0.. {
            let Some(id) = self.groups.ids().nth(index) else {
                break;
            };
            if let Some(slot) = self.group_slot(id, now, count)
                && let Some(time) = self.groups.decide(id, slot, now, second)
            {
                report(id, MediaTime(time));
            }
        }
    }

    /// The group slot of group `id` whose first sample is presented in the
    /// block of `count` samples at `start`, with its validity (AB-23).
    fn group_slot(&self, id: GroupId, start: u64, count: usize) -> Option<GroupSlot> {
        for flow in &self.flows {
            for offset in 0..count {
                let Some(presenting) = flow.presenting(start + offset as u64) else {
                    continue;
                };
                let rx = presenting.flow();
                if rx.protect.is_none_or(|p| p.group() != id) {
                    break;
                }
                let n = u64::from(rx.packet_time.samples());
                let to_slot = (n - presenting.time() % n) % n;
                let first = offset + usize::try_from(to_slot).ok()?;
                if first >= count {
                    return None;
                }
                let time = flow.presenting(start + first as u64)?.time();
                return Some(GroupSlot {
                    time,
                    offset: first,
                    main: self.slot_valid(id, Side::Main, time),
                    backup: self.slot_valid(id, Side::Backup, time),
                });
            }
        }
        None
    }

    /// AB-23: every RX half of group `id` with role `side` accepted a copy
    /// of slot `time`, and there is at least one.
    fn slot_valid(&self, id: GroupId, side: Side, time: u64) -> bool {
        let mut halves = self
            .flows
            .iter()
            .filter(|flow| {
                flow.protect_at(time)
                    .is_some_and(|p| p.group() == id && p.side() == side)
            })
            .peekable();
        halves.peek().is_some() && halves.all(|flow| flow.accepted(time))
    }

    /// An accepted `ProtectSwitch` (03 AB-31): the group cuts to `side` at
    /// the first group slot that [`Self::decide_groups`] decides after this
    /// call, with no check of that slot. Side main also arms the group;
    /// every command clears the split-mix alarm (AB-33). No effect for a
    /// group with no RX half here.
    pub fn protect_switch(&mut self, group: GroupId, side: Side) {
        self.groups.command(group, side);
    }

    /// Each protected group with RX halves here, in group order: Status key
    /// 7 ([AB-34]).
    pub fn protect_states(&self) -> impl Iterator<Item = ProtectState> + '_ {
        self.groups.states()
    }

    /// True when a state of [`Self::protect_states`] changed since the last
    /// call: a group came or went, cut, armed or disarmed, took a command,
    /// or raised the split-mix alarm.
    pub fn protect_changed(&mut self) -> bool {
        self.groups.take_changed()
    }

    /// Discards every buffered sample after the device steps its clock, so
    /// it presents zeros until packets of the new timeline arrive. Lost
    /// counting restarts at the next accepted packet. Implements the
    /// receive side of [TIME-36].
    ///
    /// Every protected group is disarmed until its next decided slot (03
    /// AB-30). Its side stays.
    pub fn clock_step(&mut self) {
        for flow in &mut self.flows {
            flow.clock_step();
        }
        self.groups.disarm_all();
    }

    /// Returns the device counters (`status` key 6, [WIRE-29], [AB-11]).
    pub const fn counters(&self) -> DeviceCounters {
        self.counters
    }

    /// Returns the RX flow with this ID.
    pub fn flow(&self, id: FlowId) -> Option<&RxFlow> {
        self.flows.get(self.find(id).ok()?)
    }

    /// Returns the held map of flow `id` that applies to `timestamp`: the
    /// map by which [`Self::receive`] judges a datagram with that flow ID
    /// and timestamp. `None` when no map applies.
    pub fn selected_map(&self, id: FlowId, timestamp: MediaTime) -> Option<SelectedMap<'_>> {
        self.flow(id)?.selected(timestamp.0)
    }

    /// Returns every RX flow in flow ID order, for Status ([ROUTE-63]).
    pub fn flows_mut(&mut self) -> impl Iterator<Item = &mut RxFlow> {
        self.flows.iter_mut()
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;

    use tunnel_types::{ErrorCode, Generation, RxMap};

    use super::*;
    use crate::layout::tests::{rx_flow, sink};
    use crate::payload::pack_test_pattern;

    const RATE: SampleRate = SampleRate::Hz96000;
    /// A base timestamp of 1 s, so instant(t0 − N) exists.
    const BASE: u64 = 96_000;

    fn flow_id(id: u32) -> FlowId {
        FlowId::new(id).unwrap()
    }

    /// The PTP time `offset_ns` after instant(`media`).
    fn at(media: u64, offset_ns: i64) -> PtpTimestamp {
        let base = MediaTime(media).instant(RATE).unwrap().as_nanos();
        PtpTimestamp::from_nanos(base.checked_add_signed(i128::from(offset_ns)).unwrap()).unwrap()
    }

    fn arrival(time: PtpTimestamp, interface: Path) -> Arrival {
        Arrival {
            time,
            interface,
            dscp: None,
        }
    }

    /// A datagram of `channels` channels filled with the test pattern of
    /// source channels 0, 1, ….
    fn datagram(
        flow: u32,
        generation: u16,
        path: Path,
        timestamp: u64,
        packet_time: PacketTime,
        channels: u16,
    ) -> Vec<u8> {
        let header = MediaHeader {
            path,
            generation: Generation(generation),
            flow: flow_id(flow),
            timestamp: MediaTime(timestamp),
        };
        let mut bytes = header.encode().to_vec();
        let sources: Vec<u16> = (0..channels).collect();
        let mut payload = vec![0; packet_time.payload_len(channels)];
        pack_test_pattern(packet_time, &sources, MediaTime(timestamp), &mut payload).unwrap();
        bytes.extend_from_slice(&payload);
        bytes
    }

    fn receiver() -> Receiver {
        Receiver::new(RATE, InternalTime::Hardware(Duration::ZERO), 1_000)
    }

    /// Returns what the receiver presents at `presentation`, as (sink
    /// channel, sample) pairs.
    fn presented(rx: &Receiver, presentation: u64) -> Vec<(u16, Sample)> {
        let mut out = Vec::new();
        rx.present(MediaTime(presentation), |sink, sample| {
            out.push((sink.channel, sample));
        });
        out
    }

    /// Compare callback presence and order at each time, including repeated
    /// writes to a sink. Block callback order across different times may differ.
    fn assert_block_matches_scalar(
        rx: &Receiver,
        start: u64,
        cycle: PacketTime,
    ) -> Vec<Vec<(ChannelRef, Sample)>> {
        let count = usize::from(cycle.samples());
        let mut scalar = vec![Vec::new(); count];
        for (offset, writes) in scalar.iter_mut().enumerate() {
            rx.present(MediaTime(start + offset as u64), |sink, sample| {
                writes.push((*sink, sample));
            });
        }
        let mut block = vec![Vec::new(); count];
        rx.present_block(MediaTime(start), cycle, |sink, offset, mut samples| {
            let len = samples.len();
            assert!(len > 0 && offset + len <= count);
            for index in 0..len {
                assert_eq!(samples.size_hint(), (len - index, Some(len - index)));
                block[offset + index].push((*sink, samples.next().unwrap()));
            }
            assert_eq!(samples.len(), 0);
            assert_eq!(samples.next(), None);
            assert_eq!(samples.next(), None);
        })
        .unwrap();
        assert_eq!(block, scalar, "block at {start}, cycle {cycle:?}");
        block
    }

    #[test]
    fn blocks_match_scalar_for_packet_times_high_times_and_signed_samples() {
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
        ];
        for packet_time in PacketTime::ALL {
            for raw_base in [
                BASE,
                u64::from(u32::MAX) + 100,
                171_840_000_000_000,
                u64::MAX - 200,
            ] {
                let base = MediaTime(raw_base).packet_floor(PacketTime::N24).0;
                let mut rx =
                    Receiver::with_capacity(RATE, InternalTime::Hardware(Duration::ZERO), 1_000, 2);
                let mut flow = rx_flow(2, 0, packet_time, 4, 16);
                flow.map = [(2, 10), (0, 11), (2, 12), (1, 13)]
                    .map(|(position, channel)| RxMap {
                        position,
                        sink: sink(channel),
                    })
                    .to_vec();
                rx.install(
                    PreparedRx::new(&flow, MediaTime(0), 1_000).unwrap(),
                    &mut drop,
                )
                .unwrap();
                // Flow ID order must win even when installation order differs.
                let mut earlier = rx_flow(1, 0, packet_time, 1, 16);
                earlier.map[0].sink = sink(10);
                rx.install(
                    PreparedRx::new(&earlier, MediaTime(0), 1_000).unwrap(),
                    &mut drop,
                )
                .unwrap();
                for offset in (0..48).step_by(usize::from(packet_time.samples())) {
                    // Leave alternating packets absent, including at block boundaries.
                    if offset / usize::from(packet_time.samples()) % 2 != 0 {
                        continue;
                    }
                    let time = base + offset as u64;
                    let mut bytes = datagram(2, 0, Path::A, time, packet_time, 4);
                    for (index, word) in bytes[16..].chunks_exact_mut(3).enumerate() {
                        word.copy_from_slice(&values[index % values.len()].to_be_bytes());
                    }
                    assert_eq!(
                        rx.receive(&bytes, &arrival(at(time, 0), Path::A)),
                        Disposition::Accepted
                    );
                    assert_eq!(
                        rx.receive(
                            &datagram(1, 0, Path::A, time, packet_time, 1),
                            &arrival(at(time, 0), Path::A)
                        ),
                        Disposition::Accepted
                    );
                }
                for cycle in PacketTime::ALL {
                    for offset in [0, 1, 10, 23] {
                        let writes = assert_block_matches_scalar(&rx, base + 16 + offset, cycle);
                        if offset == 0 {
                            assert_eq!(
                                writes[0][1..],
                                [
                                    (sink(10), values[2]),
                                    (sink(11), values[0]),
                                    (sink(12), values[2]),
                                    (sink(13), values[1]),
                                ]
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn block_map_segments_follow_latency_increases_and_decreases() {
        let t = BASE + 240;
        for (old_latency, new_latency) in [(16, 24), (24, 16)] {
            let mut rx = receiver();
            rx.commit(&rx_flow(1, 0, PacketTime::N3, 2, old_latency), MediaTime(0))
                .unwrap();
            let mut new = rx_flow(1, 1, PacketTime::N3, 2, new_latency);
            new.map = vec![
                RxMap {
                    position: 1,
                    sink: sink(7),
                },
                RxMap {
                    position: 1,
                    sink: sink(8),
                },
            ];
            rx.commit(&new, MediaTime(t)).unwrap();
            for time in (t - 24..t + 27).step_by(3) {
                let generation = u16::from(time >= t);
                assert_eq!(
                    rx.receive(
                        &datagram(1, generation, Path::A, time, PacketTime::N3, 2),
                        &arrival(at(time, 0), Path::A)
                    ),
                    Disposition::Accepted
                );
            }
            let start = t + u64::from(old_latency) - 5;
            let writes = assert_block_matches_scalar(&rx, start, PacketTime::N24);
            for (offset, writes) in writes.iter().enumerate() {
                let presentation = start + offset as u64;
                let expected = if presentation < t + u64::from(old_latency) {
                    vec![
                        (
                            sink(0),
                            crate::test_pattern(
                                0,
                                MediaTime(presentation - u64::from(old_latency)),
                            ),
                        ),
                        (
                            sink(1),
                            crate::test_pattern(
                                1,
                                MediaTime(presentation - u64::from(old_latency)),
                            ),
                        ),
                    ]
                } else if presentation < t + u64::from(old_latency.max(new_latency)) {
                    Vec::new()
                } else {
                    let value =
                        crate::test_pattern(1, MediaTime(presentation - u64::from(new_latency)));
                    vec![(sink(7), value), (sink(8), value)]
                };
                assert_eq!(*writes, expected);
            }
        }
    }

    #[test]
    fn block_sink_handoffs_keep_held_prefixes_for_both_flow_orders() {
        let t = BASE + 240;
        for (old_id, new_id) in [(1, 2), (2, 1)] {
            for (old_latency, new_latency) in [(24, 16), (16, 24)] {
                for prepared in [false, true] {
                    let old = rx_flow(old_id, 0, PacketTime::N3, 2, old_latency);
                    let mut new = rx_flow(new_id, 0, PacketTime::N3, 2, new_latency);
                    new.map = [(1, 0), (0, 2)]
                        .map(|(position, channel)| RxMap {
                            position,
                            sink: sink(channel),
                        })
                        .to_vec();
                    let mut rx = Receiver::with_capacity(
                        RATE,
                        InternalTime::Hardware(Duration::ZERO),
                        1_000,
                        2,
                    );
                    if prepared {
                        rx.install(
                            PreparedRx::new(&old, MediaTime(0), 1_000).unwrap(),
                            &mut drop,
                        )
                        .unwrap();
                        rx.remove(flow_id(old_id), MediaTime(t)).unwrap();
                        rx.install(
                            PreparedRx::new(&new, MediaTime(t), 1_000)
                                .unwrap()
                                .after([&old]),
                            &mut drop,
                        )
                        .unwrap();
                    } else {
                        rx.commit(&old, MediaTime(0)).unwrap();
                        rx.remove(flow_id(old_id), MediaTime(t)).unwrap();
                        rx.commit(&new, MediaTime(t)).unwrap();
                    }
                    for (id, from) in [(old_id, t - 24), (new_id, t)] {
                        for time in (from..from + 24).step_by(3) {
                            assert_eq!(
                                rx.receive(
                                    &datagram(id, 0, Path::A, time, PacketTime::N3, 2),
                                    &arrival(at(time, 0), Path::A)
                                ),
                                Disposition::Accepted
                            );
                        }
                    }
                    let start = t + 11;
                    let writes = assert_block_matches_scalar(&rx, start, PacketTime::N24);
                    for (offset, writes) in writes.iter().enumerate() {
                        let presentation = start + offset as u64;
                        let holder: Vec<_> = writes
                            .iter()
                            .filter(|(channel, _)| *channel == sink(0))
                            .collect();
                        if presentation < t + u64::from(old_latency) {
                            assert_eq!(
                                holder,
                                [&(
                                    sink(0),
                                    crate::test_pattern(
                                        0,
                                        MediaTime(presentation - u64::from(old_latency))
                                    )
                                )]
                            );
                        } else if presentation < t + u64::from(old_latency.max(new_latency)) {
                            assert!(holder.is_empty());
                        } else {
                            assert_eq!(
                                holder,
                                [&(
                                    sink(0),
                                    crate::test_pattern(
                                        1,
                                        MediaTime(presentation - u64::from(new_latency))
                                    )
                                )]
                            );
                        }
                    }
                    let mut ranges = Vec::new();
                    rx.present_block(
                        MediaTime(start),
                        PacketTime::N24,
                        |channel, offset, samples| {
                            ranges.push((channel.channel, offset, samples.len()));
                        },
                    )
                    .unwrap();
                    let first =
                        usize::try_from(u64::from(old_latency.max(new_latency)) - 11).unwrap();
                    assert!(ranges.contains(&(0, first, 24 - first)));
                    let independent = usize::try_from(u64::from(new_latency) - 11).unwrap();
                    assert!(ranges.contains(&(2, independent, 24 - independent)));
                }
            }
        }
    }

    #[test]
    fn block_presentation_preserves_state_through_removal_and_clock_step() {
        let t = BASE + 240;
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        rx.remove(flow_id(1), MediaTime(t)).unwrap();
        let bytes = datagram(1, 0, Path::A, t - 3, PacketTime::N3, 1);
        let arrived = arrival(at(t, 0), Path::A);
        assert_eq!(rx.receive(&bytes, &arrived), Disposition::Accepted);
        assert_eq!(rx.receive(&bytes, &arrived), Disposition::Duplicate);
        assert_eq!(
            rx.receive(&bytes, &arrival(at(t + 14, 0), Path::A)),
            Disposition::Late
        );
        rx.advance(at(t + 8, 0));
        for stepped in [false, true] {
            if stepped {
                rx.clock_step();
            }
            let state = alloc::format!("{rx:?}");
            let deadline = rx.next_deadline();
            let writes = assert_block_matches_scalar(&rx, t + 12, PacketTime::N24);
            assert_eq!(alloc::format!("{rx:?}"), state);
            assert_eq!(rx.next_deadline(), deadline);
            assert!(writes[4..].iter().all(Vec::is_empty));
            if stepped {
                assert!(
                    writes[..4]
                        .iter()
                        .all(|samples| samples == &[(sink(0), Sample::ZERO)])
                );
            } else {
                assert_eq!(
                    writes[3],
                    [(sink(0), crate::test_pattern(0, MediaTime(t - 1)))]
                );
            }
            let counters = rx.flow(flow_id(1)).unwrap().counters();
            assert_eq!(
                (
                    counters.received,
                    counters.duplicate,
                    counters.late,
                    counters.lost
                ),
                (1, 1, 1, 0)
            );
        }
        rx.advance(at(t + 32, 1));
        assert!(rx.flow(flow_id(1)).is_none());
        assert_block_matches_scalar(&rx, t + 32, PacketTime::N24);
    }

    #[test]
    fn block_overflow_is_rejected_before_any_callback() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        for cycle in PacketTime::ALL {
            let last_start = u64::MAX - u64::from(cycle.samples()) + 1;
            let mut callbacks = 0;
            assert_eq!(
                rx.present_block(MediaTime(last_start + 1), cycle, |_, _, _| callbacks += 1),
                Err(TimeError::MediaTimeOverflow)
            );
            assert_eq!(callbacks, 0);
            let writes = assert_block_matches_scalar(&rx, last_start, cycle);
            assert!(
                writes
                    .iter()
                    .all(|samples| samples == &[(sink(0), Sample::ZERO)])
            );
        }
    }

    /// Each drop rule of [WIRE-28], its counter, and the order of steps 5
    /// before 7 and 9 before 10.
    #[test]
    fn drop_rules_in_order() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 3, PacketTime::N3, 2, 16), MediaTime(BASE))
            .unwrap();
        let t0 = BASE + 30;
        let good = datagram(1, 3, Path::A, t0, PacketTime::N3, 2);
        let on_time = arrival(at(t0 + 3, 0), Path::A);

        let mut version = good.clone();
        version[0] = 0x10;
        let mut kind = good.clone();
        kind[0] = 0x01;
        let mut short_payload = good.clone();
        short_payload.pop();
        let cases = [
            (good[..15].to_vec(), Disposition::Invalid(Invalid::Short)),
            (version, Disposition::Invalid(Invalid::Version)),
            (kind, Disposition::Invalid(Invalid::Type)),
            (
                datagram(9, 3, Path::A, t0, PacketTime::N3, 2),
                Disposition::UnknownFlow,
            ),
            (
                datagram(1, 3, Path::A, BASE - 24, PacketTime::N3, 2),
                Disposition::UnknownFlow,
            ),
            // Wrong generation and wrong length: step 5 comes first.
            (
                datagram(1, 4, Path::A, t0, PacketTime::N3, 1),
                Disposition::WrongGeneration,
            ),
            (
                datagram(1, 3, Path::A, t0 + 1, PacketTime::N3, 2),
                Disposition::Invalid(Invalid::Misaligned),
            ),
            (short_payload, Disposition::Invalid(Invalid::Length)),
        ];
        for (bytes, expected) in &cases {
            assert_eq!(rx.receive(bytes, &on_time), *expected);
        }
        let mut zero = good.clone();
        zero[4..8].fill(0);
        assert_eq!(rx.receive(&zero, &on_time), Disposition::UnknownFlow);

        // Step 8: early is before instant(t0 − N), not at it.
        assert_eq!(
            rx.receive(&good, &arrival(at(t0 - 3, -1), Path::A)),
            Disposition::Invalid(Invalid::Early)
        );
        assert_eq!(
            rx.receive(&good, &arrival(at(t0 - 3, 0), Path::A)),
            Disposition::Accepted
        );
        // A copy at the deadline instant(t0 + L) is in time; after it, late
        // comes before duplicate.
        assert_eq!(
            rx.receive(&good, &arrival(at(t0 + 16, 0), Path::A)),
            Disposition::Duplicate
        );
        assert_eq!(
            rx.receive(&good, &arrival(at(t0 + 16, 1), Path::A)),
            Disposition::Late
        );

        assert_eq!(
            rx.counters(),
            DeviceCounters {
                invalid: 6,
                unknown_flow: 3,
                wrong_generation: 1,
                path_mismatch: 0
            }
        );
        let counters = rx.flow(flow_id(1)).unwrap().counters();
        assert_eq!(
            (counters.received, counters.duplicate, counters.late),
            (1, 1, 1)
        );
    }

    /// [AB-09] to [AB-11]: the first copy in time wins whatever its path;
    /// the margin covers the slower copy; a crossed path bit is counted and
    /// still merged.
    #[test]
    fn merge_by_slot_ignores_the_path() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let t0 = BASE;
        let a = datagram(1, 0, Path::A, t0, PacketTime::N3, 1);
        let b = datagram(1, 0, Path::B, t0, PacketTime::N3, 1);
        // Deadline instant(t0 + 16); the B copy has 100 µs of margin, the A
        // copy 50 µs.
        assert_eq!(
            rx.receive(&b, &arrival(at(t0 + 16, -100_000), Path::B)),
            Disposition::Accepted
        );
        assert_eq!(
            rx.receive(&a, &arrival(at(t0 + 16, -50_000), Path::A)),
            Disposition::Duplicate
        );
        // Path B copy on the A interface: a mismatch, merged as usual.
        let next = datagram(1, 0, Path::B, t0 + 3, PacketTime::N3, 1);
        assert_eq!(
            rx.receive(&next, &arrival(at(t0 + 19, -150_000), Path::A)),
            Disposition::Accepted
        );
        assert_eq!(rx.counters().path_mismatch, 1);

        let flow = rx.flows_mut().next().unwrap();
        let counters = flow.counters();
        assert_eq!((counters.received, counters.duplicate), (2, 1));
        assert_eq!((counters.copies_a, counters.copies_b), (2, 1));
        let stats = flow.report();
        assert_eq!(stats.margin_us, Some(50));
        assert_eq!(stats.more.unwrap().copies_b, Some(1));
        // The margin interval starts again; the counters stay.
        assert_eq!(flow.report().margin_us, None);
        assert_eq!(flow.report().received, 2);
    }

    /// [TIME-40], [TIME-48] and [WIRE-27]: sample t is presented at t + L
    /// to every sink of its position; missing samples are zero; unlisted
    /// positions are dropped.
    #[test]
    fn presentation_follows_the_map() {
        let mut rx = receiver();
        let mut flow = rx_flow(1, 0, PacketTime::N3, 2, 16);
        flow.map = vec![
            RxMap {
                position: 0,
                sink: sink(10),
            },
            RxMap {
                position: 0,
                sink: sink(11),
            },
        ];
        rx.commit(&flow, MediaTime(0)).unwrap();
        let t0 = BASE;
        rx.receive(
            &datagram(1, 0, Path::A, t0, PacketTime::N3, 2),
            &arrival(at(t0 + 3, 0), Path::A),
        );

        let value = crate::test_pattern(0, MediaTime(t0 + 2));
        assert_eq!(presented(&rx, t0 + 2 + 16), [(10, value), (11, value)]);
        assert_eq!(
            presented(&rx, t0 + 3 + 16),
            [(10, Sample::ZERO), (11, Sample::ZERO)]
        );
    }

    /// [WIRE-25] to [WIRE-27]: a layout change at T. Old timestamps use the
    /// old map until the presentation passes T + L, new ones the new map.
    #[test]
    fn layout_change_at_commit_time() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let t = BASE + 240;
        let mut new = rx_flow(1, 1, PacketTime::N12, 2, 16);
        new.map = vec![RxMap {
            position: 1,
            sink: sink(7),
        }];
        rx.commit(&new, MediaTime(t)).unwrap();

        let old = datagram(1, 0, Path::A, t - 3, PacketTime::N3, 1);
        assert_eq!(
            rx.receive(&old, &arrival(at(t, 0), Path::A)),
            Disposition::Accepted
        );
        let stale = datagram(1, 0, Path::A, t, PacketTime::N3, 1);
        assert_eq!(
            rx.receive(&stale, &arrival(at(t, 0), Path::A)),
            Disposition::WrongGeneration
        );
        let fresh = datagram(1, 1, Path::A, t, PacketTime::N12, 2);
        assert_eq!(
            rx.receive(&fresh, &arrival(at(t, 0), Path::A)),
            Disposition::Accepted
        );

        assert_eq!(
            presented(&rx, t - 1 + 16),
            [(0, crate::test_pattern(0, MediaTime(t - 1)))]
        );
        assert_eq!(
            presented(&rx, t + 16),
            [(7, crate::test_pattern(1, MediaTime(t)))]
        );

        // The old map stays past T + L until its last slot has its lost
        // decision at instant(T − N + 2L), then goes.
        rx.advance(at(t + 29, 0));
        // The release waits for that decision, so it is the next deadline.
        assert_eq!(rx.next_deadline(), Some(at(t + 29, 1)));
        assert_eq!(
            rx.receive(&old, &arrival(at(t + 29, 0), Path::A)),
            Disposition::Late
        );
        rx.advance(at(t + 29, 1));
        assert_eq!(
            rx.receive(&old, &arrival(at(t + 29, 1), Path::A)),
            Disposition::UnknownFlow
        );
    }

    /// [TIME-41]: a longer latency inserts zeros (no flow sample is
    /// presented); a shorter one drops the first `L_old − L_new` samples.
    #[test]
    fn latency_change_never_goes_back() {
        let t = BASE + 240;
        let feed = |rx: &mut Receiver, generation: u16, from: u64, to: u64| {
            for t0 in (from..to).step_by(3) {
                rx.receive(
                    &datagram(1, generation, Path::A, t0, PacketTime::N3, 1),
                    &arrival(at(t0 + 3, 0), Path::A),
                );
            }
        };
        let value = |time: u64| [(0, crate::test_pattern(0, MediaTime(time)))];

        let mut longer = receiver();
        longer
            .commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        longer
            .commit(&rx_flow(1, 0, PacketTime::N3, 1, 24), MediaTime(t))
            .unwrap();
        feed(&mut longer, 0, t - 12, t + 12);
        assert_eq!(presented(&longer, t + 15), value(t - 1));
        assert!((t + 16..t + 24).all(|p| presented(&longer, p).is_empty()));
        assert_eq!(presented(&longer, t + 24), value(t));

        let mut shorter = receiver();
        shorter
            .commit(&rx_flow(1, 0, PacketTime::N3, 1, 24), MediaTime(0))
            .unwrap();
        shorter
            .commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(t))
            .unwrap();
        feed(&mut shorter, 0, t - 12, t + 12);
        assert_eq!(presented(&shorter, t + 23), value(t - 1));
        assert_eq!(presented(&shorter, t + 24), value(t + 8));
    }

    /// [WIRE-27]: a commit moves sink 0 from flow 1 (L = 24) to flow 2
    /// (L = 16). From T + 16 to T + 23 both maps target the sink; the map
    /// with the earlier activation (flow 1) presents, and the sink gets one
    /// sample per presentation time. The allocating path and the prepared
    /// path ([`PreparedRx::after`]) agree.
    #[test]
    fn moved_sink_presents_once() {
        let t = BASE + 240;
        let (old, new) = (
            rx_flow(1, 0, PacketTime::N3, 1, 24),
            rx_flow(2, 0, PacketTime::N3, 1, 16),
        );
        let mut allocating = receiver();
        allocating.commit(&old, MediaTime(0)).unwrap();
        allocating.remove(flow_id(1), MediaTime(t)).unwrap();
        allocating.commit(&new, MediaTime(t)).unwrap();
        let mut prepared =
            Receiver::with_capacity(RATE, InternalTime::Hardware(Duration::ZERO), 1_000, 2);
        let prepare = |flow: &FlowRx, at: u64| PreparedRx::new(flow, MediaTime(at), 1_000).unwrap();
        prepared.install(prepare(&old, 0), &mut drop).unwrap();
        prepared
            .remove_retiring(flow_id(1), MediaTime(t), &mut drop)
            .unwrap();
        prepared
            .install(prepare(&new, t).after([&old]), &mut drop)
            .unwrap();
        for rx in [&mut allocating, &mut prepared] {
            for (flow, from) in [(1, t - 24), (2, t)] {
                for t0 in (from..from + 24).step_by(3) {
                    rx.receive(
                        &datagram(flow, 0, Path::A, t0, PacketTime::N3, 1),
                        &arrival(at(t0 + 3, 0), Path::A),
                    );
                }
            }
            let value = |time: u64| [(0, crate::test_pattern(0, MediaTime(time)))];
            assert_eq!(presented(rx, t + 15), value(t - 9));
            assert_eq!(presented(rx, t + 16), value(t - 8));
            assert_eq!(presented(rx, t + 23), value(t - 1));
            assert_eq!(presented(rx, t + 24), value(t + 8));
        }
    }

    /// [TIME-46] and [TIME-47]: a slot is lost when no copy arrived by L
    /// samples after its presentation time. A late copy before that makes
    /// the slot late only; one after it is late and the slot lost.
    #[test]
    fn lost_slots_and_late_copies() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let send = |rx: &mut Receiver, t0: u64, time: PtpTimestamp| {
            rx.receive(
                &datagram(1, 0, Path::A, t0, PacketTime::N3, 1),
                &arrival(time, Path::A),
            )
        };
        let t0 = BASE;
        assert_eq!(send(&mut rx, t0, at(t0 + 3, 0)), Disposition::Accepted);
        assert_eq!(send(&mut rx, t0 + 3, at(t0 + 6, 0)), Disposition::Accepted);
        // Slot t0 + 6 never arrives.
        assert_eq!(send(&mut rx, t0 + 9, at(t0 + 12, 0)), Disposition::Accepted);
        // Slot t0 + 12: late, but by instant(t + 2L).
        assert_eq!(
            send(&mut rx, t0 + 12, at(t0 + 12 + 32, 0)),
            Disposition::Late
        );
        // Slot t0 + 15: late, after instant(t + 2L).
        assert_eq!(
            send(&mut rx, t0 + 15, at(t0 + 15 + 32, 1)),
            Disposition::Late
        );

        let lost = |rx: &Receiver| rx.flow(flow_id(1)).unwrap().counters().lost;
        rx.advance(at(t0 + 6 + 32, 0));
        assert_eq!(lost(&rx), 0);
        assert_eq!(rx.next_deadline(), Some(at(t0 + 6 + 32, 1)));
        rx.advance(at(t0 + 6 + 32, 1));
        assert_eq!(lost(&rx), 1);
        // Slots t0 + 18 on have not arrived yet, so they wait for t + 2L.
        rx.advance(at(t0 + 18 + 32, 0));
        assert_eq!(lost(&rx), 2);
        let counters = rx.flow(flow_id(1)).unwrap().counters();
        assert_eq!((counters.received, counters.late), (3, 2));
    }

    /// [`Receiver::judge`] decides, counts and moves time on exactly as
    /// [`Receiver::receive`] (drop rules, A/B merge, margins, lost
    /// decisions, map releases across a commit) and stores no sample: the
    /// same entries present, every sample missing.
    #[test]
    fn judge_decides_as_receive_without_storing() {
        let t = BASE + 240;
        let mut new = rx_flow(1, 1, PacketTime::N12, 2, 16);
        new.map = vec![RxMap {
            position: 1,
            sink: sink(7),
        }];
        let [mut stored, mut judged] = [receiver(), receiver()];
        for rx in [&mut stored, &mut judged] {
            rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
                .unwrap();
            rx.commit(&new, MediaTime(t)).unwrap();
        }
        let old = |path, t0| datagram(1, 0, path, t0, PacketTime::N3, 1);
        let script = [
            (old(Path::A, t - 24), at(t - 21, 0)),
            (old(Path::B, t - 24), at(t - 20, 0)),
            (old(Path::A, t - 21), at(t - 30, 0)),
            (old(Path::A, t - 20), at(t - 17, 0)),
            (
                datagram(1, 1, Path::A, t - 18, PacketTime::N3, 1),
                at(t - 15, 0),
            ),
            (
                datagram(9, 0, Path::A, t - 18, PacketTime::N3, 1),
                at(t - 15, 0),
            ),
            (old(Path::B, t - 18), at(t - 15, 0)),
            // Slot t − 15 never comes.
            (old(Path::A, t - 12), at(t - 12 + 32, 0)),
            (old(Path::A, t - 9), at(t - 9 + 32, 1)),
            (old(Path::A, t - 6), at(t - 3, 0)),
            (old(Path::A, t - 3), at(t, 0)),
            (datagram(1, 1, Path::A, t, PacketTime::N12, 2), at(t, 0)),
            (
                datagram(1, 1, Path::A, t + 12, PacketTime::N12, 2),
                at(t + 12, 0),
            ),
        ];
        let mut dispositions = Vec::new();
        for (bytes, time) in &script {
            let arrival = arrival(*time, Path::A);
            let disposition = stored.receive(bytes, &arrival);
            assert_eq!(judged.judge(bytes, &arrival), disposition);
            dispositions.push(disposition);
        }
        for expected in [
            Disposition::Accepted,
            Disposition::Duplicate,
            Disposition::Invalid(Invalid::Early),
            Disposition::Invalid(Invalid::Misaligned),
            Disposition::WrongGeneration,
            Disposition::UnknownFlow,
            Disposition::Late,
        ] {
            assert!(dispositions.contains(&expected), "{expected:?}");
        }

        let mut audible = false;
        for presentation in t - 24 + 16..t + 24 + 16 {
            let samples = presented(&stored, presentation);
            let missing = presented(&judged, presentation);
            assert_eq!(
                missing,
                samples
                    .iter()
                    .map(|&(channel, _)| (channel, Sample::ZERO))
                    .collect::<Vec<_>>()
            );
            audible |= samples.iter().any(|&(_, sample)| sample != Sample::ZERO);
        }
        assert!(audible, "the stored receiver presents samples");

        let flow = |rx: &Receiver| {
            let flow = rx.flow(flow_id(1)).unwrap();
            (flow.counters(), flow.min_margin())
        };
        for time in (t..t + 160).step_by(7) {
            let mut released = [0, 0];
            stored.advance_retiring(at(time, 0), &mut |_| released[0] += 1);
            judged.advance_retiring(at(time, 0), &mut |_| released[1] += 1);
            assert_eq!(released[0], released[1], "releases at {time}");
            assert_eq!(stored.counters(), judged.counters());
            assert_eq!(flow(&stored), flow(&judged), "flow at {time}");
            assert_eq!(stored.next_deadline(), judged.next_deadline());
        }
        let (counters, _) = flow(&stored);
        assert!(counters.lost > 0 && counters.late == 2 && counters.duplicate == 1);
    }

    /// [WIRE-26]: a commit that comes after the lost decisions passed T
    /// moves the lost count onto the new packet time.
    #[test]
    fn late_commit_moves_lost_counting_to_the_new_grid() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let t = BASE;
        rx.receive(
            &datagram(1, 0, Path::A, t, PacketTime::N3, 1),
            &arrival(at(t + 3, 0), Path::A),
        );
        rx.advance(at(t + 3 + 32, 1));
        assert_eq!(rx.flow(flow_id(1)).unwrap().counters().lost, 1);

        rx.commit(&rx_flow(1, 1, PacketTime::N12, 1, 16), MediaTime(t))
            .unwrap();
        for t0 in [t + 12, t + 24] {
            let packet = datagram(1, 1, Path::A, t0, PacketTime::N12, 1);
            assert_eq!(
                rx.receive(&packet, &arrival(at(t0 + 12, 0), Path::A)),
                Disposition::Accepted
            );
        }
        rx.advance(at(t + 24 + 32, 1));
        assert_eq!(rx.flow(flow_id(1)).unwrap().counters().lost, 1);
    }

    /// [TIME-36]: a clock step discards the buffer, and lost counting
    /// waits for the next accepted packet.
    #[test]
    fn clock_step_discards_the_buffer() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let t0 = BASE;
        rx.receive(
            &datagram(1, 0, Path::A, t0, PacketTime::N3, 1),
            &arrival(at(t0 + 3, 0), Path::A),
        );
        rx.clock_step();
        assert_eq!(presented(&rx, t0 + 16), [(0, Sample::ZERO)]);
        rx.advance(at(t0 + 10_000, 0));
        assert_eq!(rx.flow(flow_id(1)).unwrap().counters().lost, 0);
    }

    /// [PROF-15]: the host-class deadline is the start of the cycle that
    /// hands off the first sample, instant(t0 + L − (L mod B)).
    #[test]
    fn host_class_deadline() {
        let host = InternalTime::Host {
            cycle: PacketTime::N12,
        };
        let deadline = host.deadline(MediaTime(BASE), 20, RATE).unwrap();
        assert_eq!(deadline, at(BASE + 12, 0));
        let hardware = InternalTime::Hardware(Duration::from_nanos(500));
        assert_eq!(
            hardware.deadline(MediaTime(BASE), 20, RATE).unwrap(),
            at(BASE + 20, -500)
        );

        let mut rx = Receiver::new(RATE, host, 1_000);
        rx.commit(&rx_flow(1, 0, PacketTime::N12, 1, 20), MediaTime(0))
            .unwrap();
        let packet = datagram(1, 0, Path::A, BASE, PacketTime::N12, 1);
        assert_eq!(
            rx.receive(&packet, &arrival(at(BASE + 12, 1), Path::A)),
            Disposition::Late
        );
        assert_eq!(
            rx.receive(&packet, &arrival(at(BASE + 12, 0), Path::A)),
            Disposition::Accepted
        );
    }

    /// [TIME-44]: the margin is in µs, rounded down.
    #[test]
    fn arrival_margin_rounds_down() {
        let deadline = at(BASE, 0);
        for (offset_ns, margin) in [
            (-1_000, 1),
            (-999, 0),
            (0, 0),
            (1, -1),
            (1_000, -1),
            (1_001, -2),
        ] {
            assert_eq!(
                arrival_margin(deadline, at(BASE, offset_ns)),
                margin,
                "{offset_ns}"
            );
        }
    }

    /// [ROUTE-53] and [TIME-47]: a removed flow takes no packets from T,
    /// presents what came before, and goes once that is presented.
    #[test]
    fn removal_at_commit_time() {
        let mut rx = receiver();
        rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(0))
            .unwrap();
        let t = BASE + 24;
        rx.receive(
            &datagram(1, 0, Path::A, t - 3, PacketTime::N3, 1),
            &arrival(at(t, 0), Path::A),
        );
        rx.remove(flow_id(1), MediaTime(t)).unwrap();
        let after = datagram(1, 0, Path::A, t, PacketTime::N3, 1);
        assert_eq!(
            rx.receive(&after, &arrival(at(t, 0), Path::A)),
            Disposition::UnknownFlow
        );
        assert_eq!(
            presented(&rx, t - 1 + 16),
            [(0, crate::test_pattern(0, MediaTime(t - 1)))]
        );
        assert!(presented(&rx, t + 16).is_empty());

        rx.advance(at(t + 32, 1));
        assert!(rx.flow(flow_id(1)).is_none());
        assert_eq!(
            rx.remove(flow_id(1), MediaTime(t)),
            Err(FlowError::UnknownFlow(flow_id(1)))
        );
    }

    /// [TIME-45], [PROF-05], [ROUTE-52]: a latency the receiver cannot
    /// buffer is rejected with LIMIT; commit times are multiples of 24.
    #[test]
    fn stage_checks() {
        let rx = Receiver::new(RATE, InternalTime::Hardware(Duration::ZERO), 54);
        assert_eq!(rx.check(&rx_flow(1, 0, PacketTime::N3, 1, 48)), Ok(()));
        let error = rx.check(&rx_flow(1, 0, PacketTime::N3, 1, 49)).unwrap_err();
        assert_eq!(
            error,
            FlowError::Buffer {
                required: 55,
                available: 54
            }
        );
        assert_eq!(error.error_code(), ErrorCode::Limit);

        // A put that replaces a committed RX half needs max(L) + 2 × max(N)
        // of both layouts: 48 + 2 × 24 here, although each fits alone.
        let mut rx = rx;
        rx.commit(&rx_flow(1, 0, PacketTime::N24, 1, 6), MediaTime(0))
            .unwrap();
        let replacement = rx_flow(1, 1, PacketTime::N3, 1, 48);
        assert_eq!(
            rx.check(&replacement),
            Err(FlowError::Buffer {
                required: 96,
                available: 54
            })
        );
        assert_eq!(rx.check(&rx_flow(2, 0, PacketTime::N3, 1, 48)), Ok(()));

        assert_eq!(
            rx.commit(&rx_flow(1, 0, PacketTime::N3, 1, 16), MediaTime(12)),
            Err(FlowError::Misaligned(MediaTime(12)))
        );
    }

    /// [PROF-36]: the two-phase path. A receiver made with room for one
    /// flow takes prepared halves without growing, hands back every object
    /// that it stops using (the unused memory of a change, the released
    /// map, the finished flow), and refuses a new flow when it is full.
    #[test]
    fn prepared_halves_install_without_allocation() {
        use crate::retired::Kind;

        let mut rx =
            Receiver::with_capacity(RATE, InternalTime::Hardware(Duration::ZERO), 1_000, 1);
        let retired = core::cell::RefCell::new(Vec::new());
        let mut retire = |item: Retired| retired.borrow_mut().push(item.0);
        let prepare = |flow: &FlowRx, at: u64| PreparedRx::new(flow, MediaTime(at), 1_000).unwrap();

        rx.install(
            prepare(&rx_flow(1, 0, PacketTime::N3, 1, 16), 0),
            &mut retire,
        )
        .unwrap();
        let t = BASE + 240;
        let mut new = rx_flow(1, 1, PacketTime::N12, 2, 16);
        new.map = vec![RxMap {
            position: 1,
            sink: sink(7),
        }];
        rx.install(prepare(&new, t), &mut retire).unwrap();
        assert!(matches!(retired.borrow().as_slice(), [Kind::RxBuffers(_)]));

        // The same map selection as the allocating path
        // (`layout_change_at_commit_time`).
        let old = datagram(1, 0, Path::A, t - 3, PacketTime::N3, 1);
        let fresh = datagram(1, 1, Path::A, t, PacketTime::N12, 2);
        for bytes in [&old, &fresh] {
            assert_eq!(
                rx.receive(bytes, &arrival(at(t, 0), Path::A)),
                Disposition::Accepted
            );
        }
        assert_eq!(
            presented(&rx, t - 1 + 16),
            [(0, crate::test_pattern(0, MediaTime(t - 1)))]
        );
        assert_eq!(
            presented(&rx, t + 16),
            [(7, crate::test_pattern(1, MediaTime(t)))]
        );
        rx.advance_retiring(at(t + 29, 1), &mut retire);
        assert!(matches!(retired.borrow().as_slice(), [_, Kind::Map(_)]));

        // Full: a second flow goes back to the caller's thread.
        let other = rx_flow(2, 0, PacketTime::N3, 1, 16);
        assert_eq!(
            rx.install(prepare(&other, t), &mut retire),
            Err(ReceiverFull)
        );
        assert!(matches!(
            retired.borrow().as_slice(),
            [_, _, Kind::RxPrepared(_)]
        ));

        // The removed flow goes once it is presented and counted; then
        // there is room again.
        let end = t + 240;
        rx.remove_retiring(flow_id(1), MediaTime(end), &mut retire)
            .unwrap();
        rx.advance_retiring(at(end + 32, 1), &mut retire);
        assert!(matches!(
            retired.borrow().as_slice(),
            [_, _, _, Kind::RxFlow(_)]
        ));
        assert_eq!(rx.install(prepare(&other, t), &mut retire), Ok(()));
    }
}
