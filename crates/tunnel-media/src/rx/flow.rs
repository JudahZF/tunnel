//! One RX flow: held maps, receive ring, slot records and counters.

use alloc::vec::Vec;

use tunnel_types::constants::{BYTES_PER_SAMPLE, COMMIT_ALIGNMENT, MEDIA_HEADER_LEN};
use tunnel_types::{
    ChannelRef, Dscp, FlowId, FlowRx, GroupId, MediaTime, PacketTime, Path, ProtectRef,
    PtpTimestamp, RxMore, RxStats,
};

use super::ring::SampleRing;
use super::slots::SlotTracker;
use super::{Arrival, Disposition, Invalid, Timing, arrival_margin};
use crate::header::MediaHeader;
use crate::retired::{Kind, Retired};
use crate::sample::Sample;

/// The maps that a flow made from prepared buffers can hold at one time.
/// A map is held from its commit until its presentation is over, so more
/// than two are held only when commits come milliseconds apart.
const HELD_MAPS: usize = 4;

/// A committed RX map and the media times where it applies.
#[derive(Debug)]
pub(crate) struct HeldMap {
    /// The commit time T: the map applies to flow samples from here to the
    /// next map's activation ([WIRE-25], [WIRE-26]).
    activation: u64,
    /// The first presentation time of this map. Later than T + L when the
    /// previous map presents past it ([TIME-41]).
    presentation_start: u64,
    flow: FlowRx,
    /// For each map entry, the first presentation time at which it
    /// presents: until then the sink's previous holder, a flow with a larger
    /// declared latency, still presents to it ([WIRE-27]). Empty when no
    /// entry waits, which is the usual case.
    held_until: Vec<u64>,
}

impl HeldMap {
    /// The map of `flow` from commit time `at`. Allocates.
    pub(super) fn new(flow: &FlowRx, at: u64) -> Self {
        Self {
            activation: at,
            // Set when the map is put into a flow.
            presentation_start: at,
            flow: flow.clone(),
            held_until: Vec::new(),
        }
    }

    /// Makes each entry wait for the previous holder of its sink.
    /// `holder` gives the declared latency of the other flow whose map
    /// presented the sink for flow samples before the commit time. That
    /// map presents up to T + its L − 1, so an entry with a smaller L waits
    /// until T + that L ([WIRE-27]). Runs off the real-time path, so that
    /// presentation needs no search. Allocates.
    pub(super) fn wait_for(&mut self, holder: impl Fn(&ChannelRef) -> Option<u32>) {
        let latency = self.flow.declared_latency;
        let until: Vec<u64> = self
            .flow
            .map
            .iter()
            .map(|entry| {
                holder(&entry.sink)
                    .filter(|&previous| previous > latency)
                    .map_or(0, |previous| self.activation + u64::from(previous))
            })
            .collect();
        self.held_until = if until.iter().any(|&time| time > 0) {
            until
        } else {
            Vec::new()
        };
    }

    /// The flow ID of the map.
    pub(super) const fn id(&self) -> FlowId {
        self.flow.id
    }

    /// The RX half of the map.
    pub(super) const fn flow(&self) -> &FlowRx {
        &self.flow
    }

    /// The commit time T of the map.
    pub(super) const fn activation(&self) -> u64 {
        self.activation
    }

    fn latency(&self) -> u64 {
        u64::from(self.flow.declared_latency)
    }

    fn packet_samples(&self) -> u64 {
        u64::from(self.flow.packet_time.samples())
    }
}

/// The held map that the receiver selects for a flow sample time: the map
/// that judged a datagram with that timestamp ([WIRE-25], [WIRE-26]).
///
/// Flow sample t of an accepted packet presents at t + L, but not before
/// [`Self::presentation_start`] ([TIME-41]), and map entry i not before
/// [`Self::entry_start`] ([WIRE-27]). The receiver's presentation follows
/// the same rules.
#[derive(Clone, Copy, Debug)]
pub struct SelectedMap<'a> {
    map: &'a HeldMap,
}

impl<'a> SelectedMap<'a> {
    /// T: the commit time from which the map applies to flow samples.
    pub const fn activation(&self) -> MediaTime {
        MediaTime(self.map.activation)
    }

    /// The RX half committed at T: generation, packet time, channel count,
    /// declared latency L and the map entries.
    pub const fn flow(&self) -> &'a FlowRx {
        &self.map.flow
    }

    /// The first presentation time of the map: T + L, or later after a
    /// latency change ([TIME-41]).
    pub const fn presentation_start(&self) -> MediaTime {
        MediaTime(self.map.presentation_start)
    }

    /// The first presentation time at which entry `index` of
    /// `flow().map` presents: the map's presentation start, or later while
    /// the sink's previous holder, a flow with a larger L, still presents
    /// to it ([WIRE-27]).
    pub fn entry_start(&self, index: usize) -> MediaTime {
        let held = self.map.held_until.get(index).copied().unwrap_or(0);
        MediaTime(self.map.presentation_start.max(held))
    }
}

/// The samples that one flow presents at one presentation time: a held
/// map and the flow sample time.
#[derive(Clone, Copy, Debug)]
pub(super) struct Presenting<'a> {
    map: &'a HeldMap,
    time: u64,
}

impl Presenting<'_> {
    /// The flow sample time.
    pub(super) const fn time(&self) -> u64 {
        self.time
    }

    /// The RX half of the presenting map.
    pub(super) const fn flow(&self) -> &FlowRx {
        &self.map.flow
    }
}

/// Consecutive samples of one active RX map entry in a presentation block.
///
/// Decodes signed 24-bit samples lazily. The iterator is exact-size and fused.
/// Frames are borrowed for the callback. Missing frames or positions yield
/// zero. Frames where the map entry must wait are not part of the iterator.
#[derive(Debug)]
pub struct BlockSamples<'a> {
    frames: BlockFrames<'a>,
    position: usize,
}

const PREPARED_FRAME_WORDS: usize = PacketTime::N3.max_channels() as usize;
type PreparedFrame = [[u8; BYTES_PER_SAMPLE]; PREPARED_FRAME_WORDS];
const EMPTY_PREPARED_FRAME: PreparedFrame = [[0; BYTES_PER_SAMPLE]; PREPARED_FRAME_WORDS];

#[derive(Debug)]
enum BlockFrames<'a> {
    Checked(core::slice::Iter<'a, Option<&'a [[u8; BYTES_PER_SAMPLE]]>>),
    Filled(core::slice::Iter<'a, &'a PreparedFrame>),
    Zero { remaining: usize },
}

impl BlockSamples<'_> {
    /// Copies the remaining samples as signed 24-bit i32 values, consuming
    /// the iterator. Writes the smaller of its length and `out.len()` and
    /// leaves any extra output unchanged.
    #[inline]
    pub fn copy_to_i32(self, out: &mut [i32]) {
        let count = self.len().min(out.len());
        let out = &mut out[..count];
        let position = self.position;
        match self.frames {
            BlockFrames::Checked(frames) => {
                for (frame, target) in frames.as_slice()[..count].iter().zip(out) {
                    *target = frame
                        .and_then(|words| words.get(position))
                        .map_or(0, |word| Sample::from_be_bytes(*word).get());
                }
            }
            BlockFrames::Filled(frames) => {
                if position < PREPARED_FRAME_WORDS - 1 {
                    let offset = position * BYTES_PER_SAMPLE;
                    let mut groups = frames.as_slice()[..count].chunks_exact(4);
                    let mut targets = out.chunks_exact_mut(4);
                    for (frames, targets) in groups.by_ref().zip(targets.by_ref()) {
                        for (frame, target) in frames.iter().zip(targets) {
                            let bytes = &frame.as_flattened()[offset..offset + 4];
                            let word = [bytes[0], bytes[1], bytes[2], bytes[3]];
                            // The neighboring byte is discarded by the signed shift.
                            *target = i32::from_be_bytes(word) >> 8;
                        }
                    }
                    for (frame, target) in groups.remainder().iter().zip(targets.into_remainder()) {
                        let bytes = &frame.as_flattened()[offset..offset + 4];
                        let word = [bytes[0], bytes[1], bytes[2], bytes[3]];
                        *target = i32::from_be_bytes(word) >> 8;
                    }
                } else {
                    for (frame, target) in frames.as_slice()[..count].iter().zip(out) {
                        *target = Sample::from_be_bytes(frame[position]).get();
                    }
                }
            }
            BlockFrames::Zero { .. } => out.fill(0),
        }
    }
}

impl Iterator for BlockSamples<'_> {
    type Item = Sample;

    #[inline]
    fn next(&mut self) -> Option<Sample> {
        match &mut self.frames {
            BlockFrames::Checked(frames) => frames.next().map(|frame| {
                frame
                    .and_then(|words| words.get(self.position))
                    .map_or(Sample::ZERO, |word| Sample::from_be_bytes(*word))
            }),
            BlockFrames::Filled(frames) => frames
                .next()
                .map(|frame| Sample::from_be_bytes(frame[self.position])),
            BlockFrames::Zero { remaining } => {
                *remaining = remaining.checked_sub(1)?;
                Some(Sample::ZERO)
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match &self.frames {
            BlockFrames::Checked(frames) => frames.size_hint(),
            BlockFrames::Filled(frames) => frames.size_hint(),
            BlockFrames::Zero { remaining } => (*remaining, Some(*remaining)),
        }
    }
}

impl ExactSizeIterator for BlockSamples<'_> {}
impl core::iter::FusedIterator for BlockSamples<'_> {}

/// The memory of one RX flow, allocated off the real-time path at the
/// largest size that the flow can need, so that no later commit grows it.
#[derive(Debug, Default)]
pub(crate) struct RxBuffers {
    maps: Vec<HeldMap>,
    ring: SampleRing,
    slots: SlotTracker,
}

impl RxBuffers {
    /// Buffers for any layout that fits `limit` samples per channel: room
    /// for [`HELD_MAPS`] maps, a ring of at least `limit` frames, rounded
    /// up to a power of two, of the most channels that the frame rule
    /// allows, and slot records for the largest lost-decision span.
    /// Allocates and zeroes all of it. The logical buffer limit is unchanged.
    pub(super) fn full(limit: u32) -> Self {
        let limit = u64::from(limit);
        let mut ring = SampleRing::default();
        ring.reserve(
            usize::try_from(limit).unwrap_or(usize::MAX),
            PacketTime::N3.max_channels(),
        );
        let mut slots = SlotTracker::default();
        // L + 2 × N ≤ limit, so 2 × L + 2 × N ≤ 2 × limit.
        slots.reserve(2 * limit + 2 * COMMIT_ALIGNMENT);
        Self {
            maps: Vec::with_capacity(HELD_MAPS),
            ring,
            slots,
        }
    }
}

/// The per-flow counters of [WIRE-29] and [AB-11], cumulative since the RX
/// half was set up. A put that replaces the RX half keeps them
/// ([ROUTE-62]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FlowCounters {
    /// Slots accepted ([AB-09] row 3).
    pub received: u64,
    /// Copies after their deadline, on either path ([TIME-46]).
    pub late: u64,
    /// Slots with no copy by L samples after their presentation time
    /// ([TIME-47]).
    pub lost: u64,
    /// Copies in time for a slot that was already accepted ([AB-09] row 2).
    pub duplicate: u64,
    /// Copies that passed drop rule steps 1 to 8 on the path A interface
    /// ([AB-11]).
    pub copies_a: u64,
    /// Copies that passed drop rule steps 1 to 8 on the path B interface
    /// ([AB-11]).
    pub copies_b: u64,
}

/// The receive state of one RX flow ([WIRE-25] to [WIRE-29], [AB-09],
/// [TIME-40] to [TIME-48]).
///
/// A [`crate::Receiver`] owns its flows. Read them for telemetry with
/// [`crate::Receiver::flow`] and [`crate::Receiver::flows_mut`].
#[derive(Debug)]
pub struct RxFlow {
    id: FlowId,
    /// Held maps, in activation order. They cover the flow from the first
    /// activation to `end` with no gap.
    maps: Vec<HeldMap>,
    /// The removal time: no map applies at or after it.
    end: Option<u64>,
    ring: SampleRing,
    slots: SlotTracker,
    counters: FlowCounters,
    /// The minimum arrival margin since the last report ([TIME-44]).
    margin_us: Option<i32>,
    /// The DSCP of the last accepted packet (08 PF-6).
    dscp: Option<Dscp>,
}

impl RxFlow {
    /// Sets up a flow with its first map. The caller has checked the
    /// layout and the commit time. The ring holds at most `limit` samples
    /// per channel. Allocates.
    pub(super) fn new(map: HeldMap, limit: u32) -> Self {
        let mut this = Self::with_buffers(map.id(), RxBuffers::default());
        this.commit(map, limit);
        this
    }

    /// An empty flow on `buffers`. It has no map until [`Self::install`].
    pub(super) fn with_buffers(id: FlowId, buffers: RxBuffers) -> Self {
        Self {
            id,
            maps: buffers.maps,
            end: None,
            ring: buffers.ring,
            slots: buffers.slots,
            counters: FlowCounters::default(),
            margin_us: None,
            dscp: None,
        }
    }

    /// Returns the flow ID.
    pub const fn id(&self) -> FlowId {
        self.id
    }

    /// Returns the counters.
    pub const fn counters(&self) -> FlowCounters {
        self.counters
    }

    /// Returns the minimum arrival margin in µs since the last report, or
    /// `None` if no copy passed drop rule steps 1 to 8 ([TIME-44]).
    pub const fn min_margin(&self) -> Option<i32> {
        self.margin_us
    }

    /// Returns the Status entry of the flow and starts a new margin
    /// interval. Implements the `rx-stats` fields of [ROUTE-62], with
    /// `rx-more` from [AB-11] and 08 PF-6.
    pub fn report(&mut self) -> RxStats {
        RxStats {
            flow: self.id,
            received: self.counters.received,
            late: self.counters.late,
            lost: self.counters.lost,
            duplicate: self.counters.duplicate,
            margin_us: self.margin_us.take(),
            more: Some(RxMore {
                copies_a: Some(self.counters.copies_a),
                copies_b: Some(self.counters.copies_b),
                dscp: self.dscp,
            }),
        }
    }

    /// Returns the RX half of the committed table: the last held map, or
    /// `None` when the flow is removed.
    pub(super) fn committed(&self) -> Option<&FlowRx> {
        self.maps
            .last()
            .filter(|_| self.end.is_none())
            .map(|map| &map.flow)
    }

    /// Returns the protected group and role of the map that applies to flow
    /// sample `time` (03 AB-23).
    pub(super) fn protect_at(&self, time: u64) -> Option<ProtectRef> {
        self.maps.get(self.map_index(time)?)?.flow.protect
    }

    /// Returns true when a held map of the flow belongs to protected group
    /// `id`.
    pub(super) fn has_group(&self, id: GroupId) -> bool {
        self.maps
            .iter()
            .any(|map| map.flow.protect.is_some_and(|p| p.group() == id))
    }

    /// Returns true when slot `time` has an accepted copy ([AB-09]).
    pub(super) fn accepted(&self, time: u64) -> bool {
        self.slots.is_accepted(time)
    }

    /// Adds a committed map, as [`Self::install`] does. Allocates room for
    /// the map, and the ring when it must grow.
    pub(super) fn commit(&mut self, map: HeldMap, limit: u32) {
        self.maps.reserve(1);
        self.install(map, limit, &mut drop);
    }

    /// The declared latency of the map that applies to flow sample `time`,
    /// when that map has an entry for `sink`.
    pub(super) fn latency_for(&self, time: u64, sink: &ChannelRef) -> Option<u32> {
        let map = self.maps.get(self.map_index(time)?)?;
        map.flow
            .map
            .iter()
            .any(|entry| entry.sink == *sink)
            .then_some(map.flow.declared_latency)
    }

    /// Adds a committed map. Maps that start at or after its activation
    /// are replaced, and a pending removal is cancelled. Implements
    /// [WIRE-25], [WIRE-26] and the presentation rule of [TIME-41].
    ///
    /// Replaced maps go to `retire`. When the flow holds as many maps as
    /// its memory has room for, the oldest goes too: its last samples are
    /// then not presented. The ring grows only when it is smaller than the
    /// held maps need. The requested frames stay within `limit`
    /// ([TIME-45]); storage rounds up to a power of two. The logical
    /// buffer limit is unchanged; a flow on [`RxBuffers::full`] never grows.
    pub(super) fn install<R: FnMut(Retired)>(
        &mut self,
        mut map: HeldMap,
        limit: u32,
        retire: &mut R,
    ) {
        let at = map.activation;
        self.retire_maps_from(at, retire);
        if self.maps.len() == self.maps.capacity() && !self.maps.is_empty() {
            retire(Retired(Kind::Map(self.maps.remove(0))));
        }
        // Presentation never goes back: the new map starts after the last
        // presentation time of the maps before it ([TIME-41]).
        let latency = map.latency();
        map.presentation_start = match self.maps.last() {
            Some(previous) => at
                .saturating_add(latency.max(previous.latency()))
                .max(previous.presentation_start),
            None => at.saturating_add(latency),
        };
        // After a late commit the lost cursor can be past `at` on the old
        // packet grid. Slots before it keep their decisions; the rest
        // follow the new packet time.
        if let Some(cursor) = self.slots.cursor
            && cursor > at
        {
            self.slots.cursor = Some(
                MediaTime(cursor)
                    .packet_ceil(map.flow.packet_time)
                    .map_or(u64::MAX, |m| m.0),
            );
        }
        self.maps.push(map);
        self.end = None;
        self.reserve(limit);
    }

    /// Ends the flow at `at`: no map applies at or after it ([ROUTE-53]).
    /// The maps that start there go to `retire`.
    pub(super) fn remove<R: FnMut(Retired)>(&mut self, at: u64, retire: &mut R) {
        self.retire_maps_from(at, retire);
        self.end = Some(at);
    }

    /// Moves every map that starts at or after `at` to `retire`.
    fn retire_maps_from<R: FnMut(Retired)>(&mut self, at: u64, retire: &mut R) {
        while self.maps.last().is_some_and(|map| map.activation >= at) {
            if let Some(map) = self.maps.pop() {
                retire(Retired(Kind::Map(map)));
            }
        }
    }

    /// Requests L + 2 × N ring frames, capped at `limit` ([TIME-45]).
    /// Storage rounds up to a power of two; the logical buffer limit is
    /// unchanged. Grows the slot records to 2 × L + 2 × N samples, the span
    /// that waits for a lost decision ([TIME-47]). L and N are the largest
    /// of the held maps.
    fn reserve(&mut self, limit: u32) {
        let latency = self.maps.iter().map(HeldMap::latency).max().unwrap_or(0);
        let samples = self
            .maps
            .iter()
            .map(HeldMap::packet_samples)
            .max()
            .unwrap_or(0);
        let channels = self
            .maps
            .iter()
            .map(|m| m.flow.channel_count)
            .max()
            .unwrap_or(0);
        let frames = (latency + 2 * samples).min(u64::from(limit));
        self.ring
            .reserve(usize::try_from(frames).unwrap_or(usize::MAX), channels);
        // The extra 48 samples (two of the longest host cycles) cover an
        // `advance` that comes one cycle late.
        self.slots
            .reserve(2 * latency + 2 * samples + 2 * COMMIT_ALIGNMENT);
    }

    /// Returns the index of the map that applies to flow sample `time`: the
    /// held map with the latest activation at or before it (01 section
    /// 7.1).
    fn map_index(&self, time: u64) -> Option<usize> {
        if self.end.is_some_and(|end| time >= end) {
            return None;
        }
        self.maps.iter().rposition(|map| map.activation <= time)
    }

    /// Returns the held map that applies to flow sample `time`.
    pub(super) fn selected(&self, time: u64) -> Option<SelectedMap<'_>> {
        let map = self.maps.get(self.map_index(time)?)?;
        Some(SelectedMap { map })
    }

    /// Returns where the samples of map `index` end.
    fn segment_end(&self, index: usize) -> Option<u64> {
        self.maps
            .get(index + 1)
            .map(|map| map.activation)
            .or(self.end)
    }

    /// Applies drop rule steps 4 to 10 to a datagram whose header decoded
    /// ([WIRE-28], [AB-09], [TIME-44] to [TIME-46]). With `store`, an
    /// accepted packet's samples go into the ring.
    pub(super) fn receive(
        &mut self,
        header: &MediaHeader,
        datagram: &[u8],
        arrival: &Arrival,
        timing: Timing,
        store: bool,
    ) -> Disposition {
        let timestamp = header.timestamp;
        // Step 4: a map applies to the timestamp.
        let Some(map) = self
            .map_index(timestamp.0)
            .and_then(|index| self.maps.get(index))
        else {
            return Disposition::UnknownFlow;
        };
        let (packet_time, channels, latency) = (
            map.flow.packet_time,
            map.flow.channel_count,
            map.flow.declared_latency,
        );
        // Step 5.
        if header.generation != map.flow.generation {
            return Disposition::WrongGeneration;
        }
        // Step 6.
        if !timestamp.is_packet_aligned(packet_time) {
            return Disposition::Invalid(Invalid::Misaligned);
        }
        // Step 7.
        if datagram.len() != MEDIA_HEADER_LEN + packet_time.payload_len(channels) {
            return Disposition::Invalid(Invalid::Length);
        }
        // Step 8. A timestamp whose times do not fit the PTP or media time
        // range is early: no arrival can be at or after it.
        let samples = u64::from(packet_time.samples());
        let earliest = match timestamp.checked_sub(samples) {
            Some(time) => time.instant(timing.rate).ok(),
            None => Some(PtpTimestamp::default()),
        };
        let deadline = timing
            .internal
            .deadline(timestamp, latency, timing.rate)
            .ok();
        let (Some(earliest), Some(deadline), Some(_)) =
            (earliest, deadline, timestamp.checked_add(samples))
        else {
            return Disposition::Invalid(Invalid::Early);
        };
        if arrival.time < earliest {
            return Disposition::Invalid(Invalid::Early);
        }

        // The copy passed steps 1 to 8.
        let margin = arrival_margin(deadline, arrival.time);
        self.margin_us = Some(self.margin_us.map_or(margin, |min| min.min(margin)));
        match arrival.interface {
            Path::A => self.counters.copies_a += 1,
            Path::B => self.counters.copies_b += 1,
        }

        // Step 9.
        if arrival.time > deadline {
            self.counters.late += 1;
            let lost_after = timestamp
                .checked_add(2 * u64::from(latency))
                .and_then(|time| time.instant(timing.rate).ok());
            if lost_after.is_some_and(|time| arrival.time <= time)
                && let Some(record) = self.slots.entry(timestamp.0)
            {
                record.seen = true;
            }
            return Disposition::Late;
        }

        // Step 10. A slot older than the records cover has no record; the
        // copy is in time, so accept it.
        if let Some(record) = self.slots.entry(timestamp.0) {
            if record.accepted {
                self.counters.duplicate += 1;
                return Disposition::Duplicate;
            }
            record.accepted = true;
            record.seen = true;
        }
        let frame_len = BYTES_PER_SAMPLE * usize::from(channels);
        if store && let Some(payload) = datagram.get(MEDIA_HEADER_LEN..) {
            self.ring.write(timestamp.0, frame_len, payload);
        }
        self.counters.received += 1;
        if arrival.dscp.is_some() {
            self.dscp = arrival.dscp;
        }
        if self.slots.cursor.is_none() {
            self.slots.cursor = Some(timestamp.0);
        }
        Disposition::Accepted
    }

    /// Returns what the flow presents at `presentation`: flow sample
    /// `presentation − L` through the map that applies to it ([TIME-40]).
    /// `None` when no flow sample is presented at this time: before the
    /// flow starts, after it ends, and in the gap of a latency increase
    /// ([TIME-41]).
    pub(super) fn presenting(&self, presentation: u64) -> Option<Presenting<'_>> {
        let index = self
            .maps
            .iter()
            .rposition(|map| map.presentation_start <= presentation)?;
        let map = self.maps.get(index)?;
        let time = presentation.checked_sub(map.latency())?;
        let end = self.segment_end(index);
        (time >= map.activation && end.is_none_or(|end| time < end))
            .then_some(Presenting { map, time })
    }

    /// Hands off the samples of `presenting` at `presentation`, one call
    /// of `sink` per map entry, except entries whose sink the previous
    /// holder still presents ([WIRE-27]). A missing sample is zero
    /// ([TIME-48]).
    pub(super) fn present<F>(&self, presentation: u64, presenting: Presenting<'_>, sink: &mut F)
    where
        F: FnMut(&ChannelRef, Sample),
    {
        let held = &presenting.map.held_until;
        let frame = self.ring.frame(presenting.time);
        for (index, entry) in presenting.map.flow.map.iter().enumerate() {
            if held.get(index).is_none_or(|&until| presentation >= until) {
                let sample = frame
                    .and_then(|words| words.get(usize::from(entry.position)))
                    .map_or(Sample::ZERO, |word| Sample::from_be_bytes(*word));
                sink(&entry.sink, sample);
            }
        }
    }

    /// Borrows each flow frame once, then presents active entry ranges.
    /// The receiver has checked that every presentation time fits in u64.
    /// `allow` says whether the map's half presents at a block offset: a
    /// protected half presents only while its group plays its side (03
    /// AB-26).
    pub(super) fn present_block<F, A>(&self, start: u64, count: usize, allow: &A, sink: &mut F)
    where
        F: FnMut(&ChannelRef, usize, BlockSamples<'_>),
        A: Fn(&FlowRx, usize) -> bool,
    {
        const MAX_BLOCK_FRAMES: usize = PacketTime::N24.samples() as usize;
        let mut maps = [None; MAX_BLOCK_FRAMES];
        let mut frames = [None; MAX_BLOCK_FRAMES];
        let mut filled = [&EMPTY_PREPARED_FRAME; MAX_BLOCK_FRAMES];
        for offset in 0..count {
            if let Some(presenting) = self
                .presenting(start + offset as u64)
                .filter(|presenting| allow(&presenting.map.flow, offset))
            {
                maps[offset] = Some(presenting.map);
                frames[offset] = self.ring.frame(presenting.time);
            }
        }
        let mut offset = 0;
        while offset < count {
            let Some(map) = maps[offset] else {
                offset += 1;
                continue;
            };
            let end = (offset + 1..count)
                .find(|&next| maps[next].is_none_or(|other| !core::ptr::eq(other, map)))
                .unwrap_or(count);
            // Entirely missing segments need no per-sample lookup or decoding.
            // Mixed segments and other frame widths keep the checked iterator.
            let all_missing = frames[offset..end].iter().all(Option::is_none);
            let fully_present = !all_missing
                && frames[offset..end]
                    .iter()
                    .zip(&mut filled[offset..end])
                    .all(|(frame, target)| {
                        let Some(frame) = frame.and_then(|words| words.try_into().ok()) else {
                            return false;
                        };
                        *target = frame;
                        true
                    });
            for (index, entry) in map.flow.map.iter().enumerate() {
                let first = map.held_until.get(index).map_or(offset, |&until| {
                    offset.max(usize::try_from(until.saturating_sub(start)).unwrap_or(usize::MAX))
                });
                if first < end {
                    let position = usize::from(entry.position);
                    let block_frames = if all_missing {
                        BlockFrames::Zero {
                            remaining: end - first,
                        }
                    } else if fully_present && position < PREPARED_FRAME_WORDS {
                        BlockFrames::Filled(filled[first..end].iter())
                    } else {
                        BlockFrames::Checked(frames[first..end].iter())
                    };
                    sink(
                        &entry.sink,
                        first,
                        BlockSamples {
                            frames: block_frames,
                            position,
                        },
                    );
                }
            }
            offset = end;
        }
    }

    /// Moves time on: counts lost slots and releases maps that nothing
    /// needs any more.
    ///
    /// `now` is the media time of the current instant. `before` is the
    /// media time of the instant 1 ns earlier, or `None` at the PTP epoch.
    /// Released maps go to `retire`.
    pub(super) fn advance<R: FnMut(Retired)>(
        &mut self,
        now: u64,
        before: Option<u64>,
        retire: &mut R,
    ) {
        if let Some(before) = before {
            self.count_lost(before);
        }
        // Keep the previous map until its presentation is over ([WIRE-25])
        // and its slots have their lost decision.
        while let [_, next, ..] = self.maps.as_slice() {
            let counted = self
                .slots
                .cursor
                .is_none_or(|cursor| cursor >= next.activation);
            if now < next.presentation_start || !counted {
                break;
            }
            retire(Retired(Kind::Map(self.maps.remove(0))));
        }
    }

    /// Counts as lost each slot that had no copy by L samples after its
    /// presentation time, for slots whose decision time is before the
    /// instant with media time `limit` + 1 ([TIME-47]).
    ///
    /// Slot t is decided when now > instant(t + 2 × L), which holds when
    /// t + 2 × L ≤ the media time 1 ns before now.
    fn count_lost(&mut self, limit: u64) {
        while let Some(cursor) = self.slots.cursor {
            let Some(index) = self.map_index(cursor) else {
                break;
            };
            let Some(map) = self.maps.get(index) else {
                break;
            };
            let samples = map.packet_samples();
            let Some(last) = limit.checked_sub(2 * map.latency()) else {
                break;
            };
            if cursor > last {
                break;
            }
            let stop = self
                .segment_end(index)
                .map_or(last.saturating_add(1), |end| {
                    end.min(last.saturating_add(1))
                });
            let count = map.flow.packet_time.div_ceil(stop.saturating_sub(cursor));
            if count == 0 {
                break;
            }
            self.counters.lost += self.slots.unseen(cursor, samples, count);
            self.slots.cursor = Some(cursor.saturating_add(count.saturating_mul(samples)));
        }
    }

    /// Returns true when the flow was removed, its last sample was
    /// presented and its last slot was counted.
    pub(super) fn is_finished(&self, now: u64) -> bool {
        let Some(end) = self.end else {
            return false;
        };
        let presented = self.maps.last().is_none_or(|map| {
            now >= end
                .saturating_add(map.latency())
                .max(map.presentation_start)
        });
        presented && self.slots.cursor.is_none_or(|cursor| cursor >= end)
    }

    /// Returns the earliest instant at which [`Self::advance`] changes
    /// state: the next lost decision, map release or end.
    pub(super) fn next_deadline(&self, timing: Timing) -> Option<PtpTimestamp> {
        let instant = |time: u64| MediaTime(time).instant(timing.rate).ok();
        let lost = self.slots.cursor.and_then(|cursor| {
            let map = self.maps.get(self.map_index(cursor)?)?;
            let decided = instant(cursor.checked_add(2 * map.latency())?)?;
            PtpTimestamp::from_nanos(decided.as_nanos() + 1).ok()
        });
        // A release or end that waits for lost decisions comes with the
        // `lost` deadline, so it is not a deadline of its own.
        let counted = |time: u64| self.slots.cursor.is_none_or(|cursor| cursor >= time);
        let release = self
            .maps
            .get(1)
            .filter(|next| counted(next.activation))
            .and_then(|next| instant(next.presentation_start));
        let finish = self.end.filter(|&end| counted(end)).and_then(|end| {
            let map = self.maps.last()?;
            instant(
                end.saturating_add(map.latency())
                    .max(map.presentation_start),
            )
        });
        [lost, release, finish].into_iter().flatten().min()
    }

    /// Discards the buffered samples and the slot records after a clock
    /// step ([TIME-36]). Maps and counters stay.
    pub(super) fn clock_step(&mut self) {
        self.ring.clear();
        self.slots.clear();
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use tunnel_types::RxMap;

    use super::*;
    use crate::layout::tests::{rx_flow, sink};

    #[test]
    fn filled_word_copy_discards_neighbor_byte_at_every_position() {
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
            Sample::new(1).unwrap(),
            Sample::new(-0x12_3456).unwrap(),
            Sample::new(0x12_3456).unwrap(),
        ];
        let mut frame = [[0x5a; BYTES_PER_SAMPLE]; PREPARED_FRAME_WORDS];
        for position in 0..PREPARED_FRAME_WORDS {
            let last_neighbor = if position < PREPARED_FRAME_WORDS - 1 {
                u8::MAX
            } else {
                0
            };
            for value in values {
                frame[position] = value.to_be_bytes();
                for neighbor in 0..=last_neighbor {
                    if let Some(word) = frame.get_mut(position + 1) {
                        word[0] = neighbor;
                    }
                    let frames = [&frame];
                    let mut out = [0];
                    BlockSamples {
                        frames: BlockFrames::Filled(frames.iter()),
                        position,
                    }
                    .copy_to_i32(&mut out);
                    assert_eq!(
                        out,
                        [value.get()],
                        "position {position}, neighbor {neighbor}"
                    );
                }
            }
        }
    }

    #[test]
    fn filled_word_copy_keeps_partial_short_and_empty_output() {
        const SENTINEL: i32 = 0x1234_5678;
        let values = [
            Sample::MIN,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
            Sample::new(1).unwrap(),
            Sample::MAX,
        ];
        let frames = values.map(|value| [value.to_be_bytes(); PREPARED_FRAME_WORDS]);
        let filled = frames.each_ref();
        for position in [0, 1, PREPARED_FRAME_WORDS - 2, PREPARED_FRAME_WORDS - 1] {
            for consumed in 0..=values.len() {
                let mut scalar = BlockSamples {
                    frames: BlockFrames::Filled(filled.iter()),
                    position,
                };
                for _ in 0..consumed {
                    assert!(scalar.next().is_some());
                }
                let expected: Vec<_> = scalar.map(Sample::get).collect();
                for target_len in 0..=values.len() + 2 {
                    let mut samples = BlockSamples {
                        frames: BlockFrames::Filled(filled.iter()),
                        position,
                    };
                    for _ in 0..consumed {
                        assert!(samples.next().is_some());
                    }
                    assert_eq!(samples.len(), expected.len());
                    let mut out = [SENTINEL; 7];
                    samples.copy_to_i32(&mut out[..target_len]);
                    let copied = expected.len().min(target_len);
                    assert_eq!(out[..copied], expected[..copied]);
                    assert!(out[copied..].iter().all(|&value| value == SENTINEL));
                }
            }
        }
        // Empty copies must not inspect or overflow even an invalid position.
        BlockSamples {
            frames: BlockFrames::Filled(filled.iter()),
            position: usize::MAX,
        }
        .copy_to_i32(&mut []);
    }

    #[test]
    fn filled_word_groups_and_tails_match_scalar_up_to_max_block() {
        const FRAMES: usize = PacketTime::N24.samples() as usize;
        const SENTINEL: i32 = 0x1234_5678;
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
            Sample::new(1).unwrap(),
        ];
        let frames: [PreparedFrame; FRAMES] = core::array::from_fn(|frame| {
            core::array::from_fn(|position| values[(frame + position) % values.len()].to_be_bytes())
        });
        let filled = frames.each_ref();
        for position in [
            0,
            1,
            7,
            8,
            PREPARED_FRAME_WORDS - 2,
            PREPARED_FRAME_WORDS - 1,
        ] {
            for count in 0..=FRAMES {
                let iterator = || BlockSamples {
                    frames: BlockFrames::Filled(filled[..count].iter()),
                    position,
                };
                for consumed in 0..=count {
                    let mut scalar = iterator();
                    for _ in 0..consumed {
                        assert!(scalar.next().is_some());
                    }
                    let expected: Vec<_> = scalar.map(Sample::get).collect();
                    for target_len in 0..=FRAMES + 2 {
                        let mut samples = iterator();
                        for _ in 0..consumed {
                            assert!(samples.next().is_some());
                        }
                        assert_eq!(samples.len(), expected.len());
                        let mut out = [SENTINEL; FRAMES + 2];
                        samples.copy_to_i32(&mut out[..target_len]);
                        let copied = expected.len().min(target_len);
                        assert_eq!(out[..copied], expected[..copied]);
                        assert!(out[copied..].iter().all(|&value| value == SENTINEL));
                    }
                }
            }
        }
    }

    #[test]
    fn bulk_copy_keeps_remaining_samples_and_output_tail() {
        const SENTINEL: i32 = 0x1234_5678;
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
        ];
        let frames = values.map(|value| [value.to_be_bytes(); PREPARED_FRAME_WORDS]);
        let filled = frames.each_ref();
        let complete = frames.each_ref().map(|frame| Some(frame.as_slice()));
        let mixed = [complete[0], None, complete[2], complete[3]];
        let other_widths = [
            Some(&frames[0][..160]),
            Some(&frames[1][..159]),
            None,
            Some(&frames[3][..160]),
        ];
        for variant in 0..6 {
            let iterator = || BlockSamples {
                frames: match variant {
                    0 => BlockFrames::Filled(filled.iter()),
                    1 => BlockFrames::Checked(complete.iter()),
                    2 => BlockFrames::Checked(mixed.iter()),
                    3 | 4 => BlockFrames::Checked(other_widths.iter()),
                    _ => BlockFrames::Zero {
                        remaining: values.len(),
                    },
                },
                position: if variant == 4 {
                    usize::from(u16::MAX)
                } else {
                    159
                },
            };
            for consumed in 0..=values.len() {
                let mut scalar = iterator();
                for _ in 0..consumed {
                    assert!(scalar.next().is_some());
                }
                let expected: Vec<_> = scalar.by_ref().map(Sample::get).collect();
                assert_eq!(scalar.len(), 0);
                assert_eq!(scalar.next(), None);
                assert_eq!(scalar.next(), None);
                for target_len in 0..=values.len() + 2 {
                    let mut samples = iterator();
                    for _ in 0..consumed {
                        assert!(samples.next().is_some());
                    }
                    assert_eq!(samples.len(), expected.len());
                    let mut out = vec![SENTINEL; target_len];
                    samples.copy_to_i32(&mut out);
                    let copied = expected.len().min(target_len);
                    assert_eq!(out[..copied], expected[..copied]);
                    assert!(out[copied..].iter().all(|&value| value == SENTINEL));
                }
            }
        }
    }

    #[test]
    fn filled_segments_keep_scalar_order_and_frame_boundaries() {
        const SENTINEL: i32 = 0x1234_5678;
        #[derive(Clone, Copy)]
        enum Absent {
            None,
            One(usize),
            All,
        }
        let values = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
        ];
        for width in [160_u16, 161, 162] {
            for base in [0, u64::from(u32::MAX) + 99, u64::MAX - 1_000] {
                for absent in [
                    Absent::None,
                    Absent::One(0),
                    Absent::One(11),
                    Absent::One(23),
                    Absent::All,
                ] {
                    let start = base + 16;
                    let mut map = rx_flow(1, 0, PacketTime::N3, 2, 16);
                    map.map = [(0, 0), (width - 1, 0), (0, 1), (width, 2), (u16::MAX, 3)]
                        .map(|(position, channel)| RxMap {
                            position,
                            sink: sink(channel),
                        })
                        .to_vec();
                    let mut flow = RxFlow::new(HeldMap::new(&map, base), 100);
                    flow.maps[0].held_until = vec![0, start + 12, 0, 0, 0];
                    flow.ring.reserve(64, width);
                    for offset in 0..24 {
                        if matches!(absent, Absent::All)
                            || matches!(absent, Absent::One(missing) if missing == offset)
                        {
                            continue;
                        }
                        let payload: Vec<_> = (0..usize::from(width))
                            .flat_map(|position| {
                                values[(position + offset) % values.len()].to_be_bytes()
                            })
                            .collect();
                        flow.ring
                            .write(base + offset as u64, usize::from(width) * 3, &payload);
                    }
                    let mut scalar = vec![Vec::new(); 24];
                    for (offset, writes) in scalar.iter_mut().enumerate() {
                        let time = start + offset as u64;
                        flow.present(time, flow.presenting(time).unwrap(), &mut |sink, sample| {
                            writes.push((*sink, sample));
                        });
                    }
                    let mut block = vec![Vec::new(); 24];
                    let mut used_filled = false;
                    let mut used_zero = false;
                    flow.present_block(
                        start,
                        24,
                        &|_: &FlowRx, _| true,
                        &mut |channel, offset, samples: BlockSamples<'_>| {
                            used_filled |= matches!(samples.frames, BlockFrames::Filled(_));
                            used_zero |= matches!(samples.frames, BlockFrames::Zero { .. });
                            let len = samples.len();
                            assert_eq!(samples.size_hint(), (len, Some(len)));
                            let mut values = [SENTINEL; 24];
                            samples.copy_to_i32(&mut values);
                            for (index, &value) in values[..len].iter().enumerate() {
                                block[offset + index].push((*channel, Sample::new(value).unwrap()));
                            }
                            assert!(values[len..].iter().all(|&value| value == SENTINEL));
                        },
                    );
                    assert_eq!(used_filled, width == 161 && matches!(absent, Absent::None));
                    assert_eq!(used_zero, matches!(absent, Absent::All));
                    assert_eq!(block, scalar);
                    assert!(
                        block
                            .iter()
                            .flatten()
                            .filter(|(channel, _)| *channel == sink(2) || *channel == sink(3))
                            .all(|(_, sample)| *sample == Sample::ZERO)
                    );
                    if let Absent::One(absent) = absent {
                        assert!(
                            block[absent]
                                .iter()
                                .all(|(_, sample)| *sample == Sample::ZERO)
                        );
                    }
                    assert_eq!(block[0].len(), 4);
                    assert_eq!(block[12].len(), 5);
                    assert_eq!(block[12][0].0, block[12][1].0);
                }
            }
        }
    }

    #[test]
    fn block_iterator_keeps_duplicate_entry_order_and_missing_positions() {
        // Bypass layout validation to cover defensive reads and scalar order
        // even for duplicate sinks and positions outside a stored frame.
        let mut map = rx_flow(1, 0, PacketTime::N3, 2, 16);
        map.map = vec![
            RxMap {
                position: 0,
                sink: sink(0),
            },
            RxMap {
                position: 1,
                sink: sink(0),
            },
            RxMap {
                position: u16::MAX,
                sink: sink(1),
            },
        ];
        let mut flow = RxFlow::new(HeldMap::new(&map, 0), 100);
        flow.maps[0].held_until = vec![0, 18, 0];
        let payload: Vec<_> = [
            Sample::MIN,
            Sample::MAX,
            Sample::new(-1).unwrap(),
            Sample::ZERO,
            Sample::MAX,
            Sample::MIN,
        ]
        .into_iter()
        .flat_map(Sample::to_be_bytes)
        .collect();
        flow.ring.write(0, 6, &payload);
        let mut scalar = vec![Vec::new(); 6];
        for (offset, writes) in scalar.iter_mut().enumerate() {
            let time = 16 + offset as u64;
            flow.present(time, flow.presenting(time).unwrap(), &mut |sink, sample| {
                writes.push((*sink, sample));
            });
        }
        let mut block = vec![Vec::new(); 6];
        flow.present_block(
            16,
            6,
            &|_: &FlowRx, _| true,
            &mut |sink, offset, samples: BlockSamples<'_>| {
                for (index, sample) in samples.enumerate() {
                    block[offset + index].push((*sink, sample));
                }
            },
        );
        assert_eq!(block, scalar);
        assert_eq!(block[0], [(sink(0), Sample::MIN), (sink(1), Sample::ZERO)]);
        assert_eq!(
            block[2],
            [
                (sink(0), Sample::MAX),
                (sink(0), Sample::MIN),
                (sink(1), Sample::ZERO)
            ]
        );
        assert!(
            block[3..]
                .iter()
                .flatten()
                .all(|(_, value)| *value == Sample::ZERO)
        );
    }
}
