//! Co-simulation: the Rust MAC driver, bridge, matchers and PHY bring-up
//! against the Verilated RTL of one Qubit 2 port (`tunnel_rgmii_mac`,
//! `tunnel_mac_frame_port`, `tunnel_mdio`) with two DP83867 MDIO models.
//!
//! Ignored by default: `fpga/mac/tests/cosim/run.py` builds the model and
//! runs these tests with `TUNNEL_MAC_COSIM` set to its binary. Every AXI
//! access must get OKAY: on the board UIO cannot report an SLVERR.

mod dp83867;

use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::rc::Rc;

use tunnel_host::mac::bridge::{Bridge, LinuxSide};
use tunnel_host::mac::device::{MacPort, MacSettings};
use tunnel_host::mac::frame::{EventKey, event_key};
use tunnel_host::mac::mdio::{Mdio, PhySlot};
use tunnel_host::mac::phy::{BringUp, Event};
use tunnel_host::mac::registers::{Registers, mac};
use tunnel_host::mac::timestamps::HardwareTimestamps;
use tunnel_types::{Instant, Path};

const FS_PER_NS: u64 = 1_000_000;
const RX_LATENCY_NS: u16 = 288;
const TX_LATENCY_NS: u16 = 88;

struct Cosim {
    child: Child,
    input: BufWriter<ChildStdin>,
    output: BufReader<ChildStdout>,
    accesses: u64,
}

impl Cosim {
    fn start() -> Rc<RefCell<Self>> {
        let binary = std::env::var_os("TUNNEL_MAC_COSIM")
            .expect("TUNNEL_MAC_COSIM: run fpga/mac/tests/cosim/run.py, which builds the model");
        let mut child = Command::new(binary)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .expect("start the co-simulation");
        let input = BufWriter::new(child.stdin.take().unwrap());
        let output = BufReader::new(child.stdout.take().unwrap());
        Rc::new(RefCell::new(Self {
            child,
            input,
            output,
            accesses: 0,
        }))
    }

    fn ask(&mut self, line: &str) -> String {
        writeln!(self.input, "{line}").unwrap();
        self.input.flush().unwrap();
        let mut reply = String::new();
        self.output.read_line(&mut reply).unwrap();
        let reply = reply.trim_end().to_owned();
        assert!(
            !reply.starts_with("ERR") && !reply.is_empty(),
            "{line}: {reply}"
        );
        reply
    }

    fn now_ns(&mut self) -> u64 {
        self.ask("NOW").parse::<u64>().unwrap() / FS_PER_NS
    }

    fn run(&mut self, cycles: u64) {
        self.ask(&format!("RUN {cycles}"));
    }

    fn phy(&mut self, n: usize, what: &str) -> u16 {
        u16::from_str_radix(&self.ask(&format!("PHY {n} {what}")), 16).unwrap()
    }
}

impl Drop for Cosim {
    fn drop(&mut self) {
        let _ = writeln!(self.input, "QUIT");
        let _ = self.input.flush();
        let _ = self.child.wait();
    }
}

/// One AXI aperture of the co-simulation (address bits 13:12).
#[derive(Clone)]
struct Aperture {
    cosim: Rc<RefCell<Cosim>>,
    base: u32,
}

impl Registers for Aperture {
    fn read(&mut self, offset: u32) -> u32 {
        let mut cosim = self.cosim.borrow_mut();
        cosim.accesses += 1;
        let reply = cosim.ask(&format!("R {:x}", self.base + offset));
        let (data, resp) = reply.split_once(' ').unwrap();
        assert_eq!(resp, "0", "read {offset:#x} of {:#x}: SLVERR", self.base);
        u32::from_str_radix(data, 16).unwrap()
    }

    fn write(&mut self, offset: u32, value: u32) {
        let mut cosim = self.cosim.borrow_mut();
        cosim.accesses += 1;
        let reply = cosim.ask(&format!("W {:x} {value:x}", self.base + offset));
        assert_eq!(
            reply, "0",
            "write {offset:#x}={value:#x} of {:#x}: SLVERR",
            self.base
        );
    }
}

/// The Linux side of the bridge, kept for inspection.
#[derive(Clone, Default)]
struct FakeLinux(Rc<RefCell<LinuxFrames>>);

#[derive(Default)]
struct LinuxFrames {
    from_linux: VecDeque<Vec<u8>>,
    to_linux: Vec<Vec<u8>>,
    carrier: bool,
}

impl LinuxSide for FakeLinux {
    fn recv(&mut self, buffer: &mut [u8]) -> io::Result<Option<usize>> {
        Ok(self.0.borrow_mut().from_linux.pop_front().map(|frame| {
            buffer[..frame.len()].copy_from_slice(&frame);
            frame.len()
        }))
    }
    fn send(&mut self, frame: &[u8]) -> io::Result<()> {
        self.0.borrow_mut().to_linux.push(frame.to_vec());
        Ok(())
    }
    fn set_carrier(&mut self, up: bool) -> io::Result<()> {
        self.0.borrow_mut().carrier = up;
        Ok(())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

fn unhex(text: &str) -> Vec<u8> {
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
        .collect()
}

/// Q32 nanoseconds as nanoseconds × 2^-32.
fn q32(text: &str) -> u128 {
    u128::from_str_radix(text, 16).unwrap()
}

/// A UDP/IPv4 frame to `port` with `payload`, optional 802.1Q tag, padded
/// to `length` (at least 60).
fn udp_frame(tag: Option<u16>, port: u16, payload: &[u8], length: usize) -> Vec<u8> {
    let mut frame = vec![0x01, 0x00, 0x5e, 0x00, 0x01, 0x81, 0x02, 0, 0, 0, 0, 0x20];
    if let Some(tag) = tag {
        frame.extend_from_slice(&[0x81, 0x00]);
        frame.extend_from_slice(&tag.to_be_bytes());
    }
    frame.extend_from_slice(&[0x08, 0x00, 0x45, 0xb8]);
    frame.extend_from_slice(&u16::try_from(28 + payload.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&[0, 0, 0x40, 0, 1, 17, 0, 0, 192, 168, 1, 1, 224, 0, 1, 129]);
    frame.extend_from_slice(&port.to_be_bytes());
    frame.extend_from_slice(&port.to_be_bytes());
    frame.extend_from_slice(&u16::try_from(8 + payload.len()).unwrap().to_be_bytes());
    frame.extend_from_slice(&[0, 0]);
    frame.extend_from_slice(payload);
    frame.resize(length.max(frame.len()).max(60), 0);
    frame
}

fn ptp(message_type: u8, version: u8, sequence_id: u16) -> Vec<u8> {
    let mut message = vec![message_type, 0x10 | version, 0, 44, 84, 0, 0, 0];
    message.extend_from_slice(&[0; 12]);
    message.extend_from_slice(&0x0200_00ff_fe00_0001_u64.to_be_bytes());
    message.extend_from_slice(&1_u16.to_be_bytes());
    message.extend_from_slice(&sequence_id.to_be_bytes());
    message.extend_from_slice(&[0, 0xfd]);
    message.resize(44, 0);
    message
}

#[derive(Debug)]
struct Summary {
    rx_frames: u64,
    rx_timestamps: u64,
    tx_frames: u64,
    tx_timestamps: u64,
    rx_error_min_ps: i128,
    rx_error_max_ps: i128,
    tx_error_max_ps: i128,
}

/// Error of a MAC timestamp (whole ns) against `ideal` (Q32 ns), in ps.
fn error_ps(time_ns: u128, ideal: u128) -> i128 {
    ((i128::try_from(time_ns << 32).unwrap() - i128::try_from(ideal).unwrap()) * 1000) >> 32
}

/// One MAC port of the co-simulation behind the bridge.
struct Rig {
    cosim: Rc<RefCell<Cosim>>,
    bridge: Bridge<Aperture, Aperture, FakeLinux>,
    linux: FakeLinux,
    table: HardwareTimestamps,
    summary: Summary,
}

impl Rig {
    fn new() -> Self {
        let cosim = Cosim::start();
        let aperture = |base| Aperture {
            cosim: Rc::clone(&cosim),
            base,
        };
        let settings = MacSettings {
            path: Path::A,
            rx_latency_ns: RX_LATENCY_NS,
            tx_latency_ns: TX_LATENCY_NS,
            media_port: None,
        };
        let mac = MacPort::open(aperture(0x0000), aperture(0x1000), settings).unwrap();
        let linux = FakeLinux::default();
        let table = HardwareTimestamps::new();
        let bridge = Bridge::new(mac, linux.clone(), table.clone()).unwrap();
        Self {
            cosim,
            bridge,
            linux,
            table,
            summary: Summary {
                rx_frames: 0,
                rx_timestamps: 0,
                tx_frames: 0,
                tx_timestamps: 0,
                rx_error_min_ps: i128::MAX,
                rx_error_max_ps: i128::MIN,
                tx_error_max_ps: 0,
            },
        }
    }

    fn ask(&self, line: &str) -> String {
        self.cosim.borrow_mut().ask(line)
    }

    fn delivered(&self) -> usize {
        self.linux.0.borrow().to_linux.len()
    }

    /// Polls the bridge and runs the RTL until `done` or a guard.
    fn pump(&mut self, mut done: impl FnMut(&Self) -> bool) {
        for _ in 0..2000 {
            self.bridge.poll().unwrap();
            if done(self) {
                return;
            }
            self.cosim.borrow_mut().run(200);
        }
        panic!("the bridge did not finish");
    }

    /// Injects `frames`, waits until Linux has them, and checks each one
    /// and each event frame's timestamp against its pin time.
    fn check_rx(&mut self, frames: &[Vec<u8>], latency_ns: u16) {
        let start = self.delivered();
        let tags: Vec<String> = frames
            .iter()
            .map(|frame| self.ask(&format!("RX {}", hex(frame))))
            .collect();
        self.pump(|rig| rig.delivered() == start + frames.len());
        for (n, (frame, tag)) in frames.iter().zip(&tags).enumerate() {
            assert_eq!(
                &self.linux.0.borrow().to_linux[start + n],
                frame,
                "RX frame {tag}"
            );
            let Some(key) = event_key(frame) else {
                continue;
            };
            let matched = self.table.take_rx(Path::A, &key).expect("an RX timestamp");
            let pin = q32(&self.ask(&format!("RXPIN {tag}")));
            let error = error_ps(
                matched.time.as_nanos(),
                pin - (u128::from(latency_ns) << 32),
            );
            assert!(
                (-5000..=4000).contains(&error),
                "RX {tag}: error {error} ps"
            );
            self.summary.rx_error_min_ps = self.summary.rx_error_min_ps.min(error);
            self.summary.rx_error_max_ps = self.summary.rx_error_max_ps.max(error);
            self.summary.rx_timestamps += 1;
        }
        self.summary.rx_frames += frames.len() as u64;
    }

    /// Sends `frames` from Linux and checks each on the wire, and the TX
    /// timestamp of each event frame against its pin time.
    fn check_tx(&mut self, frames: &[Vec<u8>]) {
        self.linux
            .0
            .borrow_mut()
            .from_linux
            .extend(frames.iter().cloned());
        let mut sent = Vec::new();
        self.pump(|rig| {
            let reply = rig.ask("TX");
            if let Some((frame, pin)) = reply.split_once(' ') {
                sent.push((unhex(frame), q32(pin)));
            }
            sent.len() == frames.len()
        });
        // The last TX record comes after its frame's FCS.
        self.cosim.borrow_mut().run(200);
        self.bridge.poll().unwrap();
        for (frame, (wire, pin)) in frames.iter().zip(&sent) {
            let mut padded = frame.clone();
            padded.resize(padded.len().max(60), 0);
            assert_eq!(wire, &padded, "TX frame");
            let Some(EventKey {
                message_type,
                sequence_id,
                ..
            }) = event_key(frame)
            else {
                continue;
            };
            let matched = self
                .table
                .take_tx(Path::A, message_type, sequence_id)
                .expect("a TX timestamp");
            let error = error_ps(
                matched.time.as_nanos(),
                pin + (u128::from(TX_LATENCY_NS) << 32),
            );
            assert!((-999..=0).contains(&error), "TX error {error} ps");
            self.summary.tx_error_max_ps = self.summary.tx_error_max_ps.max(error.abs());
            self.summary.tx_timestamps += 1;
        }
        self.summary.tx_frames += sent.len() as u64;
    }

    /// Ten event frames into the 4-record queue before the bridge reads
    /// any: all frames reach Linux, the four oldest have timestamps, and
    /// the six lost records are counted.
    fn check_overflow(&mut self) {
        let burst: Vec<Vec<u8>> = (100..110)
            .map(|sequence_id| udp_frame(None, 319, &ptp(0, 2, sequence_id), 0))
            .collect();
        let start = self.delivered();
        for frame in &burst {
            self.ask(&format!("RX {}", hex(frame)));
        }
        self.cosim.borrow_mut().run(10 * 120);
        self.pump(|rig| rig.delivered() == start + burst.len());
        assert_eq!(
            self.linux.0.borrow().to_linux[start..],
            burst[..],
            "frames are not lost"
        );
        for (sequence_id, frame) in (100_u16..).zip(&burst) {
            let taken = self.table.take_rx(Path::A, &event_key(frame).unwrap());
            assert_eq!(taken.is_some(), sequence_id < 104, "Sync {sequence_id}");
            self.summary.rx_timestamps += u64::from(taken.is_some());
        }
        self.summary.rx_frames += burst.len() as u64;
    }
}

/// RX and TX through the bridge: every frame byte-exact, every event frame
/// with its MAC timestamp within the documented error against the RGMII
/// pin time (RX (−4, +4] ns, plus the nanosecond truncation; TX exact up to
/// it), the per-link SFD variation in the RX latency, and a timestamp
/// queue overflow: the frames still reach Linux and every lost record is
/// counted by the MAC and by the matcher.
#[test]
#[ignore = "needs the Verilated model: fpga/mac/tests/cosim/run.py"]
fn timestamps_and_frames_through_the_rtl() {
    let mut rig = Rig::new();
    rig.check_rx(
        &[
            udp_frame(None, 319, &ptp(0, 2, 1), 0),
            udp_frame(None, 320, &ptp(8, 2, 1), 0),
            [
                vec![0xff; 6],
                vec![2, 0, 0, 0, 0, 0x20, 0x08, 0x06],
                vec![0x11; 52],
            ]
            .concat(),
            udp_frame(Some(5), 319, &ptp(1, 2, 2), 0),
            udp_frame(None, 319, &ptp(0, 1, 3), 0),
            udp_frame(None, 319, &ptp(0, 2, 4), 1000),
            udp_frame(None, 319, &ptp(0, 2, 5), 1518),
        ],
        RX_LATENCY_NS,
    );
    assert_eq!(rig.summary.rx_timestamps, 4);
    // A new link adds its SFD variation to the RX latency.
    rig.bridge.set_link(true, 16).unwrap();
    assert!(rig.linux.0.borrow().carrier);
    rig.check_rx(
        &[udp_frame(None, 319, &ptp(0, 2, 6), 0)],
        RX_LATENCY_NS + 16,
    );
    rig.check_tx(&[
        udp_frame(None, 319, &ptp(0, 2, 10), 0),
        vec![0x5a; 20],
        udp_frame(None, 319, &ptp(1, 2, 11), 0),
        udp_frame(None, 320, &ptp(8, 2, 10), 1518),
    ]);
    assert_eq!(rig.summary.tx_timestamps, 2);
    rig.check_overflow();

    let queue = rig.bridge.mac().queue_counts();
    let (rx, tx) = rig.bridge.mac().match_counts();
    assert_eq!(queue.rx_lost, 6, "{queue:?}");
    assert_eq!(
        (rx.matched, rx.missing, rx.mismatched, rx.orphaned),
        (5 + 4, 6, 0, 0),
        "{rx:?}"
    );
    assert_eq!((tx.matched, tx.missing, tx.orphaned), (2, 0, 0), "{tx:?}");
    let status = u32::from_str_radix(
        rig.ask(&format!("R {:x}", mac::STATUS))
            .split(' ')
            .next()
            .unwrap(),
        16,
    );
    assert_ne!(status.unwrap() & 0b100, 0, "RX lost-record sticky bit");
    let summary = &rig.summary;
    eprintln!(
        "COSIM-MAC rx_frames={} rx_timestamps={} tx_frames={} tx_timestamps={} rx_lost={} rx_missing={} \
         rx_error_min_ps={} rx_error_max_ps={} tx_error_max_ps={} register_accesses={}",
        summary.rx_frames,
        summary.rx_timestamps,
        summary.tx_frames,
        summary.tx_timestamps,
        queue.rx_lost,
        rx.missing,
        summary.rx_error_min_ps,
        summary.rx_error_max_ps,
        summary.tx_error_max_ps,
        rig.cosim.borrow().accesses,
    );
}

const PHY_A: PhySlot = PhySlot {
    address: 1,
    reset_bit: 0,
};
const PHY_B: PhySlot = PhySlot {
    address: 3,
    reset_bit: 1,
};

/// The Rust bring-up through `tunnel_mdio` RTL against the C++ DP83867
/// models: both PHYs configured and linked with their SFD variation, then
/// a global reset made by PHY A itself is found and repaired. Before that,
/// the C++ model's reset values equal the independent Rust model's.
#[test]
#[ignore = "needs the Verilated model: fpga/mac/tests/cosim/run.py"]
#[expect(clippy::too_many_lines, reason = "one bring-up scenario, step by step")]
fn phy_bring_up_through_the_rtl() {
    let cosim = Cosim::start();
    // Two independent encodings of the data sheet's reset values agree.
    for (n, strap) in [(0, 0x0035), (1, 0x0077)] {
        for reg in 0..0x20_u8 {
            if let Some((value, _)) = dp83867::basic_field(reg) {
                let cpp = cosim.borrow_mut().phy(n, &format!("BASIC {reg:x}"));
                assert_eq!(cpp, value, "PHY {n} register {reg:#04x}");
            }
        }
        for reg in [0x31_u16, 0x32, 0x33, 0x55, 0x86, 0xe9] {
            let (value, _) = dp83867::extended_field(reg, strap).unwrap();
            let cpp = cosim.borrow_mut().phy(n, &format!("EXT {reg:x}"));
            assert_eq!(cpp, value, "PHY {n} extended {reg:#06x}");
        }
    }
    cosim.borrow_mut().ask("PHY 0 CABLE 1 0 32");
    cosim.borrow_mut().ask("PHY 1 CABLE 1 1 32");
    let mut mdio = Mdio::open(Aperture {
        cosim: Rc::clone(&cosim),
        base: 0x2000,
    })
    .unwrap();
    let slots = [PHY_A, PHY_B];
    let mut machines = [BringUp::new(), BringUp::new()];
    let mut events: [Vec<Event>; 2] = [Vec::new(), Vec::new()];
    // Waits up to 3 ms run the RTL (reset pulse and settle); the 100 ms
    // link polls move only the machines' time.
    let mut skipped_ns = 0;
    let mut run = |machines: &mut [BringUp; 2],
                   events: &mut [Vec<Event>; 2],
                   until: &dyn Fn(&[Vec<Event>; 2]) -> bool| {
        for _ in 0..200 {
            let now = Instant::from_nanos(cosim.borrow_mut().now_ns() + skipped_ns);
            let mut next = Instant::MAX;
            for n in 0..2 {
                next = next.min(mdio.run(slots[n], &mut machines[n], now).unwrap());
                events[n].extend(std::iter::from_fn(|| machines[n].poll_event()));
            }
            if until(events) {
                return;
            }
            let wait = next.saturating_since(now);
            if wait.as_millis() < 3 {
                let cycles = u64::try_from(wait.as_nanos()).unwrap() / 8 + 1;
                cosim.borrow_mut().run(cycles);
            } else {
                skipped_ns += u64::try_from(wait.as_nanos()).unwrap();
            }
        }
        panic!("the bring-up did not finish: {events:?}");
    };
    let linked = |events: &[Vec<Event>; 2]| {
        events
            .iter()
            .all(|e| e.iter().any(|event| matches!(event, Event::LinkUp { .. })))
    };
    run(&mut machines, &mut events, &linked);
    assert_eq!(
        events[0],
        [
            Event::Identified(0x2000_a231),
            Event::Configured,
            Event::LinkUp {
                leader: false,
                sfd_variation_ns: 16
            }
        ]
    );
    assert_eq!(
        events[1][2],
        Event::LinkUp {
            leader: true,
            sfd_variation_ns: 24
        }
    );
    let check = |n: usize, rgmiidctl: u16| {
        let mut cosim = cosim.borrow_mut();
        assert_eq!(
            cosim.phy(n, "EXT 32"),
            0x00d2,
            "PHY {n}: RX delay off, TX delay on"
        );
        assert_eq!(
            cosim.phy(n, "EXT 86"),
            rgmiidctl,
            "PHY {n}: TX delay 2.00 ns"
        );
        assert_eq!(
            cosim.phy(n, "EXT e9"),
            0xdf22,
            "PHY {n}: SFD variation limit"
        );
        assert_eq!(
            cosim.phy(n, "BASIC 4"),
            0x0001,
            "PHY {n}: no 10/100, no PAUSE"
        );
        assert_eq!(
            cosim.phy(n, "BASIC 9"),
            0x0200,
            "PHY {n}: 1000 full duplex only"
        );
        assert_eq!(
            cosim.phy(n, "BASIC 11") >> 13,
            0b101,
            "PHY {n}: linked at 1000 full duplex"
        );
        let stats = cosim.ask(&format!("PHY {n} STATS"));
        let stats: Vec<u64> = stats.split(' ').map(|v| v.parse().unwrap()).collect();
        assert_eq!(
            stats[..3],
            [0, 0, 0],
            "PHY {n}: protocol errors, early frames, unmodeled writes"
        );
    };
    check(0, 0x0075);
    check(1, 0x0077);

    cosim.borrow_mut().ask("PHY 0 SWRESET 1");
    events = [Vec::new(), Vec::new()];
    run(&mut machines, &mut events, &|events: &[Vec<Event>; 2]| {
        events[0]
            .iter()
            .any(|event| matches!(event, Event::LinkUp { .. }))
    });
    assert_eq!(events[0][..2], [Event::LinkDown, Event::ResetSeen]);
    assert!(events[1].is_empty(), "PHY B: {:?}", events[1]);
    check(0, 0x0075);
    let accesses = cosim.borrow().accesses;
    let ns = cosim.borrow_mut().now_ns();
    eprintln!(
        "COSIM-PHY phys=2 reapplied=1 register_accesses={accesses} simulated_us={}",
        ns / 1000
    );
}
