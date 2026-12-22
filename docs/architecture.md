# Tunnel host runtime: architecture

This document describes the std runtime of Tunnel v0: how the sans-IO core
crates get time, sockets, threads and storage, how a device and a client
are built from them, and how the same code runs on real sockets and in a
deterministic simulation. The normative protocol is in `spec/` (read
`spec/README.md` first). Requirement IDs in brackets cite the spec.

Read sections 1 to 3 for the model, then the section of the part you work
on.

---

## 1. Crates

```
                    tunnel-cli (bin "tunnel")
                       |          \
                       |        tunnel-pipewire  Linux sound card: PipeWire driver nodes (unsafe driver calls)
                       |          /
                    tunnel-device          control plane, Device, Client, SimSystem, mDNS
                          |
                    tunnel-host            drivers, data plane, nets, runners, storage
                       /          \
                      |        tunnel-os         OS calls that std and socket2 lack (unsafe)
                      |
   tunnel-conformance  tunnel-core (no_std facade)
                           |
     tunnel-types  tunnel-media  tunnel-ptp  tunnel-control  tunnel-routing  tunnel-product
```

| Crate | Kind | Purpose |
| --- | --- | --- |
| tunnel-types | lib, no_std | Shared types and their CBOR: IDs, time, tables, bodies, records, error codes. |
| tunnel-media | lib, no_std | Media header, payload packing, TX flows with sender withhold, the receiver with A/B merge and the protected-group rule (03 section 9); a two-phase (prepare, install) API for the real-time thread. |
| tunnel-ptp | lib, no_std | PTP messages, BMCA, servo, the Tunnel Announce TLV, the clock state machine. |
| tunnel-control | lib, no_std | Control envelope and tag, every message, the receive procedure, request tracker, duplicate cache, chunked transfer, adoption, TXT records. |
| tunnel-routing | lib, no_std | Flow building (with protected routes), diff, latency budget, the device staging machine, the routing master (registry, client queue, transactions, release, queries, preflight, protected groups and the switch command). |
| tunnel-product | lib, no_std | The product channel. |
| tunnel-core | lib, no_std | Re-exports the six crates above. Builds for `thumbv7em-none-eabihf` and `armv7a-none-eabi`. |
| tunnel-host | lib, std | The driver model, `UdpNet` and `SimNet`, the thread runner and the simulation scheduler, the software PTP clock, storage, the PTP, media and product drivers, the app audio API and its bridge for sound cards. |
| tunnel-os | lib, std | The OS calls that std and socket2 do not wrap: Don't Fragment ([WIRE-01]), and on Windows the high-resolution waitable timer and MMCSS "Pro Audio" ([PROF-35]). One of two crates outside `unsafe_code = forbid`; each `unsafe` block states why it is sound. |
| tunnel-device | lib, std | The control driver (device agent and master runtime), device assembly, `Device`, `Client`, `SimSystem`, mDNS discovery. |
| tunnel-pipewire | lib, std, Linux only | The Linux sound card (09 section 5.5): two PipeWire nodes that a pacing thread drives on Tunnel media time (section 14). The other crate outside `unsafe_code = forbid`, for the PipeWire driver calls that the safe bindings lack. |
| tunnel-cli | bin `tunnel` | Run a host device; create a system; identify, discover, adopt, release, route, set-active, handover, backup, list, telemetry, system-config, route-policy, preflight. |
| tunnel-conformance | lib + bin `tunnel-vectors` | The test vector generator (`spec/vectors/README.md`) and its tests. |

The core crates are sans-IO: each state machine takes events with the
current time and gives actions, and each machine with a timer has a
`next_deadline` query. They take random values from the caller.

---

## 2. The driver model

Every runtime component is a **driver** (`tunnel_host::driver`):

```rust
pub trait Driver: Send {
    fn poll(&mut self, now: Instant, net: &mut dyn Net) -> Option<Instant>;
}
pub enum DriverClass { Normal, Realtime }
```

- `now` is the host's monotonic time (`tunnel_types::Instant`). Every
  sans-IO timer uses it. PTP time is a mapping from it (section 5).
- `net` is the driver's network view. The driver binds its sockets on that
  view at construction; the runner keeps the driver and the view together
  for life.
- The return value is the next deadline; `None` means "only a wake-up".
- The runner polls at the deadline, or earlier when the driver's `Waker`
  is woken: a datagram arrived on a socket bound with `wake: true`, or a
  `Mailbox` sent to the driver. A poll has no stated cause: the driver
  checks all its inputs and timers each time. A poll never blocks.

The same driver code runs in two ways:

| | Production | Simulation |
| --- | --- | --- |
| Runner | `runtime::thread::ThreadRuntime`: one thread per driver | `runtime::sim::Scheduler`: one thread, every driver of every host |
| Net | `net::udp::UdpNet`: socket2 sockets | `net::sim::SimHost`: a view of `net::sim::SimNet` |
| Time | `clock::SystemClock` | virtual time, per-host `HostClock` (offset, drift) |
| Waker | unparks the driver's thread | marks the driver ready in the scheduler |
| Random | `random::OsRandom` | `random::SeededRandom`, one stream per call |
| Store | `store::FileStore` | `store::MemoryStore` (survives a simulated power cycle) |
| Discovery | `discovery::MdnsDiscovery` (tunnel-device) | `discovery::SimDiscoveryHub` (tunnel-device) |

### 2.1 The Runtime trait (`tunnel_host::runtime`)

```rust
pub struct WorkerId(pub u32);
pub struct WorkerSpec { pub name: &'static str, pub class: DriverClass }
pub struct Worker<N> { pub waker: Waker, pub net: N, /* id, spec */ }
pub enum RuntimeError { Net(NetError), Spawn(io::Error), UnknownWorker(WorkerId) }

pub trait Runtime {
    type Net: Net + 'static;
    fn clock(&self) -> Arc<dyn Clock>;
    fn random(&mut self) -> Box<dyn Random>;
    fn worker(&mut self, spec: WorkerSpec) -> Result<Worker<Self::Net>, RuntimeError>;
    fn start(&mut self, worker: Worker<Self::Net>, driver: Box<dyn Driver>) -> Result<(), RuntimeError>;
    fn stop(&mut self, worker: WorkerId);
}
```

Assembly takes two steps, because drivers need each other's wakers:

1. `worker()` for each driver: its waker and its network view.
2. Make the channels with those wakers; make each driver on its worker's
   `net`; `start()` each worker with its driver.

tunnel-device assembles a device once, generic over `R: Runtime`
(section 6). Production passes a `ThreadRuntime`; the simulation passes
`scheduler.host(host_id)` (a `SimRuntime<'_>`).

---

## 3. Seams between tunnel-host and tunnel-device

### 3.1 Clock

```rust
pub trait Clock: Send + Sync {
    fn now(&self) -> Instant;   // monotonic, never goes back
    fn utc(&self) -> Duration;  // UTC since the Unix epoch; for SetFromRealTimeClock only
}
pub struct SystemClock;         // SystemClock::new(): Instant::ZERO is "now"
```

The PTP driver turns `utc()` into PTP time by adding the TAI − UTC offset
(`ClockConfig::utc_offset`, 37 s).

### 3.2 Software PTP clock (`ptp_clock`)

```rust
pub struct ClockMapping { pub mono: Instant, pub ptp_nanos: u64, pub rate_ppt: i64, pub valid: bool, pub steps: u32 }
impl ClockMapping {
    pub fn ptp(&self, mono: Instant) -> Option<PtpTimestamp>;           // defined also while !valid
    pub fn mono(&self, ptp: PtpTimestamp) -> Option<Instant>;           // earliest mono with ptp(mono) >= ptp
    pub fn media(&self, mono: Instant, rate: SampleRate) -> Option<MediaTime>;
    pub fn mono_at(&self, media: MediaTime, rate: SampleRate) -> Option<Instant>;
}
pub struct PtpClock;        // Clone; fn mapping(&self) -> ClockMapping (two seqlock slots: never waits for the writer, no allocation)
pub struct PtpClockWriter;  // owned by the PTP driver only: step, set_frequency, set_time, set_valid
```

- `rate_ppt` is the absolute correction against the monotonic clock (the
  servo's `FrequencyAdjust`), not a delta.
- `steps` changes on every step: a reader that sees a new value discards
  buffered media and restarts TX flows ([TIME-36]).
- `valid` gates media ([TIME-37]).
- The writer fills the slot that readers do not use, then makes it
  current. A reader reads again only after the writer finished a whole
  publish, so the network thread never waits for a writer that was
  preempted in the middle of one ([PROF-36]).
- The control driver builds `tunnel_routing::Now { mono, media }` with
  `clock.mapping().media(now, rate)`.

### 3.3 Net

```rust
pub const MAX_DATAGRAM: usize = 1472;
pub struct Interfaces { pub a: Interface, pub b: Option<Interface> }
pub enum BindAt { Path(Path), Loopback }
pub struct BindSpec { pub at: BindAt, pub port: u16 /*0 = any*/, pub dscp: Dscp, pub multicast_ttl: NonZeroU8, pub dont_fragment: bool, pub wake: bool, pub precise: bool }
pub struct Received { pub len: usize, pub from: SocketAddrV4, pub at: Instant, pub path: Option<Path>, pub dscp: Option<Dscp> }
pub trait Net {
    fn interfaces(&self) -> Interfaces;
    fn link_up(&self, path: Path) -> bool;
    fn bind(&mut self, spec: &BindSpec) -> Result<SocketId, NetError>;
    fn local_addr(&self, socket: SocketId) -> Result<SocketAddrV4, NetError>;
    fn close(&mut self, socket: SocketId);
    fn send(&mut self, socket: SocketId, to: SocketAddrV4, datagram: &[u8]) -> Result<Instant /*tx timestamp*/, NetError>;
    fn recv(&mut self, socket: SocketId, buf: &mut [u8]) -> Result<Option<Received>, NetError>;  // recv_until(.., Instant::MAX)
    fn recv_until(&mut self, socket: SocketId, buf: &mut [u8], until: Instant) -> Result<Option<Received>, NetError>;
    fn join(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError>;
    fn leave(&mut self, socket: SocketId, group: Ipv4Addr) -> Result<(), NetError>;
    fn memberships(&mut self, socket: SocketId, groups: usize) -> Result<Box<dyn Memberships>, NetError>;
    fn set_dscp(&mut self, socket: SocketId, dscp: Dscp) -> Result<(), NetError>;
    fn set_multicast_ttl(&mut self, socket: SocketId, ttl: NonZeroU8) -> Result<(), NetError>;
}
pub trait Memberships: Send {   // used from another thread than the net's
    fn join(&mut self, group: Ipv4Addr) -> Result<(), NetError>;
    fn leave(&mut self, group: Ipv4Addr) -> Result<(), NetError>;
}
```

- Nothing blocks. `recv` gives `None` when no datagram waits.
  `recv_until` gives only a datagram that arrived at or before `until`;
  the network thread reads with the cycle start (section 8).
- `memberships` gives a handle that joins and leaves groups of one socket
  on its caller's thread: `UdpNet` makes the group socket, its reader and
  the IGMP join there and hands the reader to the net's thread through a
  wait-free ring, which the next `recv` of the socket takes ([PROF-36]).
- `dont_fragment` sets DF through `tunnel_os::set_dont_fragment`
  ([WIRE-01]): `IP_MTU_DISCOVER` = `IP_PMTUDISC_DO` on Linux,
  `IP_DONTFRAG` on macOS, `IP_DONTFRAGMENT` on Windows. A socket that
  cannot set it does not bind. Media sockets ask for it.
- `precise` marks the sockets whose receive timestamps matter (media, PTP
  event): `UdpNet` runs their readers at raised priority, below the
  network thread (section 9). Other readers run at normal priority.
- `send` returns the software transmit timestamp ([PROF-34]): two-step
  Sync and `Delay_Req` t3 use it.
- `Received::at` is the software receive timestamp in the host's monotonic
  clock. Drivers convert it to PTP time with the mapping.
- Unicast TTL is 64; multicast uses `multicast_ttl`. Multicast loop is off.
- A send error is per datagram: count it and go on.
- `send_in_run` and `flush`: a net may hold consecutive datagrams to one
  address until the flush. `UdpNet` does it for media sockets on Linux and
  sends the run with one `UDP_SEGMENT` call: the kernel's walk to the
  interface, not the system call, is most of the cost of a send. Each
  datagram stays a datagram of its own with the same UDP payload; only its
  IPv4 identification, which has no meaning with Don't Fragment, counts up.
  An interface that refuses segments gets one send per datagram. The media
  driver flushes in the cycle that packed the datagrams. A multicast flow
  has its own group, so it makes no run with other flows.

### 3.4 Store and records

```rust
pub enum StoreKey { DeviceId, Membership, SystemKey, Clock, AcceptedEpoch, Table, LastMaster, MasterList }
pub trait Store: Send + Sync {
    fn load(&self, key) -> Result<Option<Vec<u8>>, StoreError>;
    fn save(&self, key, value: &[u8]) -> Result<(), StoreError>;          // atomic ([PROF-20])
    fn update(&self, key, change: &mut Update<'_>) -> Result<(), StoreError>; // read-modify-write, serialised
    fn erase(&self, key) -> Result<(), StoreError>;                       // zero, then delete ([PROF-27])
}
FileStore::open(dir)   // dir 0700 (set when it is looser), files 0600 made new (no symlink is followed), SHA-256 check value per file
MemoryStore::new()     // clones share; survives simulated power cycles

pub fn load<R: Record>(store: &dyn Store) -> Result<Option<R>, StoreError>;  // bad bytes -> Corrupt; bytes wiped after
pub fn save<R: Record>(store: &dyn Store, record: &R) -> Result<(), StoreError>;  // bytes wiped after
pub fn raise_accepted_epoch(store: &dyn Store, epoch: Epoch) -> Result<(), StoreError>; // never lowers E_acc
pub fn wipe_membership(store: &dyn Store) -> Result<(), StoreError>;  // DISC-35: keeps DeviceId and MasterList
```

| Record | Writer |
| --- | --- |
| `DeviceId` | assembly, once ([DISC-08]) |
| `Membership`, `SystemKey` | control driver: before `CreateSystemReply` / `AdoptDone` ([PROF-22], [DISC-23]) |
| `StoredClock` | PTP driver, for every `Output::Store`, before later outputs |
| `AcceptedEpoch` | PTP driver on `Authority::Start`/`NewEpoch` (before the first established Announce, [ROUTE-11]); control driver on `DeviceOutput::StoreAcceptedEpoch` and `MasterAction::StoreEpoch`; both through `raise_accepted_epoch` |
| `DeviceTable` | control driver, at each swap, and after `PtpEvent::Stored` changes the role |
| `LastMaster` | control driver ([DISC-13]) |
| `MasterList` | control driver, from `DeviceConfig::master_addresses` ([DISC-12]) |

The table is restored with `tunnel_routing::table::restore_table` (it
applies [PROF-24] and [TIME-19]). A corrupt membership means "start
unadopted" ([PROF-24]).

### 3.5 Random and channels

```rust
pub trait Random: Send { fn fill(&mut self, bytes: &mut [u8]); }
impl dyn Random + '_ { pub fn array<const N: usize>(&mut self) -> [u8; N]; }
pub struct OsRandom;       // getrandom
pub struct SeededRandom;   // simulation only, NOT secure

pub struct Mailbox<T>;     // Clone; send(&self, item) -> bool (wakes the receiver)
pub struct Inbox<T>;       // try_recv; recv_timeout (app threads only)
pub fn channel<T>(wake: Waker) -> (Mailbox<T>, Inbox<T>);
```

Every random value in a driver comes from its `Box<dyn Random>`, never from
a global, so a simulation run repeats. The network thread never uses the
channels (section 9).

### 3.6 PTP seam (`ptp::messages`)

```rust
pub enum PtpCommand {
    Start { config: ClockConfig, stored: StoredClock },   // boot (row 4) or after adoption (row 1)
    CreateSystem { config: ClockConfig, priority2: u8 },  // row 2
    Stop,                                                 // release: no machine, clock not valid
    SetClockRole(ClockRole),                              // committed [5, clock-role], at T
    SetSystemConfig(SystemConfig),                        // committed config: keys 3, 6, 7
    NoteDeviceEpoch(Epoch),                               // [ROUTE-12]
    TakeStatus,                                           // answered by PtpEvent::Status
}
pub enum PtpEvent {
    Authority(Authority),                 // E_s and E_acc already stored
    Grandmaster(Option<Grandmaster>),
    State(ClockState),
    Stored(StoredClock),                  // already persisted
    ForeignAnnounce(ForeignAnnounce),     // PF-2 input
    Status(Option<PtpStatus>),            // None while no machine runs
    NotMasterCapable,
    RoleRejected(ClockRole),              // [TIME-17]
}
impl PtpDriver { pub fn new(net: &mut dyn Net, setup: PtpSetup) -> Result<Self, NetError>; }
```

### 3.7 Media seam (`media::types`, `media::handle`)

```rust
pub struct MediaConfig { pub port: u16, pub endpoints: Vec<EndpointDecl>, pub max_tx_flows: u16, pub max_rx_flows: u16 }
pub struct MediaStats {
    pub rx: Vec<RxStats>, pub counters: DeviceCounters, pub cycle: Option<PacketTime>, pub max_lateness: Duration,
    pub send_errors: u64,        // media datagrams the network did not take, since start
    pub garbage_overruns: u64,   // objects freed on the network thread: the return ring was full
}
pub enum MediaError { NotStarted, Busy, Layout(FlowError) }

impl MediaDriver {
    pub fn new(net: &mut dyn Net, waker: Waker, config: MediaConfig, clock: PtpClock, app: Box<dyn AudioApp>)
        -> Result<(MediaDriver, MediaHandle), NetError>;
}
impl MediaHandle {   // control thread
    pub fn start(&mut self, rate: SampleRate) -> Result<(), MediaError>;
    pub fn stop(&mut self);
    pub fn commit(&mut self, table: &DeviceTable, at: MediaTime) -> Result<(), MediaError>;
    pub fn join(&mut self, path: Path, group: Ipv4Addr) -> Result<(), MediaError>;   // on this thread; retried
    pub fn leave(&mut self, path: Path, group: Ipv4Addr) -> Result<(), MediaError>;  // on this thread, at once
    pub fn joined(&self) -> impl Iterator<Item = (Path, Ipv4Addr)>;
    pub fn stats(&mut self) -> Option<MediaStats>;   // newest report, about 1 per second
    pub fn protect_switch(&mut self, group: GroupId, side: Side) -> Result<(), MediaError>; // 03 AB-31
    pub fn cuts(&mut self) -> impl Iterator<Item = (GroupId, MediaTime)>;  // self-made cuts, 03 AB-27
    pub fn protect_states(&mut self) -> &[ProtectState];                    // status key 7, 03 AB-34
}
```

Protected groups (03 section 9): the network thread decides each group
slot at the start of the cycle that presents its first sample, which is
the slot's deadline ([PROF-15]), before it presents the block
(`Receiver::decide_groups`). A self-made cut goes back through a ring of
`(group, media time)` and a state change through a ring of fixed-size
snapshots (`ProtectSnapshot`, 64 groups); both wake the control driver
through `MediaConfig::cut_waker`, so its `ProtectReport` leaves at once
and `DeviceStatus::protection` shows the split-mix alarm 1 s after the
cut. Each telemetry report pushes a snapshot too, in case a change found
the ring full. `protect_switch` reaches the network thread at its next
cycle; the receiver cuts at the first group slot decided after it.

Group joins and leaves run on the control thread through the
`Memberships` of each media socket; the network thread never makes a
group socket or sends IGMP ([PROF-36]). A join that the OS refuses stays
wanted and is tried again at each later call of the handle. `start` and
`stop` leave every group.

`commit` prepares each new RX map with `PreparedRx::after(previous
table)`: an entry whose sink a flow of the previous table presented with a
larger L waits until T + that L ([WIRE-27]), so presentation needs no
search across flows.

The RX buffer limit of both sides is
`tunnel_routing::table::required_rx_buffer(rate)` (240 at 96 kHz, 144 at
48 kHz); the control driver gives the same value to
`DeviceContext::rx_buffer_samples`.

**When the control driver calls `commit`:** once per transaction, when the
device accepts the Commit: on `CommitReply::Wait` with
`DeviceRouting::pending_commit()`, and on `CommitReply::Ack { late: true }`
with `DeviceRouting::table()`. At boot: the restored table with
`MediaTime(0)` ([ROUTE-32] step 2). Not on `DeviceOutput::Commit`: that
output comes at T, and tunnel-media selects RX maps by timestamp, so they
must be in place before T ([ROUTE-53], [WIRE-26]).

### 3.8 Product seam (`product::messages`, `product::port`)

```rust
pub enum ProductCommand {
    Start { config: tunnel_product::Config, dscp: Dscp, rate: SampleRate }, // new channel; app handlers carry over
    Stop,                                                       // queued/in-flight fail with `released`
    SetEndpointActive { endpoint: EndpointId, active: bool, at: MediaTime },  // applied when PTP reaches `at`
    LookupResult { endpoint: EndpointId, result: LookupResult },
    SetDscp { dscp: Dscp, at: MediaTime },
}
pub struct Lookup { pub endpoint: EndpointId }   // product driver -> control driver
pub fn wire(product: Waker, control: Waker) -> (ProductControlEnds, ProductDriverEnds, ProductPort);
impl ProductDriver { pub fn new(net: &mut dyn Net, port: u16, ends: ProductDriverEnds, clock: PtpClock, random: Box<dyn Random>) -> Result<Self, NetError>; }
```

`rate` is the system rate: the driver turns each commit time `at` into PTP
time with it. Changes wait only while a channel runs; `Start` and `Stop`
drop them. Port handles are not channel handles: the driver maps channel
handles to port handles per channel (a new channel at each adoption
restarts its own numbering).

### 3.9 App audio API (`audio`)

```rust
pub const MAX_FRAMES: usize = 24;
pub const FULL_SCALE: f32 = 8_388_608.0;
pub trait AudioApp: Send { fn process(&mut self, block: &mut Block<'_>); }   // real-time rules apply (section 10)
impl Block<'_> {
    pub const fn time(&self) -> MediaTime;     // c
    pub const fn frames(&self) -> usize;       // B
    pub fn sink(&self, endpoint: usize, channel: u16) -> Option<&[i32]>;          // presented at c..c+B-1
    pub fn source(&mut self, endpoint: usize, channel: u16) -> Option<&mut [i32]>; // timestamps c..c+B-1; starts zeroed
    pub const fn withhold(&mut self);          // this cycle is not rendered (03 AB-25, [PROF-59])
    pub const fn is_withheld(&self) -> bool;
}
pub fn to_f32(samples: &[i32], out: &mut [f32]);
pub fn from_f32(samples: &[f32], out: &mut [i32]);   // rounds, clips, NaN -> 0
```

`endpoint` is the position in `DeviceConfig::endpoints`. Samples are `i32`
holding 24-bit values. `withhold` is sender withhold: the device sends no
packet of a protected TX flow (`flow-tx` key 7) that holds a sample of the
cycle, on either path, and every other packet. A packet of N > B samples
is withheld when any of its cycles is. It sets a flag only. Example apps (`audio::apps`): `Silence`,
`Loopback::new(sink, source)`, `TestPattern::new(source, marker)` (pattern,
or the [CONF-08] impulse), `Recorder::new(sink, channels, blocks)`.

An app with its own audio thread (a sound card) uses `audio::bridge`:

```rust
pub struct BridgeEndpoint { pub position: usize, pub channels: u16 }
pub fn bridge(capture: Option<BridgeEndpoint>, playback: Option<BridgeEndpoint>, frames: usize) -> (BridgeApp, BridgePort);
impl AudioApp for BridgeApp { .. }      // the network thread's side
pub struct BridgePort { pub capture: Option<CaptureReader>, pub playback: Option<PlaybackWriter>, pub counters: BridgeCounters }
impl CaptureReader  { pub fn read(&self, at: MediaTime, out: &mut [i32]) -> u64; }   // frames that were not there
impl PlaybackWriter { pub fn write(&self, at: MediaTime, samples: &[i32]); }
```

Each direction is a ring of interleaved frames indexed by media time, one
writer and one reader: the two threads share no read or write position.
`BridgeApp` writes the capture endpoint (a device sink) at the cycle's
presentation times c to c + B − 1, and fills the playback endpoint (a
device source) from the frames at the cycle's media timestamps. The app's
thread reads and writes whatever media times its own cycle covers. A frame
that is not in the ring reads as zero and is counted (`BridgeStats`). The
writer starts a new run when a write does not continue the last one (a
sequence lock on the run start), and publishes a claim before it
overwrites, so a reader never takes a frame of an old run or a torn
frame. The samples are `AtomicI32` with relaxed access: no lock, no
allocation, no system call ([PROF-36]).

### 3.10 Simulated network and scheduler

```rust
pub struct HostClock { pub offset: Duration, pub drift_ppb: i32, pub utc: Duration }
pub struct HostSpec { pub name: String, pub interfaces: Interfaces, pub clock: HostClock }
pub struct Impairment { pub latency, pub jitter: Duration, pub loss_ppm, pub duplicate_ppm, pub reorder_ppm: u32, pub reorder_delay: Duration }
pub enum Verdict { Deliver, Drop, Delay(Duration) }
pub type Filter = Box<dyn FnMut(&SimPacket) -> Verdict + Send>;
impl SimNet {   // Clone handle
    pub fn new(seed: u64) -> Self; pub fn now(&self) -> Instant;
    pub fn add_host(&self, spec: HostSpec) -> HostId; pub fn clock(&self, host: HostId) -> Arc<dyn Clock>;
    pub fn view(&self, host: HostId, waker: Waker) -> SimHost;
    pub fn set_default(&self, Impairment); pub fn set_link(&self, from, to, path, Impairment);
    pub fn set_link_up(&self, host, path, up: bool); pub fn set_filter(&self, Option<Filter>);
    pub fn set_capture(&self, on: bool); pub fn take_capture(&self) -> Vec<SimPacket>; pub fn stats(&self) -> SimNetStats;
}
impl Scheduler {
    pub fn new(seed: u64) -> Self; pub fn net(&self) -> &SimNet; pub fn now(&self) -> Instant;
    pub fn host(&mut self, host: HostId) -> SimRuntime<'_>;      // impl Runtime<Net = SimHost>
    pub fn run_until(&mut self, until: Instant); pub fn run_for(&mut self, Duration); pub fn step(&mut self) -> Option<Instant>;
}
impl ThreadRuntime { pub fn new(interfaces: Interfaces) -> Self; pub fn diagnostics(&self) -> Vec<String>; }  // Drop stops and joins
impl UdpNet { pub fn new(clock: Arc<dyn Clock>, interfaces: Interfaces, waker: Waker) -> Self; }
```

---

## 4. tunnel-device public API

```rust
pub struct DeviceConfig { pub info: DeviceInfo, pub capabilities: Capabilities, pub interfaces: Interfaces, pub ports: Ports,
                          pub endpoints: Vec<EndpointDecl>, pub master_addresses: Vec<SocketAddrV4>, pub device_id: Option<DeviceId> }
impl DeviceConfig {
    pub fn host(name: &str, interfaces: Interfaces) -> Self;   // 09 section 5.3 profile, with protected receive (key 12)
    pub fn protected_sender(self) -> Self;                     // key 13 and not master-capable ([PROF-59])
}

pub enum Adoption { Unadopted, Adopted { system: SystemId, sample_rate: SampleRate, ptp_domain: u8 } }
pub struct DeviceStatus { pub device: DeviceId, pub adoption: Adoption, pub clock: Option<ClockState>, pub grandmaster: Option<Grandmaster>,
                          pub master: bool, pub accepted_epoch: Epoch, pub table_version: TableVersion, pub registered: bool,
                          pub links: LinkState, pub media: Option<MediaStats>,
                          pub protection: Vec<ProtectState> }        // 03 AB-34: side, armed, split mix
pub struct ProtectSwitch { pub group: GroupId, pub side: Side }      // 03 AB-32
pub enum DeviceError { Net(NetError), Store(StoreError), Runtime(RuntimeError), Discovery(DiscoveryError), Client(ClientError), NotAdopted }
impl Device {
    pub fn start(config: DeviceConfig, state_dir: &Path, app: Box<dyn AudioApp>) -> Result<Self, DeviceError>;
    pub fn id(&self) -> DeviceId; pub fn status(&self) -> DeviceStatus;
    pub fn take_product_port(&mut self) -> Option<ProductPort>;
    pub fn take_protect_switches(&mut self) -> Option<std::sync::mpsc::Receiver<ProtectSwitch>>; // 03 AB-32, once
    pub fn ptp_clock(&self) -> PtpClock; pub fn host_clock(&self) -> Arc<dyn Clock>;   // for an app with its own audio clock ([PROF-42], [PROF-47])
    pub fn client(&mut self) -> Result<Client, DeviceError>;     // acts as the device ([CTL-12])
    pub fn shutdown(self);
}

pub enum ClientIdentity { Random, Device(DeviceId) }
pub struct Credentials { pub system: SystemId, pub key: SystemKey }   // Credentials::load(state_dir)
pub struct ClientConfig { pub identity: ClientIdentity, pub credentials: Option<Credentials>, pub master: Option<SocketAddrV4> }
pub enum ClientError { NoResponse, Rejected(ErrorBody), NoMaster, NoCredentials, Timeout, Stopped, BadReply(&'static str), Net(..), Runtime(..), Discovery(..) }
pub struct Pending<T>;   // try_take(&mut self); wait(self, Duration) (production)
impl Client {
    pub fn start<R: Runtime>(runtime: &mut R, config: ClientConfig, discovery: Option<Box<dyn Discovery>>) -> Result<Self, ClientError>;
    pub fn create_system(&self, device: SocketAddrV4, rate: SampleRate, ptp_domain: Option<u8>) -> Pending<SystemId>;
    pub fn identify(&self, address: SocketAddrV4) -> Pending<IdentifyReply>;
    pub fn adopt(&self, device: DeviceId, address: SocketAddrV4) -> Pending<()>;
    pub fn release(&self, device: DeviceId) -> Pending<()>;
    pub fn route(&self, ops: Vec<RouteOp>) -> Pending<TxnReply>;
    pub fn set_active(&self, endpoint: EndpointId, device: DeviceId) -> Pending<TxnReply>;
    pub fn set_roles(&self, roles: RoleChanges) -> Pending<TxnReply>;
    pub fn set_system_config(&self, config: SystemConfig) -> Pending<TxnReply>;
    pub fn query(&self, kind: QueryKind, device: Option<DeviceId>) -> Pending<QueryValue>;
    pub fn resolve(&self, endpoint: EndpointId) -> Pending<ResolveReply>;
    pub fn run_preflight(&self, devices: Option<Vec<DeviceId>>) -> Pending<()>;
    pub fn set_protection(&self, groups: ProtectGroups) -> Pending<TxnReply>;  // [ROUTE-86]
    pub fn protect_select(&self, group: GroupId, side: Side) -> Pending<()>;   // [ROUTE-92], not a transaction
}

impl SimSystem {
    pub fn new(seed: u64) -> Self; pub fn net(&self) -> &SimNet; pub fn now(&self) -> Instant;
    pub fn add_device(&mut self, spec: SimDeviceSpec) -> Result<DeviceIndex, DeviceError>;
    pub fn status(&self, d) -> DeviceStatus; pub fn host(&self, d) -> HostId; pub fn store(&self, d) -> &MemoryStore;
    pub fn take_product_port(&mut self, d) -> Option<ProductPort>;
    pub fn power_off(&mut self, d); pub fn power_on(&mut self, d, app: Box<dyn AudioApp>) -> Result<(), DeviceError>;
    pub fn client(&mut self, on: DeviceIndex, config: ClientConfig) -> Result<Client, ClientError>;
    pub fn device_client(&mut self, d) -> Result<Client, DeviceError>;
    pub fn run_for(&mut self, Duration); pub fn run_until(&mut self, limit: Duration, done: impl FnMut(&Self) -> bool) -> bool;
    pub fn wait<T>(&mut self, pending: Pending<T>, limit: Duration) -> Result<T, ClientError>;
    pub fn create_system(&mut self, d, rate: SampleRate) -> Result<SystemId, ClientError>;
    pub fn adopt(&mut self, master: DeviceIndex, device: DeviceIndex) -> Result<(), ClientError>;  // asks again while BUSY
}
```

Every request that changes state (`adopt`, `release`, `route`,
`set_active`, `set_roles`, `set_system_config`, `run_preflight`) takes its
turn in the master's queue ([ROUTE-03]). During the master's rebuild
(about 2 s after it takes authority, also right after `create_system`) the
master answers them `BUSY` ([ROUTE-24]): a caller asks again.
`SimSystem::adopt` does so itself.

A `CreateSystem` goes to the device's loopback address, and its answer
comes back on the client's loopback socket. tunnel-control accepts that
answer ([CTL-01]): from a loopback source it takes `CreateSystem`
requests, and responses that match a `CreateSystem` of this node.

---

## 5. Time, the PTP clock and media time

- Monotonic `Instant` is the only timer clock. Each host has one (system
  clock, or a simulated `HostClock` with offset and drift).
- The PTP driver owns the only `PtpClockWriter` and maps clock actions:
  `Step { delta_ns }` → `step(now, delta_ns)`; `Frequency(adj)` →
  `set_frequency(now, adj)`; `SetFromRealTimeClock` →
  `set_time(now, utc + utc_offset)`; and after every input,
  `set_valid(machine.time_valid())`. `Stop` sets it not valid.
- Local PTP timestamps for the machine: `mapping.ptp(received.at)` and
  `mapping.ptp(send_timestamp)`; `handle_timeout(now, mapping.ptp(now))`.
- Everyone else reads `PtpClock::mapping()`. Media time is
  `mapping.media(now, rate)`; a wake-up for media time m is
  `mapping.mono_at(m, rate)`. The control driver wakes at least every
  50 ms while it waits for a media time, because the mapping can change
  before it.
- Hardware class (`PtpSetup::time = TimeBase::Hardware`, `ptp::hardware`):
  the machine's event timestamps come only from the PL MAC, through the
  table that `mac::bridge` fills (RX by path and PTP fields, TX polled for
  each sent Sync and `Delay_Req`); general messages get no timestamp. Each
  clock action also goes to the fabric clock (`FabricClock`: SEED, STEP,
  FREQUENCY, STATE; on the board `ptp::fabric::BridgeClock` through the
  register bridge `fpga/clock/ps/tunnel_clock_axi.sv`); the fabric clock
  and the software mirror are seeded from the RTC with validity false when
  a machine starts, so that a follower can acquire. Holdover without
  validity goes to the fabric clock as acquiring (the RTL requires
  validity in holdover).
  Timestamps of another fabric timeline, missing and late ones are counted
  in `mac::timestamps::TableCounts`, never replaced by software times.
  The `PtpClockWriter` still gets every action and gives the other drivers
  `valid` and an approximate PTP time on the CPU oscillator.

---

## 6. Device assembly and the control driver

### 6.1 Assembly (`assembly.rs`)

`assemble<R: Runtime>(rt, config, store, discovery, app, class)` builds
one device for `Device::start`, `Device::start_hardware` and `SimSystem`.
`class` is `Class::Host(Option<PacketBackend>)` or
`Class::Hardware(HardwareParts)` (`hardware.rs`):

1. The device ID: `config.device_id`, else the stored `DeviceId`, else a
   random one that is stored once ([DISC-08]).
2. Four workers: `tunnel-ptp` (Normal), `tunnel-media` (Realtime),
   `tunnel-product` (Normal), `tunnel-control` (Normal).
3. The PTP and product channels with those wakers; one `PtpClockWriter`
   and its reader.
4. `PtpDriver`, `MediaDriver` (with the app), `ProductDriver`, then
   `ControlDriver` with the PTP and product control ends, the media handle,
   the clock reader, discovery and a random source.
5. Start all four. Keep the worker IDs, the `ProductPort` and the status
   cell.

Every bind error (`NetError::Bind`) stops the start ([PROF-29]).

The hardware class (09 section 5.1) changes three things:

- The PTP driver gets `TimeBase::Hardware`: the MAC timestamp table and
  the board clock driver.
- The media driver's packet backend is the PL engine
  (`tunnel_host::pl::backend`): it owns every RX and TX flow
  (`keeps_ownership`, `sends_tx`), Stage refuses (`BUSY`) a table that the
  engine cannot run (`pl::plan`), and Commit programs the engine through
  the media control block with T as the activation. The CPU media driver
  still runs the transactions, the swap at T and the multicast joins, and
  presents and sends nothing.
- On the board, `Device::start_hardware` opens the PL blocks by UIO name
  (`tunnel_host::board`, contract in `fpga/board/README.md`) and runs
  `board::MacService` (TAP bridge, timestamp matching, DP83867 bring-up of
  both ports) in its own thread. In `SimSystem::add_hardware_device` the
  same drivers run on models: `ptp::fabric::model` (the clock bridge's
  registers on a linear clock), `mac::model` (MAC timestamps at the PTP
  driver's net) and `pl::model` (the engine's registers, and its media
  lane, presentation and sends at the media driver's net on the fabric
  clock).

`DeviceConfig::hardware(name, interfaces, shape, endpoints)` declares only
what the PL build runs: its rate and packet time, one TX and one RX flow,
no A/B, one destination; the endpoints' sink and source channels are the
engine's channels in order.

### 6.2 The control driver (`control/`)

One `ControlDriver` per device, on two control sockets (path A and
loopback, [CTL-01]). Each poll it reads PTP events, product lookups and
datagrams, runs request retries and timers, settles the device routing
and the routing master against each other, applies the control DSCP,
advertises the TXT record, sends, and publishes `DeviceStatus`.

It has two halves:

- `agent.rs`, the device side: boot and restore, `CreateSystem`, adoption
  and release on the device, registration and Status, master commands
  (Stage, Commit, Cancel, reads), the swap at T and its effects on PTP,
  media and product, and product lookups.
- `master.rs`, the master runtime: while the PTP driver reports authority,
  it owns a `tunnel_routing::master::Master` and carries out its actions.

| Event | Action |
| --- | --- |
| Boot, adopted ([ROUTE-32]) | Load `Membership` and `SystemKey` (corrupt: unadopted); table through `restore_table`; `media.start(rate)`; `media.commit(&table, MediaTime(0))`; `PtpCommand::Start`; `ProductCommand::Start { rate }`; `SetEndpointActive` at 0 for active endpoints; `DeviceRouting::new`; TXT `st=a`, `m=0`. |
| Boot, unadopted | TXT `st=u`; answer Identify, `CreateSystem` (loopback only), `AdoptOffer`, `AdoptKey`; no PTP, no media ([DISC-07]). |
| `CreateSystem` ([DISC-10]) | `DeviceAdoption::on_create_system` → store membership, key, clock, table ([PROF-22]) → reply → `PtpCommand::CreateSystem` → media and product start. |
| Adoption, device ([DISC-22] to [DISC-25]) | `on_offer`/`on_key`; store before `AdoptDone` ([DISC-23]); then PTP `Start` (listening), media and product start, TXT. |
| `PtpEvent::Grandmaster(g)` | `routing.on_grandmaster(g)`; `AuthorityView`; with no accepted master, stop registering. |
| `PtpEvent::Authority` | `Start{e}`: `take_master_role(e)`, `Master::new`, stop registering, TXT `m=1`. `Stop`: drop the master; waiting clients get `NOT_MASTER`. `NewEpoch{e}`: `master.raise_epoch`. |
| `PtpEvent::Stored(s)` | `routing.set_clock_role(s.role)`; store the table. |
| `PtpEvent::ForeignAnnounce` | On the master: `master.on_foreign_announce` (PF-2, [NET-24]). |
| `PtpEvent::Status` | Registered device: build Status (`StatusAssembler`, media stats) and send it. Master: `master.on_own_status` for telemetry ([ROUTE-69]). |
| `DeviceOutput::StoreAcceptedEpoch(e)` | `records::raise_accepted_epoch` before any answer of epoch e. |
| `DeviceOutput::Join/Leave` | `media.join/leave`. |
| Commit accepted | `media.commit(..)` per section 3.7. |
| `DeviceOutput::Commit { table, at }` | Store the table; clock role change → `SetClockRole`; config change → `SetSystemConfig`, `ProductCommand::SetDscp { at }`; active endpoint changes → `SetEndpointActive { at }`. |
| `ProtectSwitch` ([CTL-49], 03 AB-31, AB-32) | Ack in every staging state, never `BUSY`; `media.protect_switch`; when the device hosts the group's main or backup endpoint, `ProtectSwitch { group, side }` to the app's channel. |
| A cut from `media.cuts()` (03 AB-27) | `ProtectReport` to the registered master at once; on the master, `master.on_protect_report` locally. |
| `MasterAction::ProtectSwitch` | `ProtectSwitch` to the device (short, cached); to the own device locally. |
| `Lookup { endpoint }` | `ResolveEndpoint` to the master (or `master.resolve` on the master) → `ProductCommand::LookupResult` ([ROUTE-68], [PROD-40]). |
| Release ([DISC-35]) | Reply Ack, `wipe_membership`, stop authority, PTP `Stop`, `media.stop()`, product `Stop`, routing reset, TXT `st=u`. |

Registration ([DISC-14], [DISC-15], [DISC-29], [DISC-32]): Register goes
to the destinations of `register_destinations`. On `NOT_MASTER` with key 3
the next Register goes to that address at once. The device follows one
redirection per attempt: a second `NOT_MASTER` before an Ack counts as a
failed Register, and the next destination gets a Register 1 s later. Two
devices that name each other so cannot make a storm.

`DeviceStatus` is published through an `Arc<Mutex<..>>`: the control
thread is not real time.

### 6.3 Clients (`client/`)

A client is its own driver with a control socket on path A (port 0) and
one on loopback (port 0, for `CreateSystem`). Both sockets go through
`tunnel_control::Control::receive`. It owns a `RequestTracker` (random
initial ID, [CTL-22]), finds the master by mDNS when it has no address
([DISC-05]), follows up to 3 `NOT_MASTER` redirections per request
([CTL-30]), does chunked reads for Query, and decodes `QueryValue` per
kind. Dropping `Client` closes its mailbox; the driver then closes its
sockets and stays idle.

---

## 7. The routing master (`tunnel_routing::master::Master`)

The master is sans-IO. The control driver calls its methods with
`Now { mono, media }` and carries out its `MasterAction`s in order:

```rust
pub enum ClientRequest {
    Route(Vec<RouteOp>), SetActive { endpoint, device }, SetRoles(RoleChanges), SetSystemConfig(SystemConfig),
    SetRoutePolicy(RoutePolicy), SetProtection(ProtectGroups),
    Adopt { device: DeviceId, address: SocketAddrV4 }, Release(DeviceId), RunPreflight(Option<Vec<DeviceId>>),
}
pub enum MasterAction {
    ReadEndpoints(DeviceId), ReadTable(DeviceId),
    Stage { device, txn, changes }, Commit { device, txn, at }, Cancel { device, txn },
    Adopt { ticket, device, address },      // run DISC-18 steps 1 to 4, then on_adopted
    Release { ticket, device },             // send Release (DISC-34 step 3), then on_released
    Reply { ticket, result: Result<TxnReply, ErrorBody> },
    StoreEpoch(Epoch),
    ProtectSwitch { device, group, side },  // at once: no Stage, no commit time ([ROUTE-90])
}
```

The own device takes part like any other device, with no datagrams
([CTL-37]): its Stage, Commit, Cancel and reads go to its own
`DeviceRouting` at once.

### 7.1 The client queue ([ROUTE-03])

`Master::submit` queues every client request that changes state (at most
16; `BUSY` when full, during the rebuild [ROUTE-24], and for
`RunPreflight` while a run is in progress [ROUTE-71]). The work loop runs
one piece of work at a time, in this order: the rebuild, the end of a
handover that did not happen (section 7.5), reconciles, the pending
cleanup, the end of the preflight test flows, endpoint maintenance, then
the next queued request.

- `Route`, `SetActive`, `SetRoles`, `SetSystemConfig`: one transaction;
  `Reply` with `TxnReply` at commit. `Route` and `SetActive` are checked
  against the route policy first (`DENIED`, [ROUTE-75] to [ROUTE-78]).
- `SetRoutePolicy` ([ROUTE-82]): one transaction writes the policy to
  every device (`device-table` key 6) and removes the routes that the new
  policy refuses, at one commit time.
- `Adopt`: the master gives `MasterAction::Adopt` and holds the queue. The
  control driver runs `tunnel_control::MasterAdoption` (Identify,
  `AdoptOffer`, `AdoptKey`, `AdoptDone`) and reports the end with
  `Master::on_adopted(ticket, Result<AdoptedDevice, ErrorBody>)`. On
  success the device enters the registry with state `adopting` (Query
  devices lists it, [ROUTE-69]) until its Register makes it online
  ([DISC-21]).
- `Release` ([DISC-34]): `BAD_STATE` for the master itself,
  `UNKNOWN_DEVICE` for a device not in the registry. Otherwise the master
  plans the flows without the device: each endpoint that it hosts moves to
  another device that declares it ([ROUTE-56]), routes to an endpoint with
  no other host go. One transaction runs on the other devices only. From
  its commit the device is out of the working registry (pairing ignores
  it). Then, if the device is online, `MasterAction::Release` holds the
  queue until `Master::on_released`; the device leaves the registry, and
  the client gets Ack, the device's Error, or `TIMEOUT` with the device.
  A device in state `adopting` only leaves the registry.
- `RunPreflight`: one transaction that commits the test flows; the run
  starts at its commit (section 7.3).

For `Adopt`, `Release` and `RunPreflight`, `Reply { Ok(_) }` means Ack:
the control driver keeps a `Waiting::Ack` per ticket.

### 7.2 Epochs, the rebuild and reads

On authority start the master collects for the rebuild window (2 s) and
reads every registered device's table ([ROUTE-22]). A higher epoch from a
device or from the clock state machine (`raise_epoch`, [ROUTE-12]) stores
the new epoch, stops a staging transaction (its client gets `BUSY`),
restarts transaction IDs at 1 ([ROUTE-13]) and the rebuild. The control
driver then drops every Stage, Commit, Cancel and read request of the old
epoch (`sync_master_epoch`); the master sends a table read to every other
device again under the new epoch, and an endpoint read where one was in
flight, so the rebuild never waits for a dropped read. A table read that
waited for its reconcile is dropped too: the rebuild reads every table
again.

- **Unknown endpoint lists** ([ROUTE-57]): when every try of a device's
  `ReadEndpoints` failed, the master has no list for it. That is not a
  withdrawal: the device's routes stay, and the master reads the list again
  at each later Status until it has one. Until then `RouteRequest` and
  `ResolveEndpoint` that name its endpoints get `UNKNOWN_ENDPOINT`.
- **Repair after a failed internal transaction** ([ROUTE-48]): each device
  that sent an Error or did not answer its Stage is marked unsynced and
  "repair". Only that device's next reconcile takes its own table as the
  truth and pairs all copies again; another device's reconcile still
  pushes the master's copy, so changes that it missed while lost stay.

### 7.3 Preflight (08 section 10, [NET-23], [NET-24])

`tunnel_routing::preflight` plans the test flows and evaluates the checks;
the master runs the run:

1. `RunPreflight` commits the test flows from the master's preflight
   endpoint ([ROUTE-60]) to the listed devices, or to every online device.
2. From that commit for 60 s the master records every Status of the devices
   under test, and its own Status values (`on_own_status`).
3. After 10 s an internal transaction removes the test flows (a failure is
   tried again 1 s later).
4. At 60 s it evaluates the checks. Query kind preflight gives the run
   number, the state (idle, running, done) and the results, with the
   current PF-2 and PF-4 results at all times.

| Check | Data | Result |
| --- | --- | --- |
| PF-1 | Clock state and offset of every Status of each device under test | Pass when every report is locked and the largest offset is within bound A of its class (host bound for all under a host-class master, [TIME-33]); else error, with the devices. |
| PF-2 | `PtpEvent::ForeignAnnounce` sources (clockIdentity, IPv4 address), kept 60 s | Pass with none; else a warning that lists each source. Runs at all times. Announce is not authenticated, so the input is bounded: the clock state machine reports at most 32 foreign Announce messages per second, and the master keeps at most 32 sources and counts the messages of the rest. |
| PF-3 | Registered capabilities | Warning when the master is host class and a hardware-class master-capable device is registered. |
| PF-4 | None: the master has no input for IGMP queries | Warning "not measured". Never a pass. |
| PF-5 | The last test-flow `rx-stats` of each receiver | Pass when every receiver reports its test flow with `received` > 0 and `lost` = `late` = 0 (`lost` counts every slot with no copy, so `received` equals the packet periods up to that Status). |
| PF-6 | `rx-more` key 2 of the test flow at each receiver | Error for a different DSCP; warning for a receiver that does not report it. `UdpNet` does not read receive DSCP, so in production this is a warning. |
| PF-7 | `late` and the smallest margin of every flow in Status, over the run | Pass when no late copy and each margin is at least max(5 µs, L / 10). |
| PF-8 | Path mismatch counter (`status` key 6) of each A/B receiver, over the run | Only when the master and a device under test are A/B devices. The run has one test flow for PF-5 and PF-8. |

### 7.4 Protected groups (05 section 8.8)

The groups are system state in every table (`device-table` key 7, change
`[8]`), like the route policy: `SetProtection` takes its turn in the
client queue, checks each group ([ROUTE-86]) and runs one transaction
that writes the list to every device and the flow diff of the new groups.
A rebuild keeps the list of the kept table and takes each group's arm
count from its main RX halves ([ROUTE-26], [ROUTE-89]); reconcile step 2
writes the list too.

- Flow building ([ROUTE-88]): `build` takes a `Protection` (groups and
  arm counts). A route from a group's main endpoint adds a main need and a
  backup need with the group's `Cg`, `Ng` and `Lg`; the need key has a
  fifth element, the group and role. The diff matches only flows of the
  same group and role. Pairing derives no routes from backup halves.
- Checks ([ROUTE-87]): a protected route to a host without key 12 and a
  `SetActive` that breaks a group get `CAPABILITY` or `BAD_REFERENCE`.
- The arm count ([ROUTE-89]): `plan` compares the cycle size (smallest
  packet time, else 12) of each host-class main sender before and after
  the transaction; on a change it raises the count and plans again, so the
  transaction puts every main RX half.
- The switch ([ROUTE-90] to [ROUTE-92]): `on_protect_report` and
  `protect_select` answer at once, in every transaction state, and give
  `MasterAction::ProtectSwitch` to every device with an RX half of the
  group and the hosts of both endpoints. The side of each group is
  volatile (main by default). `on_status` repairs a device whose Status
  key 7 shows another side, except within 2 s of the last command to it.
  During the rebuild the master answers for a group in a table that it
  has read, else `BUSY` ([ROUTE-24]). A switch changes no route, flow or
  table ([ROUTE-93]).

### 7.5 Handover ([ROUTE-19], [ROUTE-20])

From the commit of a handover the old master answers `NOT_MASTER` with
the target's control address and starts no transaction. In a working
handover the target claims at T, the old master hears its Announce about
one announce interval later, follows it (02 row 16) and drops the master.

The handover can fail: every Commit datagram to the target is lost, or
the target reboots or loses its link before T. Then the target never
claims and, without an exit, the old master would stay master and refuse
every request. So the master takes its role back when the Commit to the
target fails, or when it still has authority 2.5 s after T (`T_settle` +
2 × `T_announce_rx`). It answers requests again, marks the target
unsynced, and runs one transaction that sets its own clock role back to
`[1, p2]` and the target's to `[128, p2]`; if the target fails that
transaction, a second one sets only its own role. ROUTE-20 has no such
exit; the spec issue is noted for the spec owners.

---

## 8. Data plane (tunnel-host)

- **PtpDriver**: binds event and general sockets on each configured path
  (`wake: true`, PTP DSCP, multicast TTL from system config), joins
  224.0.1.129 on `Start`/`CreateSystem` and leaves on `Stop`. Feeds
  `ClockMachine` (`handle_message` with `mapping.ptp(received.at)`,
  `handle_tx_timestamp` with the `send` timestamp, `handle_timeout` at
  `poll_timeout`, `set_link` on `Net::link_up` changes). Applies every
  output in order: `Transmit` → send; `Clock` → writer; `Store` → save
  `StoredClock` (and raise `E_acc` on authority start or new epoch) before
  the next output; the rest → `PtpEvent`.
- **MediaDriver**: one host cycle per poll ([PROF-38]): wait until c/rate;
  read the media datagrams that arrived by the cycle start
  (`Net::recv_until`); `advance` to the cycle start; present c..c+B−1
  into `AudioBuffers`, after `decide_groups` for the protected groups;
  `app.process`; `TxFlow::send_block` per TX flow, with the cycle's withhold
  mark; record lateness. A late poll runs each missed cycle in turn (up to 64), and each
  takes only its own datagrams: reading all queued datagrams in the first
  one would overwrite RX ring frames (L + 2N) that the later ones had not
  presented, with no counter. B is the smallest committed packet time,
  else 12. Gates on `mapping.valid`; on a `steps` change discards buffers
  and restarts TX flows ([TIME-36]). Reports `MediaStats` about once per
  second, with the send error and ring overrun counters. Its `period()`
  (B at the rate) lets the runner promote again on macOS.
- **ProductDriver**: section 3.8. Applies `SetEndpointActive`/`SetDscp`
  when the PTP clock reaches `at` at the system rate.

---

## 9. Threading model (production)

Per device, `ThreadRuntime` runs:

| Thread | Driver | Class | Waits on |
| --- | --- | --- | --- |
| `tunnel-media` | `MediaDriver` | Realtime | the next cycle start only (sockets bound `wake: false`) |
| `tunnel-ptp` | `PtpDriver` | Normal | deadline, socket arrivals, commands |
| `tunnel-product` | `ProductDriver` | Normal | deadline, socket arrivals, commands |
| `tunnel-control` | `ControlDriver` | Normal | deadline, socket arrivals, events, client calls |
| `tunnel-client` (one per `Client`) | client driver | Normal | deadline, socket arrivals, requests |
| one reader per socket (inside `UdpNet`) | - | `precise` sockets (media, PTP event): raised priority below the network thread; others normal | blocking `recv` |
| mdns-sd's own thread | - | - | - |

- **Reader threads** block in `recv_from`, read the clock at once (the
  software receive timestamp, [PROF-13], [PROF-34]), push the datagram into
  the socket's rtrb ring (fixed slots, no allocation), and wake the owner
  when `wake: true`. `Net::recv` pops the ring: no system call, no lock.
  An error about one datagram (an ICMP error of an earlier send, which
  Windows reports on the next receive; a datagram longer than the buffer)
  does not stop reception; only 64 other errors in a row make the reader
  rest 200 ms. Readers of `precise` sockets ask for `SCHED_FIFO` 70 (or
  the highest below it that the system permits), below the network
  thread, so a flood on those sockets cannot hold back the cycle; the
  others stay at normal priority ([PROF-37]).
- **Driver threads**: loop { poll; `park_timeout(deadline - now)` }. The
  waker sets a flag and unparks; the flag is checked before parking.
- **Realtime thread** ([PROF-35], `runtime::priority`): on Linux
  `SCHED_FIFO` 80, or the highest below it that the system permits; on
  macOS `THREAD_TIME_CONSTRAINT_POLICY`, promoted again with the driver's
  `period()` when B or the rate changes; on Windows MMCSS "Pro Audio" at
  `AVRT_PRIORITY_CRITICAL` (`tunnel_os`). The result, or the refusal, goes
  to `ThreadRuntime::diagnostics`; after a refusal the thread runs on. It
  sleeps until 50 µs before the cycle start, then spins. On Windows it
  sleeps on a high-resolution waitable timer in slices of at most 5 ms
  (`park_timeout` there rounds up to the 15.6 ms system tick) and spins
  the last 500 µs; without that timer (before Windows 10 1803) it spins.
- `Device::shutdown` and `ThreadRuntime` drop set stop flags, wake every
  thread and join. UDP socket readers are the exception: they are detached,
  so each socket stays bound until its reader sees the stop, up to the
  200 ms read timeout (a batched reader: its next grid tick). A device that
  restarts on the same ports must retry the bind.

---

## 10. Real-time rules ([PROF-36], [PROF-37])

On the network thread (the `MediaDriver::poll` path and
`AudioApp::process`):

1. No allocation, no free. Every buffer exists before the first cycle.
2. No lock that another thread can hold, no `Mailbox`, no file or log I/O,
   no blocking call. The only wait is the cycle start.
3. Handoffs are wait-free SPSC rings (rtrb):
   - control → network thread: commands built by `MediaHandle` on the
     control thread with tunnel-media's prepare phase (map copies, sample
     rings, TX segments: all allocation there);
   - network thread → control: retired objects (old maps, rings, flows) to
     be freed on the control thread, and telemetry reports. A full return
     ring means a free on the network thread; `MediaStats::garbage_overruns`
     counts them.
   - telemetry buffers are recycled; with no empty buffer the report is
     skipped (its margins carry over), never allocated.
4. The PTP clock is read with `PtpClock::mapping()` (two seqlock slots:
   the reader never waits for a preempted writer).
5. The control thread polls `MediaHandle::stats()`. The network thread
   wakes it only for a protected group: a self-made cut or a state change
   (03 AB-27, AB-33), rare events that need the control thread at once.
   The wake is a non-blocking unpark.
6. Control, product, discovery and PTP general traffic never run on this
   thread ([PROF-37]).
7. Multicast joins and leaves never run on this thread: the control thread
   makes the group socket and its reader (`Net::memberships`), and the
   network thread takes the ready reader at its next receive.
8. Presentation does no search across flows: the [WIRE-27] overlap of a
   moved sink is worked out on the control thread (`PreparedRx::after`).

tunnel-media installs prepared objects into containers whose capacity is
reserved at construction (`max_rx_flows`, `max_tx_flows`, twice each for
flows that drain), and retires removed objects through a callback. A new
RX ring writes one byte in each page when it is made, so its pages are
mapped on the control thread and not by page faults in the first cycles.
The allocating API (`Receiver::commit` and others) stays for the vector
generator and the tests.

---

## 11. Simulation model

- **World**: one `Scheduler` owns one `SimNet` and every driver of every
  host. One thread. Virtual time is `Instant` (ns).
- **Scheduler loop**: next event = min(driver deadlines in global time,
  deliveries in flight, ready drivers) → move time → deliver due datagrams
  (waking sockets bound `wake: true`) → poll due drivers in (host, worker)
  order with the host's local `now` → repeat at the same instant until
  nobody is ready (rounds are capped; a livelock panics with the driver
  names).
- **Hosts**: path A and optional path B interfaces, loopback 127.0.0.1
  (host-local). Path A of all hosts is one network, path B another.
- **Delivery**: unicast to the socket bound on (address, port); multicast
  to every socket that joined the group on that path in the sender's
  subnet. No socket: dropped.
- **Impairments**: per directed link or the default: latency + jitter;
  loss, duplication and reordering in ppm. `set_link_up(host, path,
  false)` drops everything and `Net::link_up` reports false. A `Filter`
  runs before the impairment ([CONF-05]).
- **Clocks**: host local time = offset + virtual × (1 + drift_ppb/10^9).
  PTP must discipline real offset and drift.
- **Determinism**: one seeded generator for the network; `Runtime::random`
  forks a stream per call; no wall clock, no `HashMap` iteration order, no
  threads. Same seed and same calls give the same run.
- **Devices**: `SimSystem` = `Scheduler` + `SimDiscoveryHub` + per device a
  host, a `MemoryStore`, a config and worker IDs. Power off stops its
  workers; power on assembles again with the same store ([ROUTE-32]).

Multi-device behaviour (adoption, routing, handover, master loss, release,
restore, preflight) is tested with `SimSystem` in
`crates/tunnel-device/tests/`; the data plane drivers with `Scheduler` and
`SimNet` in `crates/tunnel-host/tests/`; the routing master with real
`DeviceRouting` devices in `crates/tunnel-routing/tests/master.rs`.

---

## 12. Persistence map

| Item ([ROUTE-30]) | Key | Record |
| --- | --- | --- |
| system ID, rate, PTP domain | `Membership` | `Membership` |
| system key | `SystemKey` | `SystemKey` (own file, 0600) |
| E_acc | `AcceptedEpoch` | `AcceptedEpoch` via `raise_accepted_epoch` |
| E_s, clock role | `Clock` | `StoredClock` |
| committed table (with system config, route policy and protected groups) | `Table` | `DeviceTable` |
| last master address | `LastMaster` | `LastMaster` |
| configured masters | `MasterList` | `MasterList` |
| generated device ID | `DeviceId` | `DeviceId` |

Never stored ([PROF-21]): staged transactions, the response cache, product
lanes, the location cache, telemetry, the master's registry and preflight
results, and the side, arm state and split-mix alarm of a protected group
(receiver and master).

Copies of the system key in memory are overwritten with zeros when they
are dropped, best effort ([PROF-27]): `SystemKey`, its HMAC key block and
state (hmac `zeroize`), the record bytes of `records::load` and
`records::save`, and the plaintext of `AdoptionKey::seal`, which is
encrypted in place in a buffer that never grows.

---

## 13. CLI

`crates/tunnel-cli/src/main.rs` has the command tree (clap derive): `run`,
`create-system`, `identify`, `discover` (mDNS), `adopt`, `release`,
`route add|remove`, `set-active`, `handover`, `backup <device>|--clear`,
`list system|devices|endpoints|routes|flows`, `telemetry`,
`system-config get|set` (read, change, write), `route-policy show|set|clear`,
`preflight run|show`.
`master.rs` holds the client sessions, `run.rs` the host device,
`report.rs` the text tables and the `--json` output (one JSON object per
line), `parse.rs` the value parsers. Master requests take `--state-dir`
(credentials via `Credentials::load`, [DISC-36]), `--interface` and
`--master` (else mDNS); they build a `ThreadRuntime` on the interface,
`Client::start`, call, and `Pending::wait`. A state-changing request that
gets `BUSY` (section 4) is asked again every 500 ms for up to 15 s.
Errors go to stderr with the spec code name. A loopback master address is
refused at once ([CTL-01]). `run` uses `Device::start` and prints
`Device::status()` every second, with the cycle lateness ([PROF-39]).
Endpoint IDs must stay the same across runs: `label:channels:uuid`;
without the UUID the CLI makes a UUIDv7 and prints it.

`tests/production.rs` runs two devices in one process on real UDP
sockets and drives them with the `tunnel` binary. [CTL-01] drops control
datagrams from 127.0.0.0/8, so the test runs itself again in a private
user and network namespace (`unshare --user --map-root-user --net`) with
198.18.0.1/24 and 198.18.0.2/24 on its own loopback interface;
`TUNNEL_E2E_ADDRESSES` overrides the addresses. The test of every sample
within L is ignored: it needs real-time priority (section 17).

---

## 14. Linux sound card (tunnel-pipewire)

`tunnel run --app pipewire` (09 section 5.5) puts a `BridgeApp` on the
network thread and starts a `SoundCard` with the other end of the bridge
and the device's clocks. The card makes two PipeWire streams when the
device is adopted, at the system rate, and makes them again when the rate
changes:

| Node | Class | Carries | Stream |
| --- | --- | --- | --- |
| `tunnel.<name>.capture` | `Audio/Source` | the first sink endpoint | output, `DRIVER` |
| `tunnel.<name>.playback` | `Audio/Sink` | the first source endpoint | input, follower |

Both are in the node group `tunnel.<name>.group`, so the capture node's
graph runs both. They have `node.always-process`, force and lock the
system rate and the quantum Q, and have a low `priority.session` so that
the desktop does not move its audio to the card. The format is `S24_32`
interleaved: Tunnel's own sample words. One channel is MONO, two are FL
and FR, more are AUX0 onwards.

**Pacing** (`pacing.rs`, sans-IO, unit tested). Cycle k covers the capture
presentation times m to m + Q − 1 and is due when media time reaches
m + Q: the network thread presents each sample up to B − 1 samples early,
so the block is complete. The next cycle covers m + Q onwards. The pacer
starts its timeline again (a resync) when the PTP clock is not valid, when
the PTP timescale stepped, or when it wakes a whole cycle late; the new
first block is the one that just completed.

**Threads.**

- The card's thread runs the PipeWire main loop: it connects, makes and
  remakes the streams, and records state and errors.
- The pacing thread sleeps until each cycle is due (`PtpClock::mapping`,
  `mono_at`), asks for `SCHED_FIFO` 75 (below the network thread, above
  the socket readers, [PROF-35]), pushes the cycle into a wait-free queue,
  and calls `pw_stream_trigger_process` on the capture stream. PipeWire
  permits that call from a helper thread; the graph joins the pacing
  thread before it destroys the stream.
- PipeWire's data thread runs both process calls. Each trigger makes one
  capture process call, which takes one cycle from the queue, in order. It
  writes the graph clock in the stream's `SPA_IO_Position` area, as a
  driver must: position m, duration and target duration Q, rate and
  target rate 1/rate, `nsec` and `next_nsec` the due times on
  `CLOCK_MONOTONIC`, and `rate_diff` 1 + the PTP frequency correction. It
  then fills the buffer from the capture ring. The playback process call
  of the same cycle writes Q frames (its buffer, then zeros) to the
  playback ring at m + O, with O = 2Q + safety: the graph completes the
  cycle before the next one starts at m + 2Q.

In a cycle that the card did not start (another driver runs the graph),
the capture call gives nothing and counts it (`foreign`); the playback
call sees that no new cycle ran and writes nothing ([PROF-51]).

`tunnel-cli/tests/sound_card.rs` (ignored) runs two `tunnel run` processes
and a private PipeWire daemon in a private namespace. It plays a signal
into playback, loops it through the other device, records capture and
compares every channel bit-exact and in order. By default the test makes
manual links; `TUNNEL_TEST_WIREPLUMBER` enables policy auto-linking. The
fixture waits for endpoint publication separately from device registration,
and lets clients activate nodes that WirePlumber has suspended while idle.

`tools/test_linux_sandbox.py` runs the release matrix in private Docker
containers with real-time permission, a private session bus, and read-only
source/tool mounts. It covers 2/64/128 channels and both supported rates.
`--case soak` invokes the bounded streaming checker in
`tools/pipewire_soak.py`, with its stdio feeder at FIFO priority 40 below
PipeWire and Tunnel threads. A normal-priority feeder failed after 32
seconds despite zero network late/lost counters. A subsequent real-time
run exposed three missing capture frames despite zero packet late/lost
counters. This is consistent with a graph/network publication race, but
the cause has not been isolated. A candidate publication wait failed the matrix and was removed. The
unchanged driver then also failed while unrelated host builds were running;
the experiment is not an isolated explanation for those failures. Complete-block handoff remains an open driver issue;
real-time priorities alone do not establish cross-CPU publication order. The private-daemon/policy checks do not include
hardware monitors or a full desktop/DAW session. Direct namespace runs
still need real-time permission: a capture block must be complete B samples
before its card cycle. High-load debug builds missed capture frames on the
development host; release builds passed.

---

## 15. Vector generator

`tunnel-vectors` writes every set of `spec/vectors/README.md` section 3
into `spec/vectors/<set>.json` ([VEC-01]); `--check` exits non-zero on a
difference. Key order comes from struct field order (`format.rs`);
rendering is `serde_json::to_string_pretty` + final `\n`. `generator` is
`"tunnel-core 0.1.0"`, `spec_version` `"0.1"`.

| Set | Core API |
| --- | --- |
| media-header | `tunnel_media::MediaHeader::{encode, decode}`; errors `HeaderError::code()` |
| payload-packing | `PayloadShape::new`, `pack`, `unpack`, `pack_test_pattern` |
| media-time | `PtpTimestamp::new(s, ns).to_media_time(rate)`; `MediaTime(m).instant(rate)` |
| announce-tlv | `tunnel_ptp::seal_announce`, `verify_announce` |
| control-envelope | `seal`, `open` + `Opened::message`, `OpenError::vector_code`; `roundtrip`: `Message::decode(type, body)?.encode_body()`, `BodyError::vector_code()` |
| adoption | `X25519Secret`, `AdoptionKey::derive`, `AdoptAad::new`, `AdoptionKey::{seal, open}`, `AdoptError::vector_code` |
| product-channel | `seal_message`, `Datagram::seal`, and the channel trace |
| flow-building | `check_routes`, then `plan_tables` with `Topology` and `Allocator` |
| ab-merge | `tunnel_media::ab_merge(&MergeInput)` |

---

## 16. Build and checks

Build in the Nix dev shell:

```
nix develop -c cargo test --workspace
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix develop -c cargo build -p tunnel-core --target thumbv7em-none-eabihf
nix develop -c cargo run -p tunnel-conformance --bin tunnel-vectors -- --check
nix develop -c cargo test --release -p tunnel-cli --test sound_card -- --include-ignored
```

On Linux the dev shell has libpipewire, pkg-config and libclang for the
bindings of tunnel-pipewire. The CLI's default `pipewire` feature
(`--app pipewire`) needs them; `--no-default-features` builds the CLI
without it, for example for Qubit 1.

The dev shell has no Windows or macOS standard library. The platform code
of tunnel-os and tunnel-host can still be type-checked and linted for
them from the bundled source (an unstable cargo flag, local use only):

```
nix develop -c env RUSTC_BOOTSTRAP=1 cargo clippy -Zbuild-std=std,panic_abort \
    -p tunnel-os -p tunnel-host -p tunnel-device -p tunnel-cli --all-targets \
    --target x86_64-pc-windows-msvc -- -D warnings      # and aarch64-apple-darwin
```

Workspace lints: `unsafe_code = forbid` (tunnel-os and tunnel-pipewire
have their own lint tables with `clippy::undocumented_unsafe_blocks`
instead), `missing_docs`, clippy
pedantic. Doc comments cite the requirement IDs they implement; comments
use Simplified Technical English.

---

## 17. Known gaps and decisions

- Protected flows (03 section 9) run on the CPU receiver of the host
  class. A table that a packet backend (the PL engine) owns does not run
  the group rule, and `DeviceConfig::hardware` does not declare key 12.
  The CLI has no command for `SetProtection` or `ProtectSelect` yet;
  `Client::set_protection` and `Client::protect_select` do it.
- Protected flows, readings of the spec: a `ProtectSwitch` stops the
  split-mix timer whatever its side (AB-33 names side backup; a receiver
  returned to the main has no split mix). Reconcile step 2 ([ROUTE-28])
  writes the protected groups, as [ROUTE-85] wants every table to hold
  them; the step lists only the other system state. A `ProtectSelect`
  with side main while the main is still missing cuts to zeros for one
  slot and back to the backup (AB-31 does not check the slot): an
  operator returns once the main plays again.

- `mlockall` ([PROF-35], Linux) is not done. tunnel-os could make the
  call, but with `MCL_FUTURE` every later allocation fails once locked
  memory reaches `RLIMIT_MEMLOCK`, which is small for unprivileged users.
  A safe form needs a check of the limit first.
- `audio_thread_priority` is built without D-Bus: no rtkit. Promotion works
  with `CAP_SYS_NICE` or `RLIMIT_RTPRIO`; otherwise it is reported in
  `ThreadRuntime::diagnostics` and the thread runs at normal priority
  (allowed by [PROF-35]). At normal priority, threads stall 0.25 to 3 ms
  a few times per minute: a sender stall longer than L sends packets late
  (they count late). So `every_sample_arrives_within_the_declared_latency`
  (tunnel-cli) is ignored where `RLIMIT_RTPRIO` is 0.
- The Windows and macOS code (tunnel-os, the timer and promotion of
  `ThreadRuntime`, the reader error rules) is type-checked and linted for
  those targets (section 16) but has not run on them.
- The PTP path delay is the smallest of the last 32 exchange means, so it
  sits as far above the delay floor as the smallest t2 − t1 of 8 Syncs
  that `offset_f` uses (`tunnel_ptp::servo::DelayFilter`). Under 250 µs of
  symmetric jitter the host follower stays within about −93 to +28 µs of
  the master (`host_follower_holds_bound_a_under_heavy_jitter`). The
  example filter of 02 section 7.2 does not say how to filter the delay.
- Hardware class: the board path (`Device::start_hardware`,
  `tunnel_host::board`) has not run on hardware; the media control block
  is a register contract with a model, not RTL. The first PL engine has
  one flow ID for receive and send and compile-time packet time, channels
  and latency, so a hardware-class device runs one RX or one TX flow (or
  both of one flow ID) of exactly that shape, and refuses other tables at
  Stage. A Qubit 2 build with packet time 3 therefore does not yet meet
  [PROF-03] (packet time 12) or [PROF-04] (any channel count), and cannot
  run a host-class flow (packet time 12, 144 samples). The CPU media
  driver still runs its cycle (one wake per 32 cycles) and builds no
  packets. The software mirror drifts from the fabric clock by the CPU/PL
  oscillator difference; drivers that need exact time on Qubit 2 must read
  the fabric clock.
- Receive DSCP (PF-6) and kernel timestamps need `recvmsg` control
  messages: `UdpNet` gives `dscp: None` and reader-thread timestamps.
  `SimNet` gives the DSCP.
- PF-4 (IGMP querier) needs IGMP observation, which UDP sockets cannot do:
  it is reported as "not measured" (a warning).
- PF-8 uses the path mismatch counters during the run's one test flow,
  not a separate path-A-only flow.
- [DISC-15]: a device follows one `NOT_MASTER` redirection per Register
  attempt (section 6.2).
- A device in state `adopting` is listed by Query devices before its
  Register: its record has the control address as a /32 path A interface
  and the default media and product ports, because `IdentifyReply` carries
  no addresses.
- `MediaStats::send_errors` and `garbage_overruns` are local diagnostics
  (`DeviceStatus::media`); the `status` body has no field for them.
- Endpoints are fixed for the life of a device (from `DeviceConfig`);
  runtime endpoint changes ([DISC-31] config version bumps) are out of
  scope for the v0 host.
- Windows DPAPI and macOS Keychain storage of the system key ([PROF-25])
  are not implemented; `FileStore` uses mode 0600 files (the Linux rule).
- The Linux sound card passes private-daemon release checks with real-time
  scheduling, WirePlumber policy, up to 128 channels at both rates, and a
  five-minute continuous stream. A full desktop/DAW session, hardware
  monitors, eight-hour recording and physical-network timing remain open.
  Host `RLIMIT_RTPRIO` is still 0; the sandbox supplies its own limit of 95.
- The sound card reports its playback offset O in `tunnel run`, but does
  not give PipeWire a latency parameter, so apps cannot compensate for it
  on their own.
- The sound card carries the first sink and the first source endpoint
  only, and needs the sink: its capture node drives the graph. A change
  of the system rate makes the nodes again, which drops their links.
