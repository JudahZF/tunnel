//! The packetiser: committed TX layouts to media packets (01 section 6,
//! 03 section 3).

use alloc::vec;
use alloc::vec::Vec;
use core::net::SocketAddrV4;

use tunnel_types::constants::{BYTES_PER_SAMPLE, MAX_MEDIA_PAYLOAD, MEDIA_HEADER_LEN};
use tunnel_types::{ChannelRef, Destination, FlowId, FlowTx, MediaTime, PacketTime, Path};

use crate::header::{MediaHeader, PATH_FLAG};
use crate::layout::{FlowError, check_commit_time, check_tx};
use crate::retired::{Kind, Retired};
use crate::sample::Sample;

/// The layouts that a flow made by [`PreparedTx`] can hold at one time: the
/// one in use and the committed ones that wait for their activation.
const HELD_LAYOUTS: usize = 4;

/// One media packet copy to send: the same datagram to every destination
/// on one path.
#[derive(Clone, Copy, Debug)]
pub struct TxPacket<'a> {
    /// The path to send on, from that path's interface ([AB-04]).
    pub path: Path,
    /// The UDP payload: header and payload.
    pub datagram: &'a [u8],
    /// The flow's destinations ([WIRE-03]).
    pub destinations: &'a [Destination],
}

impl<'a> TxPacket<'a> {
    /// Returns the socket address of each destination on this path
    /// ([WIRE-03], [WIRE-17], [AB-04]).
    pub fn addresses(&self) -> impl Iterator<Item = SocketAddrV4> + 'a {
        let path = self.path;
        self.destinations
            .iter()
            .filter_map(move |destination| match path {
                Path::A => Some(destination.a),
                Path::B => destination.b,
            })
    }
}

/// A committed TX layout and the first media time it applies to.
#[derive(Debug)]
pub(crate) struct Segment {
    activation: u64,
    flow: FlowTx,
}

/// Returns the segment that applies to sample `time`: the one with the
/// latest activation at or before it.
fn segment_at(segments: &[Segment], time: u64) -> Option<&Segment> {
    segments
        .iter()
        .rev()
        .find(|segment| segment.activation <= time)
}

/// The packetiser of one TX flow ([WIRE-12] to [WIRE-14], [WIRE-22] to
/// [WIRE-24], [AB-04], [AB-05]).
///
/// Sans-IO. Give it the source samples of each block of media time with
/// [`Self::send`]; it returns each packet as soon as its last sample is in
/// ([TIME-39]). It holds the committed layouts with their activation
/// times, so a packet uses the layout that applies to its timestamp.
///
/// Memory is allocated when the flow is set up or changed, never per
/// packet. A real-time thread takes changes as [`PreparedTx`] through
/// [`Self::install`] and removes with [`Self::remove_retiring`]: these
/// neither allocate nor free ([PROF-36]).
#[derive(Debug)]
pub struct TxFlow {
    id: FlowId,
    /// Layouts in activation order.
    segments: Vec<Segment>,
    /// The first media time after the flow's last packet.
    end: Option<u64>,
    /// The next sample to pack. `None` until the first packet starts, and
    /// after a restart.
    cursor: Option<u64>,
    /// The packet being built. Big enough for every layout of the frame
    /// rule.
    buffer: Vec<u8>,
    /// The packet being built holds a sample that the app marked as not
    /// rendered (03 AB-25).
    withheld: bool,
}

impl TxFlow {
    /// Sets up a new TX flow that starts with the packet whose timestamp is
    /// the commit time `at` ([WIRE-23]).
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24, and the
    /// errors of [`check_tx`].
    pub fn new(flow: &FlowTx, at: MediaTime) -> Result<Self, FlowError> {
        check_commit_time(at)?;
        check_tx(flow)?;
        Ok(Self {
            id: flow.id,
            segments: vec![Segment {
                activation: at.0,
                flow: flow.clone(),
            }],
            end: None,
            cursor: None,
            buffer: vec![0; MEDIA_HEADER_LEN + MAX_MEDIA_PAYLOAD],
            withheld: false,
        })
    }

    /// Returns the flow ID.
    pub const fn id(&self) -> FlowId {
        self.id
    }

    /// Puts a changed layout at the commit time `at`: packets with
    /// timestamps at or after it use the new channel list, packet time and
    /// generation ([WIRE-23], [ROUTE-53]). A pending removal is cancelled.
    ///
    /// When the commit is late, the new layout starts at the first packet
    /// that has not started yet, on a boundary of both packet times. No
    /// packet is sent again, and no packet mixes layouts ([WIRE-24]).
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`], [`FlowError::WrongFlow`], and the errors
    /// of [`check_tx`].
    pub fn commit(&mut self, flow: &FlowTx, at: MediaTime) -> Result<(), FlowError> {
        check_commit_time(at)?;
        check_tx(flow)?;
        self.check_id(flow.id)?;
        self.segments.reserve(1);
        self.put(
            Segment {
                activation: at.0,
                flow: flow.clone(),
            },
            &mut drop,
        );
        Ok(())
    }

    /// Puts a prepared layout, as [`Self::commit`] does, without allocating
    /// or freeing ([PROF-36]). The replaced layouts, the layouts that no
    /// later packet uses, and the unused memory of `prepared` go to
    /// `retire`. When the flow holds as many layouts as it has room for,
    /// the oldest goes too.
    ///
    /// # Errors
    ///
    /// [`FlowError::WrongFlow`]; `prepared` then goes to `retire`.
    pub fn install<R: FnMut(Retired)>(
        &mut self,
        prepared: PreparedTx,
        retire: &mut R,
    ) -> Result<(), FlowError> {
        let mut shell = prepared.flow;
        let checked = self.check_id(shell.id);
        if checked.is_ok()
            && let Some(segment) = shell.segments.pop()
        {
            self.put(segment, retire);
        }
        retire(Retired(Kind::TxFlow(shell)));
        checked
    }

    fn check_id(&self, id: FlowId) -> Result<(), FlowError> {
        if id == self.id {
            Ok(())
        } else {
            Err(FlowError::WrongFlow {
                expected: self.id,
                actual: id,
            })
        }
    }

    /// Puts `segment` at its activation, or at the first packet that has
    /// not started when that is later ([WIRE-24]). Implements the layout
    /// change of [`Self::commit`].
    fn put<R: FnMut(Retired)>(&mut self, mut segment: Segment, retire: &mut R) {
        segment.activation = self.first_unstarted(segment.activation, segment.flow.packet_time);
        // Layouts before the one in use: no later packet uses them.
        if let Some(cursor) = self.cursor
            && let Some(current) = self
                .segments
                .iter()
                .rposition(|held| held.activation <= cursor)
        {
            for _ in 0..current {
                retire(Retired(Kind::Layout(self.segments.remove(0))));
            }
        }
        self.retire_from(segment.activation, retire);
        if self.segments.len() == self.segments.capacity() && !self.segments.is_empty() {
            retire(Retired(Kind::Layout(self.segments.remove(0))));
        }
        self.segments.push(segment);
        self.end = None;
    }

    /// Moves every layout that starts at or after `at` to `retire`.
    fn retire_from<R: FnMut(Retired)>(&mut self, at: u64, retire: &mut R) {
        while self
            .segments
            .last()
            .is_some_and(|held| held.activation >= at)
        {
            if let Some(held) = self.segments.pop() {
                retire(Retired(Kind::Layout(held)));
            }
        }
    }

    /// Removes the flow at the commit time `at`: its last packet has the
    /// timestamp `at` − N ([WIRE-23]). When the removal is late, the flow
    /// ends after the packet that is in progress ([WIRE-24]).
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24.
    pub fn remove(&mut self, at: MediaTime) -> Result<(), FlowError> {
        self.remove_retiring(at, &mut drop)
    }

    /// Removes the flow as [`Self::remove`] does, and gives the layouts
    /// that it drops to `retire` instead of freeing them ([PROF-36]).
    ///
    /// # Errors
    ///
    /// [`FlowError::Misaligned`] when `at` is not a multiple of 24.
    pub fn remove_retiring<R: FnMut(Retired)>(
        &mut self,
        at: MediaTime,
        retire: &mut R,
    ) -> Result<(), FlowError> {
        check_commit_time(at)?;
        // Every packet boundary is a multiple of 3, so N = 3 keeps the end
        // of the packet in progress.
        let end = self.first_unstarted(at.0, PacketTime::N3);
        self.retire_from(end, retire);
        self.end = Some(end);
        Ok(())
    }

    /// Returns true when the flow was removed and its last packet is sent,
    /// or its end time `now` has passed.
    pub fn is_finished(&self, now: MediaTime) -> bool {
        self.end.is_some_and(|end| {
            self.segments.is_empty()
                || now.0 >= end
                || self.cursor.is_some_and(|cursor| cursor >= end)
        })
    }

    /// Drops the packet in progress. The next [`Self::send`] starts at the
    /// first packet boundary of its block. Use it after a clock step, so
    /// each flow restarts at the next packet boundary of the new timeline
    /// ([TIME-36]).
    pub fn restart(&mut self) {
        self.cursor = None;
    }

    /// Returns the first media time at or after `at` where a layout with
    /// packet time `packet_time` can start without a mix of layouts in one
    /// packet ([WIRE-24]).
    fn first_unstarted(&self, at: u64, packet_time: PacketTime) -> u64 {
        match self.cursor {
            Some(cursor) if cursor > at => {
                let current = segment_at(&self.segments, cursor)
                    .map_or(packet_time, |segment| segment.flow.packet_time);
                MediaTime(cursor)
                    .packet_ceil(current)
                    .and_then(|time| time.packet_ceil(packet_time))
                    .map_or(u64::MAX, |time| time.0)
            }
            _ => at,
        }
    }

    /// Packs the samples of media times `start` to `start + len − 1` and
    /// calls `emit` with each packet that is now complete: the path A copy,
    /// then the path B copy when the flow sends on path B ([AB-04]). The
    /// copies differ only in the path bit ([AB-05]).
    ///
    /// `withheld` is true when the app marked the block as not rendered
    /// (03 AB-25). A protected flow (`flow-tx` key 7) then emits no packet
    /// that holds a sample of the block, on either path; every other packet
    /// goes out. Other flows ignore it ([TIME-37]).
    ///
    /// `source` gives the sample of a source channel at a media time
    /// ([TIME-38]). It must give zero for a channel with no signal
    /// ([WIRE-13]). Positions follow the flow's channel list ([WIRE-12]).
    ///
    /// Blocks follow each other. When `start` is not the sample after the
    /// previous block, the packet in progress is dropped and packing starts
    /// again at the next packet boundary ([TIME-36]). Samples before the
    /// flow's first layout and after its end are skipped.
    pub fn send<S, E>(
        &mut self,
        start: MediaTime,
        len: u32,
        withheld: bool,
        mut source: S,
        mut emit: E,
    ) where
        S: FnMut(&ChannelRef, MediaTime) -> Sample,
        E: FnMut(TxPacket<'_>),
    {
        if self.cursor != Some(start.0) {
            self.cursor = None;
        }
        let block_end = start.0.saturating_add(u64::from(len));
        let mut time = start.0;
        while time < block_end && self.end.is_none_or(|end| time < end) {
            let Some(segment) = segment_at(&self.segments, time) else {
                // Before the first layout: go to its activation.
                match self.segments.first() {
                    Some(first) if first.activation > time => {
                        time = first.activation;
                        self.cursor = None;
                        continue;
                    }
                    _ => break,
                }
            };
            let flow = &segment.flow;
            let samples = u64::from(flow.packet_time.samples());
            let packet = time - time % samples;
            if self.cursor.is_none() && time != packet {
                time = packet.saturating_add(samples);
                continue;
            }
            if time == packet {
                self.withheld = false;
            }
            self.withheld |= withheld;
            let packet_end = packet.saturating_add(samples);
            let stop = packet_end.min(block_end);
            let row = BYTES_PER_SAMPLE * flow.channels.len();
            let mut at =
                MEDIA_HEADER_LEN + row * usize::try_from(time - packet).unwrap_or_default();
            for sample_time in time..stop {
                for channel in &flow.channels {
                    let word = source(channel, MediaTime(sample_time)).to_be_bytes();
                    if let Some(slot) = self.buffer.get_mut(at..at + BYTES_PER_SAMPLE) {
                        slot.copy_from_slice(&word);
                    }
                    at += BYTES_PER_SAMPLE;
                }
            }
            time = stop;
            self.cursor = Some(stop);
            if stop == packet_end && !(flow.protected && self.withheld) {
                emit_copies(&mut self.buffer, self.id, flow, packet, &mut emit);
            }
        }
        // Layouts that no later packet uses stay until the next change, so
        // a send never frees memory.
    }
}

/// A TX half made ready off the real-time path: a complete new flow with
/// its packet buffer and room for [`HELD_LAYOUTS`] layouts. Start a new
/// flow with [`Self::into_flow`], or change a flow with
/// [`TxFlow::install`]; neither allocates ([PROF-36]).
#[derive(Debug)]
pub struct PreparedTx {
    flow: TxFlow,
}

impl PreparedTx {
    /// Checks `flow` and builds the flow that starts, or the layout that
    /// applies, at commit time `at` ([WIRE-23]). Allocates.
    ///
    /// # Errors
    ///
    /// The errors of [`TxFlow::new`].
    pub fn new(flow: &FlowTx, at: MediaTime) -> Result<Self, FlowError> {
        let mut flow = TxFlow::new(flow, at)?;
        flow.segments
            .reserve_exact(HELD_LAYOUTS - flow.segments.len());
        Ok(Self { flow })
    }

    /// The flow ID.
    pub const fn id(&self) -> FlowId {
        self.flow.id
    }

    /// The new flow, for a flow ID that the caller does not hold yet.
    pub fn into_flow(self) -> TxFlow {
        self.flow
    }
}

/// Writes the header of a complete packet and emits its copies.
fn emit_copies<E: FnMut(TxPacket<'_>)>(
    buffer: &mut [u8],
    id: FlowId,
    flow: &FlowTx,
    timestamp: u64,
    emit: &mut E,
) {
    let header = MediaHeader {
        path: Path::A,
        generation: flow.generation,
        flow: id,
        timestamp: MediaTime(timestamp),
    };
    let len = MEDIA_HEADER_LEN
        + BYTES_PER_SAMPLE * usize::from(flow.packet_time.samples()) * flow.channels.len();
    // `len` is at least 16, so the header and flags indexes are in range.
    let Some(datagram) = buffer.get_mut(..len) else {
        return;
    };
    datagram[..MEDIA_HEADER_LEN].copy_from_slice(&header.encode());
    emit(TxPacket {
        path: Path::A,
        datagram,
        destinations: &flow.destinations,
    });
    if flow.ab {
        datagram[1] |= PATH_FLAG;
        emit(TxPacket {
            path: Path::B,
            datagram,
            destinations: &flow.destinations,
        });
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::net::Ipv4Addr;

    use tunnel_types::{EndpointId, Generation};

    use super::*;

    const SOURCE: EndpointId = EndpointId([0x51; 16]);

    fn channel(index: u16) -> ChannelRef {
        ChannelRef {
            endpoint: SOURCE,
            channel: index,
        }
    }

    fn destination(host: u8) -> Destination {
        Destination {
            a: SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, host), 5140),
            b: Some(SocketAddrV4::new(Ipv4Addr::new(192, 168, 2, host), 5140)),
        }
    }

    fn flow(generation: u16, packet_time: PacketTime, channels: u16, ab: bool) -> FlowTx {
        FlowTx {
            id: FlowId::new(42).unwrap(),
            generation: Generation(generation),
            packet_time,
            channels: (0..channels).map(channel).collect(),
            destinations: vec![destination(20)],
            ab,
            protected: false,
        }
    }

    /// A sent copy: path, generation, timestamp and length.
    type Sent = (Path, u16, u64, usize);

    /// Sends `len` samples of the test pattern from `start` and returns the
    /// copies.
    fn send(tx: &mut TxFlow, start: u64, len: u32) -> Vec<Sent> {
        let mut sent = Vec::new();
        tx.send(
            MediaTime(start),
            len,
            false,
            |channel, time| crate::test_pattern(channel.channel, time),
            |packet| {
                let header = MediaHeader::decode(packet.datagram).unwrap();
                sent.push((
                    packet.path,
                    header.generation.0,
                    header.timestamp.0,
                    packet.datagram.len(),
                ));
            },
        );
        sent
    }

    fn timestamps(sent: &[Sent]) -> Vec<u64> {
        sent.iter().map(|copy| copy.2).collect()
    }

    /// The 01 section 8 worked example, built by the packetiser in blocks
    /// smaller than N, with its path B copy ([AB-05]).
    #[test]
    fn worked_example_packet() {
        let t = 171_840_000_048_000;
        let mut tx = TxFlow::new(&flow(7, PacketTime::N3, 2, true), MediaTime(t)).unwrap();
        let table = [[0x12_3456, -0x12_3456], [1, -1], [0x7f_ffff, -0x80_0000]];
        let mut copies = Vec::new();
        for (start, len) in [(t, 2), (t + 2, 1)] {
            tx.send(
                MediaTime(start),
                len,
                false,
                |channel, time| {
                    let row = usize::try_from(time.0 - t).unwrap();
                    Sample::new(table[row][usize::from(channel.channel)]).unwrap()
                },
                |packet| {
                    copies.push((
                        packet.path,
                        packet.datagram.to_vec(),
                        packet.addresses().collect::<Vec<_>>(),
                    ));
                },
            );
            assert_eq!(copies.is_empty(), start == t);
        }
        let expected = "000000070000002a00009c499e293b80123456edcbaa000001ffffff7fffff800000";
        let [(Path::A, a, to_a), (Path::B, b, to_b)] = copies.as_slice() else {
            panic!("expected one copy per path, got {copies:?}");
        };
        assert_eq!(hex::encode(a), expected);
        assert_eq!(b[1], 0x01);
        assert_eq!((&a[..1], &a[2..]), (&b[..1], &b[2..]));
        assert_eq!(to_a.as_slice(), [destination(20).a]);
        assert_eq!(to_b.as_slice(), [destination(20).b.unwrap()]);
    }

    /// [WIRE-23]: the new layout applies from T by timestamp; the old one
    /// before T. A single-path flow sends path A only.
    #[test]
    fn layout_swaps_at_commit_time() {
        let mut tx = TxFlow::new(&flow(0, PacketTime::N3, 2, false), MediaTime(0)).unwrap();
        tx.commit(&flow(1, PacketTime::N12, 3, false), MediaTime(24))
            .unwrap();
        let sent = send(&mut tx, 0, 48);
        assert_eq!(timestamps(&sent), [0, 3, 6, 9, 12, 15, 18, 21, 24, 36]);
        assert!(
            sent[..8]
                .iter()
                .all(|&copy| copy == (Path::A, 0, copy.2, 16 + 18))
        );
        assert!(
            sent[8..]
                .iter()
                .all(|&copy| copy == (Path::A, 1, copy.2, 16 + 108))
        );
    }

    /// [WIRE-24]: a late commit switches at the first packet not started,
    /// on a boundary of both packet times, and sends nothing twice.
    #[test]
    fn late_commit_switches_at_the_next_packet() {
        let mut tx = TxFlow::new(&flow(0, PacketTime::N3, 1, false), MediaTime(0)).unwrap();
        let before = send(&mut tx, 0, 26);
        assert_eq!(before.last().map(|copy| copy.2), Some(21));
        tx.commit(&flow(1, PacketTime::N12, 1, false), MediaTime(24))
            .unwrap();
        let after = send(&mut tx, 26, 22);
        let expected: Vec<(u16, u64)> = [(0, 24), (0, 27), (0, 30), (0, 33), (1, 36)].into();
        assert_eq!(
            after
                .iter()
                .map(|copy| (copy.1, copy.2))
                .collect::<Vec<_>>(),
            expected
        );
    }

    /// [WIRE-23]: a new flow starts with the packet at T and a removed flow
    /// ends with the packet at T − N. A late removal ends after the packet
    /// in progress ([WIRE-24]).
    #[test]
    fn start_and_end_at_commit_time() {
        let mut tx = TxFlow::new(&flow(0, PacketTime::N6, 1, false), MediaTime(48)).unwrap();
        tx.remove(MediaTime(72)).unwrap();
        assert_eq!(timestamps(&send(&mut tx, 40, 50)), [48, 54, 60, 66]);
        assert!(tx.is_finished(MediaTime(90)));

        let mut late = TxFlow::new(&flow(0, PacketTime::N6, 1, false), MediaTime(0)).unwrap();
        assert_eq!(timestamps(&send(&mut late, 0, 28)), [0, 6, 12, 18]);
        late.remove(MediaTime(24)).unwrap();
        assert!(!late.is_finished(MediaTime(28)));
        assert_eq!(timestamps(&send(&mut late, 28, 20)), [24]);
        assert!(late.is_finished(MediaTime(48)));
    }

    /// [TIME-36]: after a restart or a jump in the block times, packing
    /// starts again at the next packet boundary; the packet in progress is
    /// dropped.
    #[test]
    fn restart_drops_the_packet_in_progress() {
        let mut tx = TxFlow::new(&flow(0, PacketTime::N3, 1, false), MediaTime(0)).unwrap();
        assert_eq!(timestamps(&send(&mut tx, 0, 4)), [0]);
        assert_eq!(timestamps(&send(&mut tx, 10, 6)), [12]);
        assert_eq!(timestamps(&send(&mut tx, 16, 1)), Vec::<u64>::new());
        tx.restart();
        assert_eq!(timestamps(&send(&mut tx, 17, 4)), [18]);
    }

    #[test]
    fn rejects_bad_layouts() {
        let mut no_b = flow(0, PacketTime::N3, 1, true);
        no_b.destinations[0].b = None;
        assert_eq!(
            TxFlow::new(&no_b, MediaTime(0)).unwrap_err(),
            FlowError::MissingPathB
        );
        let wide = flow(0, PacketTime::N24, 21, false);
        assert!(matches!(
            TxFlow::new(&wide, MediaTime(0)),
            Err(FlowError::ChannelCount { channels: 21, .. })
        ));
        let mut tx = TxFlow::new(&flow(0, PacketTime::N3, 1, false), MediaTime(0)).unwrap();
        let mut other = flow(1, PacketTime::N3, 1, false);
        other.id = FlowId::new(7).unwrap();
        assert!(matches!(
            tx.commit(&other, MediaTime(24)),
            Err(FlowError::WrongFlow { .. })
        ));
    }

    /// [PROF-36]: a prepared layout change gives the packets of
    /// [`TxFlow::commit`] (`layout_swaps_at_commit_time`), and the unused
    /// memory and replaced layouts come back instead of being freed.
    #[test]
    fn prepared_layouts_match_commit() {
        use crate::retired::Kind;

        let retired = core::cell::RefCell::new(Vec::new());
        let mut retire = |item: Retired| retired.borrow_mut().push(item.0);
        let first = flow(0, PacketTime::N6, 2, false);
        let second = flow(1, PacketTime::N12, 3, false);

        let mut committed = TxFlow::new(&first, MediaTime(0)).unwrap();
        committed.commit(&second, MediaTime(24)).unwrap();
        let mut installed = PreparedTx::new(&first, MediaTime(0)).unwrap().into_flow();
        let change = PreparedTx::new(&second, MediaTime(24)).unwrap();
        installed.install(change, &mut retire).unwrap();
        assert!(matches!(retired.borrow().as_slice(), [Kind::TxFlow(_)]));
        assert_eq!(send(&mut installed, 0, 48), send(&mut committed, 0, 48));

        // A later change retires the layout that no packet uses any more.
        let third = PreparedTx::new(&first, MediaTime(96)).unwrap();
        installed.install(third, &mut retire).unwrap();
        assert!(matches!(
            retired.borrow().as_slice(),
            [_, Kind::Layout(_), Kind::TxFlow(_)]
        ));

        let mut other = flow(0, PacketTime::N6, 2, false);
        other.id = FlowId::new(2).unwrap();
        let wrong = PreparedTx::new(&other, MediaTime(120)).unwrap();
        assert!(matches!(
            installed.install(wrong, &mut retire),
            Err(FlowError::WrongFlow { .. })
        ));
        assert_eq!(retired.borrow().len(), 4);
    }
    /// CT-AB-13 at the packetiser, [AB-25]: a protected A/B flow sends no
    /// copy, on either path, of a packet that holds a withheld sample, and
    /// every other packet; a normal flow ignores the mark. A packet of 24
    /// samples spans two blocks of 12 and goes when neither is marked.
    #[test]
    fn withheld_blocks_send_no_protected_packet() {
        // CONF-07 `withhold` marks each block whose start m has
        // floor(m / 12) mod 1000 = 0, and a window.
        let marked = |m: u64| (m / 12).is_multiple_of(1000) || (24_000..26_000).contains(&m);
        let run = |packet_time, protected| {
            let mut tx = TxFlow::new(
                &FlowTx {
                    protected,
                    ..flow(0, packet_time, 2, true)
                },
                MediaTime(0),
            )
            .unwrap();
            let mut sent = Vec::new();
            for m in (0..48_000).step_by(12) {
                tx.send(
                    MediaTime(m),
                    12,
                    marked(m),
                    |channel, time| crate::test_pattern(channel.channel, time),
                    |packet| {
                        let header = MediaHeader::decode(packet.datagram).unwrap();
                        sent.push((header.timestamp.0, packet.path));
                    },
                );
            }
            sent
        };

        let protected = run(PacketTime::N12, true);
        for m in (0..48_000).step_by(12) {
            let copies = protected.iter().filter(|(t, _)| *t == m).count();
            assert_eq!(copies, if marked(m) { 0 } else { 2 }, "packet {m}");
        }
        assert_eq!(run(PacketTime::N12, false).len(), 2 * 4_000);

        let wide = run(PacketTime::N24, true);
        for m in (0..48_000).step_by(24) {
            let copies = wide.iter().filter(|(t, _)| *t == m).count();
            let withheld = marked(m) || marked(m + 12);
            assert_eq!(copies, if withheld { 0 } else { 2 }, "packet {m}");
        }
    }
}
