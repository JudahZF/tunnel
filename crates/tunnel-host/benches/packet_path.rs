//! The cost of the media packet path, and its bit-exactness fingerprint.
//!
//! ```sh
//! cargo bench -p tunnel-host --bench packet_path -- cycle        # in memory
//! cargo bench -p tunnel-host --bench packet_path -- cycle rx 512 # one of them
//! cargo bench -p tunnel-host --bench packet_path -- udp 512 96000 5 8
//! cargo bench -p tunnel-host --bench packet_path -- fingerprint
//! ```
//!
//! Each line is tab-separated, so two runs compare with `diff` or `paste`.
//! Every flow has path A and path B copies, 12 samples per packet and up to
//! 40 channels, as the flow builder makes them for a host.
//!
//! - `cycle` runs the media driver's host cycle in virtual time on a network
//!   in memory, for 8 to 512 channels at 48 and 96 kHz: with no flows
//!   (`idle`), sending only (`tx`), receiving only (`rx`), both (`loop`),
//!   and both with the audio bridge and its app side (`bridge`). No system
//!   call is in the numbers. Pin it to a core (`taskset -c 4`).
//! - `udp` runs the driver on loopback sockets for some seconds and prints
//!   the CPU time of each thread, kernel included. The last number slows the
//!   host clock down (8 times), so that a busy machine still runs every cycle
//!   in time; `late` and `lost` must be 0. Run it under `strace -f -c` to
//!   count the system calls.
//! - `fingerprint` hashes every datagram with its destination, every sample
//!   that the app gets and the receiver's counters, over random tables,
//!   samples, losses and layout changes. A change that must not touch the
//!   wire or the audio prints the same lines before and after.

#![allow(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "statistics to print, and small random numbers"
)]

use std::collections::BTreeMap;
use std::hint::black_box;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use tunnel_host::audio::apps::Silence;
use tunnel_host::audio::bridge::{BridgeEndpoint, bridge};
use tunnel_host::audio::{AudioApp, Block, MAX_FRAMES};
use tunnel_host::clock::{Clock, SystemClock};
use tunnel_host::driver::Driver;
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::types::{MediaConfig, MediaStats};
use tunnel_host::net::udp::UdpNet;
use tunnel_host::net::{
    BindAt, BindSpec, Interfaces, MAX_DATAGRAM, Memberships, Net, NetError, Received, SocketId,
};
use tunnel_host::ptp_clock::{PtpClock, PtpClockWriter};
use tunnel_media::{MediaHeader, pack_test_pattern};
use tunnel_types::constants::MEDIA_HEADER_LEN;
use tunnel_types::{
    ChannelRef, ClockRole, Destination, DeviceId, DeviceTable, Dscp, EndpointDecl, EndpointId,
    EndpointKind, FlowId, FlowRx, FlowTx, Generation, Instant, Interface, MediaTime, PacketTime,
    Path, ProtectGroups, PtpTimestamp, RoutePolicy, RxMap, SampleRate, SystemConfig, TableVersion,
};

const PORT: u16 = 45_140;
const ADDRESSES: [Ipv4Addr; 2] = [Ipv4Addr::LOCALHOST, Ipv4Addr::new(127, 0, 0, 2)];
const SOURCE: EndpointId = EndpointId([0x50; 16]);
const SINK: EndpointId = EndpointId([0x51; 16]);
const CHANNELS: [u16; 4] = [8, 64, 128, 512];
/// Cycles in one timed batch, and the batches of a measurement.
const BATCH_CYCLES: u32 = 256;
const BATCHES: usize = 201;

fn main() {
    let arguments: Vec<String> = std::env::args()
        .skip(1)
        .filter(|argument| !argument.starts_with("--"))
        .collect();
    let number = |index: usize, default: u32| {
        arguments
            .get(index)
            .map_or(default, |text| text.parse().expect("a number"))
    };
    match arguments.first().map(String::as_str) {
        Some("cycle") | None => cycle(arguments.get(1), number(2, 0)),
        Some("udp") => {
            let channels = u16::try_from(number(1, 512)).expect("a channel count");
            let rate = SampleRate::from_hz(number(2, 96_000)).expect("48000 or 96000");
            let run = Duration::from_secs(number(3, 5).into());
            udp(channels, rate, run, number(4, 8));
        }
        Some("fingerprint") => fingerprint(),
        Some(other) => {
            eprintln!("unknown mode {other}: use cycle, udp or fingerprint");
            std::process::exit(2);
        }
    }
}

// The device under test.

fn channel(endpoint: EndpointId, channel: u16) -> ChannelRef {
    ChannelRef { endpoint, channel }
}

fn endpoint(id: EndpointId, kind: EndpointKind, channel_count: u16) -> EndpointDecl {
    EndpointDecl {
        id,
        kind,
        channel_count,
        label: String::from("bench"),
        channel_labels: None,
    }
}

const fn latency(rate: SampleRate) -> u32 {
    rate.hz() * 3 / 2_000
}

fn table(rate: SampleRate, tx: Vec<FlowTx>, rx: Vec<FlowRx>) -> DeviceTable {
    DeviceTable {
        version: TableVersion::default(),
        tx,
        rx,
        active_endpoints: Vec::new(),
        clock_role: ClockRole {
            priority1: ClockRole::PRIORITY1_MASTER_CAPABLE,
            priority2: ClockRole::PRIORITY2_DEFAULT,
        },
        system_config: SystemConfig::defaults(rate),
        route_policy: RoutePolicy::Open,
        protection: ProtectGroups::none(),
    }
}

/// Flow `id` with `channels`, from this device to itself.
fn tx_flow(id: u32, packet_time: PacketTime, channels: Vec<ChannelRef>) -> FlowTx {
    FlowTx {
        id: FlowId::new(id).expect("a flow ID"),
        generation: Generation(0),
        packet_time,
        channels,
        destinations: vec![Destination {
            a: SocketAddrV4::new(ADDRESSES[0], PORT),
            b: Some(SocketAddrV4::new(ADDRESSES[1], PORT)),
        }],
        ab: true,
        protected: false,
    }
}

/// The RX half of `tx`: position p goes to sink channel `first` + p.
fn rx_flow(tx: &FlowTx, first: u16, rate: SampleRate) -> FlowRx {
    let channel_count = u16::try_from(tx.channels.len()).expect("the frame rule");
    FlowRx {
        id: tx.id,
        generation: tx.generation,
        packet_time: tx.packet_time,
        channel_count,
        map: (0..channel_count)
            .map(|position| RxMap {
                position,
                sink: channel(SINK, first + position),
            })
            .collect(),
        declared_latency: latency(rate),
        sender: DeviceId([1; 8]),
        group_a: None,
        group_b: None,
        protect: None,
    }
}

/// Both halves of the flows that carry `channels` channels.
fn flows(channels: u16, rate: SampleRate) -> (Vec<FlowTx>, Vec<FlowRx>) {
    let most = PacketTime::N12.max_channels();
    (0..channels)
        .step_by(usize::from(most))
        .zip(1..)
        .map(|(first, id)| {
            let sources = (first..channels.min(first + most)).map(|c| channel(SOURCE, c));
            let tx = tx_flow(id, PacketTime::N12, sources.collect());
            let rx = rx_flow(&tx, first, rate);
            (tx, rx)
        })
        .unzip()
}

/// A media driver with a PTP clock that is valid from the start.
struct Device {
    driver: MediaDriver,
    handle: MediaHandle,
    /// Keeps the clock's publications readable.
    _writer: PtpClockWriter,
}

impl Device {
    fn new(
        net: &mut dyn Net,
        now: Instant,
        rate: SampleRate,
        endpoints: Vec<EndpointDecl>,
        app: Box<dyn AudioApp>,
    ) -> Self {
        let mut writer = PtpClockWriter::new();
        let start = PtpTimestamp::new(1_790_000_000, 0).expect("a PTP time");
        writer.set_time(now, start);
        writer.set_valid(true);
        let config = MediaConfig {
            port: PORT,
            endpoints,
            max_tx_flows: 32,
            max_rx_flows: 32,
            cut_waker: None,
        };
        let waker = Waker::noop().clone();
        let (driver, mut handle) =
            MediaDriver::new(net, waker, config, writer.reader(), app).expect("free media ports");
        handle.start(rate).expect("an idle driver");
        Self {
            driver,
            handle,
            _writer: writer,
        }
    }
}

// The network in memory.

/// What [`Memory`] does with the datagrams that the driver sends.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Sends {
    /// Counts them only.
    Drop,
    /// Gives them back to the driver in its next cycle.
    Loop,
}

/// Datagrams that one path delivers in the next cycle.
struct Lane {
    /// [`MAX_DATAGRAM`] bytes per datagram.
    bytes: Vec<u8>,
    /// The length and arrival of each.
    queue: Vec<(usize, Instant)>,
    next: usize,
}

struct Memory {
    now: Instant,
    sends: Sends,
    lanes: [Lane; 2],
    datagrams: u64,
    tap: Option<Tap>,
}

/// The fingerprint's view of the wire: a hash per path, and losses.
struct Tap {
    wire: [Hash; 2],
    random: Random,
}

impl Memory {
    fn new(sends: Sends) -> Self {
        Self {
            now: Instant::ZERO,
            sends,
            lanes: [(); 2].map(|()| Lane {
                bytes: vec![0; 256 * MAX_DATAGRAM],
                queue: Vec::with_capacity(256),
                next: 0,
            }),
            datagrams: 0,
            tap: None,
        }
    }

    /// Writes one packet of each flow into each lane, for [`Self::replay`].
    fn load(&mut self, flows: &[FlowTx]) {
        for (lane, path) in self.lanes.iter_mut().zip([Path::A, Path::B]) {
            for (flow, slot) in flows.iter().zip(lane.bytes.chunks_mut(MAX_DATAGRAM)) {
                let header = MediaHeader {
                    path,
                    generation: flow.generation,
                    flow: flow.id,
                    timestamp: MediaTime(0),
                };
                let sources: Vec<u16> = flow.channels.iter().map(|c| c.channel).collect();
                let count = u16::try_from(sources.len()).expect("the frame rule");
                let len = MEDIA_HEADER_LEN + flow.packet_time.payload_len(count);
                slot[..MEDIA_HEADER_LEN].copy_from_slice(&header.encode());
                let payload = &mut slot[MEDIA_HEADER_LEN..len];
                pack_test_pattern(flow.packet_time, &sources, MediaTime(0), payload)
                    .expect("a payload of the shape");
                lane.queue.push((len, Instant::ZERO));
            }
            lane.next = lane.queue.len();
        }
    }

    /// Delivers the loaded packets again, with timestamp `time`.
    fn replay(&mut self, time: MediaTime) {
        for lane in &mut self.lanes {
            lane.next = 0;
            for ((_, at), slot) in lane
                .queue
                .iter_mut()
                .zip(lane.bytes.chunks_mut(MAX_DATAGRAM))
            {
                *at = self.now;
                slot[8..16].copy_from_slice(&time.0.to_be_bytes());
            }
        }
    }
}

impl Net for Memory {
    fn interfaces(&self) -> Interfaces {
        interfaces()
    }

    fn link_up(&self, _: Path) -> bool {
        true
    }

    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError> {
        Ok(SocketId(u32::from(spec.at == BindAt::Path(Path::B))))
    }

    fn bind_with_mapping(&mut self, spec: &BindSpec, _: &PtpClock) -> Result<SocketId, NetError> {
        self.bind(spec)
    }

    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError> {
        Ok(SocketAddrV4::new(ADDRESSES[socket.0 as usize], PORT))
    }

    fn close(&mut self, _: SocketId) {}

    fn send(
        &mut self,
        socket: SocketId,
        to: SocketAddrV4,
        datagram: &[u8],
    ) -> Result<Instant, NetError> {
        self.datagrams += 1;
        black_box(datagram);
        if let Some(tap) = &mut self.tap {
            let wire = &mut tap.wire[socket.0 as usize];
            wire.bytes(&to.ip().octets());
            wire.bytes(&to.port().to_be_bytes());
            wire.bytes(datagram);
            if tap.random.below(8) == 0 {
                return Ok(self.now);
            }
        }
        if self.sends == Sends::Loop {
            let lane = &mut self.lanes[socket.0 as usize];
            let first = lane.queue.len() * MAX_DATAGRAM;
            lane.bytes[first..first + datagram.len()].copy_from_slice(datagram);
            lane.queue.push((datagram.len(), self.now));
        }
        Ok(self.now)
    }

    fn recv_until(
        &mut self,
        socket: SocketId,
        buf: &mut [u8],
        until: Instant,
    ) -> Result<Option<Received>, NetError> {
        let mut taken = None;
        let mut unused = [0; 0];
        self.recv_until_with(socket, &mut unused, until, &mut |received, bytes| {
            buf[..bytes.len()].copy_from_slice(bytes);
            taken = Some(*received);
        })?;
        Ok(taken)
    }

    fn recv_until_with(
        &mut self,
        socket: SocketId,
        _: &mut [u8],
        until: Instant,
        take: &mut dyn FnMut(&Received, &[u8]),
    ) -> Result<bool, NetError> {
        let lane = &mut self.lanes[socket.0 as usize];
        let Some(&(len, at)) = lane.queue.get(lane.next).filter(|(_, at)| *at <= until) else {
            if self.sends == Sends::Loop && lane.next == lane.queue.len() {
                lane.queue.clear();
                lane.next = 0;
            }
            return Ok(false);
        };
        let first = lane.next * MAX_DATAGRAM;
        lane.next += 1;
        let received = Received {
            len,
            from: SocketAddrV4::new(ADDRESSES[0], PORT),
            at,
            path: None,
            dscp: None,
            mapping: None,
        };
        take(&received, &lane.bytes[first..first + len]);
        Ok(true)
    }

    fn join(&mut self, _: SocketId, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn leave(&mut self, _: SocketId, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn memberships(&mut self, _: SocketId, _: usize) -> Result<Box<dyn Memberships>, NetError> {
        Ok(Box::new(NoGroups))
    }

    fn set_dscp(&mut self, _: SocketId, _: Dscp) -> Result<(), NetError> {
        Ok(())
    }

    fn set_multicast_ttl(&mut self, _: SocketId, _: NonZeroU8) -> Result<(), NetError> {
        Ok(())
    }
}

#[derive(Debug)]
struct NoGroups;

impl Memberships for NoGroups {
    fn join(&mut self, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }

    fn leave(&mut self, _: Ipv4Addr) -> Result<(), NetError> {
        Ok(())
    }
}

fn interfaces() -> Interfaces {
    let [a, b] = ADDRESSES.map(|address| Interface { address, prefix: 8 });
    Interfaces { a, b: Some(b) }
}

// `cycle`: the host cycle in virtual time.

/// Every mode and channel count, or one mode, or one mode and count.
fn cycle(only: Option<&String>, count: u32) {
    println!(
        "mode\trate\tchannels\tdatagrams\tmin ns/cycle\tmedian ns/cycle\tns/datagram\tns/sample"
    );
    for rate in [SampleRate::Hz48000, SampleRate::Hz96000] {
        for channels in CHANNELS {
            if count != 0 && count != u32::from(channels) {
                continue;
            }
            for mode in ["idle", "tx", "rx", "loop", "bridge"] {
                if only.is_some_and(|only| only != mode) {
                    continue;
                }
                run_cycles(mode, rate, channels);
            }
        }
    }
}

fn run_cycles(mode: &str, rate: SampleRate, channels: u16) {
    let (tx, rx) = flows(channels, rate);
    let both_ways = matches!(mode, "loop" | "bridge");
    let mut net = Memory::new(if both_ways { Sends::Loop } else { Sends::Drop });
    let mut app: Box<dyn AudioApp> = Box::new(Silence);
    let mut port = None;
    if mode == "bridge" {
        let side = |position| Some(BridgeEndpoint { position, channels });
        let (network, sound_card) = bridge(side(1), side(0), 256);
        app = Box::new(network);
        port = sound_card.capture.zip(sound_card.playback);
    }
    let endpoints = vec![
        endpoint(SOURCE, EndpointKind::Source, channels),
        endpoint(SINK, EndpointKind::Sink, channels),
    ];
    let mut device = Device::new(&mut net, Instant::ZERO, rate, endpoints, app);
    let tx_half = if both_ways || mode == "tx" {
        &tx[..]
    } else {
        &[]
    };
    let rx_half = if both_ways || mode == "rx" {
        &rx[..]
    } else {
        &[]
    };
    let committed = table(rate, tx_half.to_vec(), rx_half.to_vec());
    device
        .handle
        .commit(&committed, MediaTime(0))
        .expect("a valid table");
    if mode == "rx" {
        net.load(&tx);
    }

    let mut time = 1_790_000_000 * u64::from(rate.hz());
    let mut audio = vec![0x12_3456; 12 * usize::from(channels)];
    let mut batches = Vec::with_capacity(BATCHES);
    let mut datagrams = 0;
    for batch in 0..=BATCHES {
        net.datagrams = 0;
        let start = std::time::Instant::now();
        for _ in 0..BATCH_CYCLES {
            if let Some((_, playback)) = &port {
                playback.write(MediaTime(time), &audio);
            }
            let now = net.now;
            net.now = device.driver.poll(now, &mut net).expect("media runs");
            if let Some((capture, _)) = &port {
                capture.read(MediaTime(time), &mut audio);
            }
            if mode == "rx" {
                net.replay(MediaTime(time));
                datagrams += 2 * tx.len() as u64;
            }
            time += 12;
        }
        let nanos = start.elapsed().as_nanos();
        // The first batch commits the table and warms the caches.
        if batch > 0 {
            batches.push(nanos);
        }
        // One report per second waits for the control thread.
        let _ = device.handle.stats();
        datagrams += net.datagrams;
    }
    batches.sort_unstable();
    let per_cycle = |nanos: u128| nanos as f64 / f64::from(BATCH_CYCLES);
    let (min, median) = (per_cycle(batches[0]), per_cycle(batches[BATCHES / 2]));
    let datagrams = datagrams as f64 / f64::from(BATCH_CYCLES) / (BATCHES + 1) as f64;
    println!(
        "{mode}\t{}\t{channels}\t{datagrams:.0}\t{min:.0}\t{median:.0}\t{:.1}\t{:.3}",
        rate.hz(),
        if datagrams > 0.5 {
            median / datagrams.round()
        } else {
            0.0
        },
        median / f64::from(12 * u32::from(channels)),
    );
}

// `udp`: the host cycle on loopback sockets.

/// The OS clock, slowed down.
struct SlowClock {
    clock: SystemClock,
    factor: u32,
}

impl Clock for SlowClock {
    fn now(&self) -> Instant {
        Instant::from_nanos(self.clock.now().as_nanos() / u64::from(self.factor))
    }

    fn utc(&self) -> Duration {
        self.clock.utc()
    }
}

/// Counts the cycles, and sends silence.
struct Cycles(Arc<AtomicU64>);

impl AudioApp for Cycles {
    fn process(&mut self, _: &mut Block<'_>) {
        self.0.fetch_add(1, Ordering::Relaxed);
    }
}

fn udp(channels: u16, rate: SampleRate, run: Duration, factor: u32) {
    let clock = Arc::new(SlowClock {
        clock: SystemClock::new(),
        factor,
    });
    let waker = Waker::noop().clone();
    let mut net = UdpNet::new(clock.clone(), interfaces(), waker);
    let endpoints = vec![
        endpoint(SOURCE, EndpointKind::Source, channels),
        endpoint(SINK, EndpointKind::Sink, channels),
    ];
    let cycles = Arc::new(AtomicU64::new(0));
    let app = Box::new(Cycles(Arc::clone(&cycles)));
    let mut device = Device::new(&mut net, clock.now(), rate, endpoints, app);
    let (tx, rx) = flows(channels, rate);
    let datagrams = 2 * tx.len() as u64;
    device
        .handle
        .commit(&table(rate, tx, rx), MediaTime(0))
        .expect("a valid table");

    let mut before = None;
    let mut stats: Option<MediaStats> = None;
    let start = std::time::Instant::now();
    let warm = Duration::from_millis(500);
    while start.elapsed() < warm + run {
        if before.is_none() && start.elapsed() >= warm {
            before = Some((thread_nanos(), cycles.load(Ordering::Relaxed)));
        }
        let now = clock.now();
        let deadline = device.driver.poll(now, &mut net).expect("media runs");
        stats = device.handle.stats().or(stats);
        std::thread::sleep(deadline.saturating_since(clock.now()) * factor);
    }
    let (before, first) = before.expect("a run longer than the warm-up");
    let ran = cycles.load(Ordering::Relaxed) - first;
    let sent = (ran * datagrams) as f64;
    let mut total = 0;
    for (id, (name, nanos)) in thread_nanos() {
        let nanos = nanos - before.get(&id).map_or(0, |(_, nanos)| *nanos);
        total += nanos;
        println!("{name}\t{:.0} ns/datagram", nanos as f64 / sent);
    }
    println!(
        "total\t{:.0} ns/datagram\t{:.1} us/cycle\t{ran} cycles",
        total as f64 / sent,
        total as f64 / ran as f64 / 1_000.0,
    );
    let Some(stats) = stats else {
        println!("no report: run longer");
        return;
    };
    let sum = |value: fn(&tunnel_types::RxStats) -> u64| stats.rx.iter().map(value).sum::<u64>();
    println!(
        "received {}\tduplicate {}\tlate {}\tlost {}\tsend errors {}\tmargin {:?} us",
        sum(|flow| flow.received),
        sum(|flow| flow.duplicate),
        sum(|flow| flow.late),
        sum(|flow| flow.lost),
        stats.send_errors,
        stats.rx.iter().filter_map(|flow| flow.margin_us).min(),
    );
}

/// The name and CPU time of each thread of this process.
fn thread_nanos() -> BTreeMap<String, (String, u64)> {
    std::fs::read_dir("/proc/self/task")
        .expect("Linux")
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            let name = std::fs::read_to_string(path.join("comm")).ok()?;
            let times = std::fs::read_to_string(path.join("schedstat")).ok()?;
            let nanos = times.split_whitespace().next()?.parse().ok()?;
            let id = path.file_name()?.to_string_lossy().into_owned();
            Some((id, (name.trim().to_owned(), nanos)))
        })
        .collect()
}

// `fingerprint`.

/// FNV-1a.
#[derive(Clone, Copy)]
struct Hash(u64);

impl Hash {
    const NEW: Self = Self(0xcbf2_9ce4_8422_2325);

    fn bytes(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 = (self.0 ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3);
        }
    }
}

/// `SplitMix64`.
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }
}

/// Hashes what it gets, and sends random samples: most of them 24-bit, some
/// outside the range, which the driver clips. Withholds some cycles.
struct Noise {
    random: Random,
    heard: Arc<Mutex<Hash>>,
    blocks: Arc<AtomicU64>,
}

impl AudioApp for Noise {
    fn process(&mut self, block: &mut Block<'_>) {
        let mut heard = self.heard.lock().expect("one thread");
        heard.bytes(&block.time().0.to_le_bytes());
        for channel in 0.. {
            let Some(samples) = block.sink(1, channel) else {
                break;
            };
            for sample in samples {
                heard.bytes(&sample.to_le_bytes());
            }
        }
        for channel in 0.. {
            let Some(samples) = block.source(0, channel) else {
                break;
            };
            for sample in samples {
                let word = self.random.next();
                let value = (word as u32).cast_signed();
                *sample = if word >> 60 == 0 { value } else { value >> 8 };
            }
        }
        if self.random.below(16) == 0 {
            block.withhold();
        }
        self.blocks.fetch_add(1, Ordering::Relaxed);
    }
}

/// A random table: each flow has its own packet time and channels, some of
/// them not declared (they send zeros).
fn random_table(random: &mut Random, rate: SampleRate, generation: u16) -> DeviceTable {
    let mut first = 0;
    let (tx, rx) = (1..=1 + random.below(4))
        .map(|id| {
            let packet_time = PacketTime::ALL[random.below(4) as usize];
            let most = u64::from(packet_time.max_channels());
            let count = if random.below(3) == 0 {
                most
            } else {
                1 + random.below(most)
            };
            let start = random.below(700 - count);
            // An odd step visits every channel of the run once.
            let channels = (0..count).map(|c| {
                let shuffled = if count % 7 == 0 { c } else { c * 7 % count };
                channel(SOURCE, (start + shuffled) as u16)
            });
            let mut tx = tx_flow(id as u32, packet_time, channels.collect());
            tx.generation = Generation(generation);
            tx.ab = random.below(4) != 0;
            tx.protected = random.below(4) == 0;
            let rx = rx_flow(&tx, first, rate);
            first += rx.channel_count;
            (tx, rx)
        })
        .unzip();
    table(rate, tx, rx)
}

fn fingerprint() {
    for seed in 0..48 {
        let mut random = Random(seed);
        let rate = [SampleRate::Hz48000, SampleRate::Hz96000][random.below(2) as usize];
        let mut net = Memory::new(Sends::Loop);
        net.tap = Some(Tap {
            wire: [Hash::NEW; 2],
            random: Random(seed ^ 0xff),
        });
        let (heard, blocks) = (Arc::new(Mutex::new(Hash::NEW)), Arc::default());
        let app = Noise {
            random: Random(seed ^ 0xffff),
            heard: Arc::clone(&heard),
            blocks: Arc::clone(&blocks),
        };
        let endpoints = vec![
            endpoint(SOURCE, EndpointKind::Source, 600),
            endpoint(SINK, EndpointKind::Sink, 640),
        ];
        let mut device = Device::new(&mut net, Instant::ZERO, rate, endpoints, Box::new(app));
        let mut at = MediaTime(0);
        let mut stats = None;
        for generation in 0..4 {
            let committed = random_table(&mut random, rate, generation);
            device.handle.commit(&committed, at).expect("a valid table");
            let end = net.now.saturating_add(Duration::from_millis(400));
            while net.now < end {
                let now = net.now;
                net.now = device.driver.poll(now, &mut net).expect("media runs");
                stats = device.handle.stats().or(stats);
            }
            // The next table applies 5 ms after now.
            let nanos = u128::from(net.now.as_nanos()) + 5_000_000;
            let samples = nanos * u128::from(rate.hz()) / 1_000_000_000;
            let time = 1_790_000_000 * u64::from(rate.hz()) + samples as u64;
            at = MediaTime(time).commit_ceil().expect("in range");
        }
        let mut counters = Hash::NEW;
        counters.bytes(format!("{stats:?}").as_bytes());
        let wire = net.tap.as_ref().expect("set above").wire;
        println!(
            "{seed}\t{:016x}\t{:016x}\t{:016x}\t{:016x}\t{}\t{}",
            wire[0].0,
            wire[1].0,
            heard.lock().expect("one thread").0,
            counters.0,
            net.datagrams,
            blocks.load(Ordering::Relaxed),
        );
    }
}

const _: () = assert!(MAX_FRAMES == 24);
