//! The PipeWire side of the card: the main loop thread, the two streams,
//! and the pacing thread that drives them.

use std::cell::RefCell;
use std::io::Cursor;
use std::ptr::{self, NonNull};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError, mpsc};
use std::thread::{self, JoinHandle};

use pipewire::channel::{self, Sender};
use pipewire::context::ContextRc;
use pipewire::core::CoreRc;
use pipewire::keys;
use pipewire::main_loop::MainLoopRc;
use pipewire::properties::{PropertiesBox, properties};
use pipewire::spa::param::audio::AudioFormat;
use pipewire::spa::pod::serialize::PodSerializer;
use pipewire::spa::pod::{Object, Pod, Property, Value, ValueArray};
use pipewire::spa::sys as spa_sys;
use pipewire::spa::utils::{Direction, Id};
use pipewire::stream::{Stream, StreamFlags, StreamListener, StreamRc, StreamState};
use pipewire::sys as pw_sys;
use rtrb::{Consumer, Producer, RingBuffer};
use rustix::time::{ClockId, clock_gettime};
use tunnel_host::audio::bridge::{BridgeStats, CaptureReader, PlaybackWriter};
use tunnel_host::clock::Clock;
use tunnel_host::driver::Period;
use tunnel_host::ptp_clock::PtpClock;
use tunnel_host::runtime::priority;
use tunnel_types::{MediaTime, SampleRate};

use crate::pacing::{Cycle, Pacer, Step};
use crate::{SoundCardConfig, SoundCardError, SoundCardStats};

/// The `SCHED_FIFO` priority of the pacing thread: below the network
/// thread, above the socket readers ([PROF-35]).
const PACING_PRIORITY: u8 = 75;

/// Bytes per sample: `S24_32`, 24-bit values in 32-bit words, as Tunnel
/// carries them in memory.
const SAMPLE_BYTES: usize = 4;

/// The planned cycles that the capture node has not taken yet.
const CYCLE_QUEUE: usize = 4;

/// The graph priority of the capture node: above every sound card, so that
/// a hardware device in its graph follows it.
const DRIVER_PRIORITY: &str = "40000";

/// The default-device priority: low, so that the desktop does not move its
/// audio to the network when the card starts.
const SESSION_PRIORITY: &str = "100";

/// A command to the card's thread.
#[derive(Debug)]
pub(crate) enum Command {
    /// Run at this system rate, or remove the nodes.
    Rate(Option<SampleRate>),
    /// End the thread.
    Stop,
}

/// What the card's thread needs.
pub(crate) struct Setup {
    pub config: SoundCardConfig,
    pub capture: Arc<CaptureReader>,
    pub playback: Option<Arc<PlaybackWriter>>,
    pub ptp: PtpClock,
    pub host: Arc<dyn Clock>,
    pub shared: Arc<Shared>,
}

/// State that the card's threads share, and the card's counters.
#[derive(Debug, Default)]
pub(crate) struct Shared {
    /// The system rate of the nodes in Hz; 0 without nodes.
    rate: AtomicU32,
    /// The capture stream is streaming: the pacing thread may start
    /// cycles.
    streaming: AtomicBool,
    driving: AtomicBool,
    /// The capture block of the last cycle that the card ran, and a count
    /// of those cycles: the playback node of the same cycle reads them.
    block: AtomicU64,
    ran: AtomicU64,
    cycles: AtomicU64,
    resyncs: AtomicU64,
    foreign: AtomicU64,
    pacing: Mutex<Option<String>>,
    error: Mutex<Option<String>>,
}

impl Shared {
    pub(crate) fn stats(&self, bridge: BridgeStats) -> SoundCardStats {
        let text = |cell: &Mutex<Option<String>>| {
            cell.lock().unwrap_or_else(PoisonError::into_inner).clone()
        };
        SoundCardStats {
            rate: SampleRate::from_hz(self.rate.load(Ordering::Relaxed)),
            streaming: self.streaming.load(Ordering::Relaxed),
            driving: self.driving.load(Ordering::Relaxed),
            cycles: self.cycles.load(Ordering::Relaxed),
            resyncs: self.resyncs.load(Ordering::Relaxed),
            foreign: self.foreign.load(Ordering::Relaxed),
            pacing: text(&self.pacing),
            error: text(&self.error),
            bridge,
        }
    }

    fn set_text(cell: &Mutex<Option<String>>, text: Option<String>) {
        *cell.lock().unwrap_or_else(PoisonError::into_inner) = text;
    }
}

/// Starts the card's thread. Returns when it is connected to PipeWire, or
/// with the error that stopped it.
pub(crate) fn spawn(setup: Setup) -> Result<(Sender<Command>, JoinHandle<()>), SoundCardError> {
    let (commands, receiver) = channel::channel();
    let (ready, started) = mpsc::sync_channel(1);
    let thread = thread::Builder::new()
        .name(String::from("tunnel-pipewire"))
        .spawn(move || {
            pipewire::init();
            let connected = MainLoopRc::new(None).and_then(|main_loop| {
                let context = ContextRc::new(&main_loop, None)?;
                let core = context.connect_rc(None)?;
                Ok((main_loop, context, core))
            });
            let (main_loop, _context, core) = match connected {
                Ok(parts) => parts,
                Err(error) => {
                    let _ = ready.send(Err(SoundCardError::from(error)));
                    return;
                }
            };
            let shared = Arc::clone(&setup.shared);
            let errors = core
                .add_listener_local()
                .error(move |_, _, _, message| {
                    Shared::set_text(&shared.error, Some(message.to_owned()));
                })
                .register();
            let card = Rc::new(RefCell::new(Card {
                _errors: errors,
                core,
                setup,
                graph: None,
            }));
            let _commands = receiver.attach(main_loop.loop_(), {
                let card = Rc::clone(&card);
                let main_loop = main_loop.clone();
                move |command| match command {
                    Command::Rate(rate) => card.borrow_mut().set_rate(rate),
                    Command::Stop => main_loop.quit(),
                }
            });
            let _ = ready.send(Ok(()));
            main_loop.run();
            // The pacing thread and the streams go before the core.
            card.borrow_mut().graph = None;
        })?;
    match started.recv() {
        Ok(Ok(())) => Ok((commands, thread)),
        Ok(Err(error)) => {
            let _ = thread.join();
            Err(error)
        }
        Err(_) => {
            let _ = thread.join();
            Err(SoundCardError::PipeWire(String::from(
                "the PipeWire thread ended at start",
            )))
        }
    }
}

/// The card on its thread: the core, and the nodes of the current rate.
///
/// The core's listener is the first field, so it drops before the core.
struct Card {
    _errors: pipewire::core::Listener,
    core: CoreRc,
    setup: Setup,
    graph: Option<Graph>,
}

impl Card {
    fn set_rate(&mut self, rate: Option<SampleRate>) {
        if self.graph.as_ref().map(|graph| graph.rate) == rate {
            return;
        }
        self.graph = None;
        let shared = &self.setup.shared;
        shared.streaming.store(false, Ordering::Release);
        shared.driving.store(false, Ordering::Relaxed);
        shared
            .rate
            .store(rate.map_or(0, SampleRate::hz), Ordering::Relaxed);
        let Some(rate) = rate else {
            return;
        };
        match Graph::start(&self.core, &self.setup, rate) {
            Ok(graph) => self.graph = Some(graph),
            Err(error) => {
                shared.rate.store(0, Ordering::Relaxed);
                Shared::set_text(&shared.error, Some(error.to_string()));
            }
        }
    }
}

/// The nodes at one rate, and the pacing thread that drives them.
///
/// The fields drop in order: the pacing thread stops before the capture
/// stream goes, and each stream's listeners go before the stream.
struct Graph {
    rate: SampleRate,
    _pacing: Pacing,
    _capture: CaptureNode,
    _playback: Option<PlaybackNode>,
}

struct CaptureNode {
    _process: StreamListener<CaptureState>,
    _events: StreamListener<()>,
    stream: StreamRc,
}

struct PlaybackNode {
    _process: StreamListener<PlaybackState>,
    _stream: StreamRc,
}

impl Graph {
    fn start(core: &CoreRc, setup: &Setup, rate: SampleRate) -> Result<Self, SoundCardError> {
        let config = &setup.config;
        let (producer, consumer) = RingBuffer::new(CYCLE_QUEUE);
        let capture = capture_node(core, setup, rate, consumer)?;
        let playback = setup
            .playback
            .as_ref()
            .map(|writer| playback_node(core, setup, rate, Arc::clone(writer)))
            .transpose()?;
        let stream = NonNull::new(capture.stream.as_raw_ptr())
            .ok_or_else(|| SoundCardError::PipeWire(String::from("no capture stream")))?;
        let pacing = Pacing::start(PacingSetup {
            stream: StreamPtr(stream),
            ptp: setup.ptp.clone(),
            host: Arc::clone(&setup.host),
            pacer: Pacer::new(config.quantum, rate),
            period: Period {
                frames: config.quantum,
                rate: rate.hz(),
            },
            cycles: producer,
            shared: Arc::clone(&setup.shared),
        })?;
        Ok(Self {
            rate,
            _pacing: pacing,
            _capture: capture,
            _playback: playback,
        })
    }
}

/// The node name of `role` on the card named `name`: `tunnel.<name>.<role>`
/// with every character that is not a letter or a digit as `_`.
fn node_name(name: &str, role: &str) -> String {
    let name: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("tunnel.{name}.{role}")
}

/// The properties that both nodes share: one group, so one driver, at the
/// system rate and the card's quantum.
fn properties(
    config: &SoundCardConfig,
    rate: SampleRate,
    role: &str,
    class: &str,
) -> PropertiesBox {
    let quantum = config.quantum.to_string();
    let hz = rate.hz().to_string();
    properties! {
        *keys::MEDIA_TYPE => "Audio",
        *keys::MEDIA_CLASS => class,
        *keys::NODE_NAME => node_name(&config.name, role),
        *keys::NODE_DESCRIPTION => format!("{} (Tunnel)", config.name),
        *keys::NODE_GROUP => node_name(&config.name, "group"),
        *keys::NODE_ALWAYS_PROCESS => "true",
        *keys::NODE_RATE => format!("1/{hz}"),
        *keys::NODE_FORCE_RATE => hz.as_str(),
        *keys::NODE_LOCK_RATE => "true",
        *keys::NODE_FORCE_QUANTUM => quantum.as_str(),
        *keys::NODE_LOCK_QUANTUM => "true",
        *keys::PRIORITY_DRIVER => DRIVER_PRIORITY,
        *keys::PRIORITY_SESSION => SESSION_PRIORITY,
    }
}

/// The stream format: `S24_32` in native byte order, interleaved, at the
/// system rate. One channel is mono, two are front left and right, and more
/// are AUX0 onwards.
fn format(rate: SampleRate, channels: u16) -> Result<Vec<u8>, SoundCardError> {
    let format = if cfg!(target_endian = "little") {
        AudioFormat::S24_32LE
    } else {
        AudioFormat::S24_32BE
    };
    let positions = match channels {
        1 => vec![Id(spa_sys::SPA_AUDIO_CHANNEL_MONO)],
        2 => vec![
            Id(spa_sys::SPA_AUDIO_CHANNEL_FL),
            Id(spa_sys::SPA_AUDIO_CHANNEL_FR),
        ],
        _ => (0..u32::from(channels))
            .map(|channel| Id(spa_sys::SPA_AUDIO_CHANNEL_AUX0 + channel))
            .collect(),
    };
    let hz = i32::try_from(rate.hz()).unwrap_or(i32::MAX);
    let object = Object {
        type_: spa_sys::SPA_TYPE_OBJECT_Format,
        id: spa_sys::SPA_PARAM_EnumFormat,
        properties: vec![
            Property::new(
                spa_sys::SPA_FORMAT_mediaType,
                Value::Id(Id(spa_sys::SPA_MEDIA_TYPE_audio)),
            ),
            Property::new(
                spa_sys::SPA_FORMAT_mediaSubtype,
                Value::Id(Id(spa_sys::SPA_MEDIA_SUBTYPE_raw)),
            ),
            Property::new(
                spa_sys::SPA_FORMAT_AUDIO_format,
                Value::Id(Id(format.as_raw())),
            ),
            Property::new(spa_sys::SPA_FORMAT_AUDIO_rate, Value::Int(hz)),
            Property::new(
                spa_sys::SPA_FORMAT_AUDIO_channels,
                Value::Int(i32::from(channels)),
            ),
            Property::new(
                spa_sys::SPA_FORMAT_AUDIO_position,
                Value::ValueArray(ValueArray::Id(positions)),
            ),
        ],
    };
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(object))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|error| SoundCardError::PipeWire(format!("format: {error:?}")))
}

/// Connects `stream` with the format for `channels` channels.
fn connect(
    stream: &Stream,
    direction: Direction,
    flags: StreamFlags,
    rate: SampleRate,
    channels: u16,
) -> Result<(), SoundCardError> {
    let bytes = format(rate, channels)?;
    let pod = Pod::from_bytes(&bytes)
        .ok_or_else(|| SoundCardError::PipeWire(String::from("format pod")))?;
    stream.connect(
        direction,
        None,
        flags | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
        &mut [pod],
    )?;
    Ok(())
}

/// The capture node's state on the data thread.
struct CaptureState {
    reader: Arc<CaptureReader>,
    cycles: Consumer<Cycle>,
    /// The stream's `SPA_IO_Position` area, or null.
    position: Arc<AtomicPtr<spa_sys::spa_io_position>>,
    /// One cycle of interleaved samples.
    samples: Vec<i32>,
    /// `CLOCK_MONOTONIC` at host time zero, in nanoseconds: PipeWire's
    /// timestamps are on that clock.
    monotonic: u64,
    rate: SampleRate,
    shared: Arc<Shared>,
}

fn capture_node(
    core: &CoreRc,
    setup: &Setup,
    rate: SampleRate,
    cycles: Consumer<Cycle>,
) -> Result<CaptureNode, SoundCardError> {
    let config = &setup.config;
    let channels = setup.capture.channels();
    let stream = StreamRc::new(
        core.clone(),
        &node_name(&config.name, "capture"),
        properties(config, rate, "capture", "Audio/Source"),
    )?;
    let position = Arc::new(AtomicPtr::new(ptr::null_mut()));
    let shared = &setup.shared;
    let state = CaptureState {
        reader: Arc::clone(&setup.capture),
        cycles,
        position: Arc::clone(&position),
        samples: vec![0; config.quantum as usize * usize::from(channels)],
        monotonic: monotonic_origin(&*setup.host),
        rate,
        shared: Arc::clone(shared),
    };
    let process = stream
        .add_local_listener_with_user_data(state)
        .process(capture_process)
        .register()?;
    // State and IO changes come on the main loop: they share no user data
    // with the process call on the data thread.
    let events = stream
        .add_local_listener_with_user_data(())
        .state_changed({
            let shared = Arc::clone(shared);
            move |_, (), _, state| {
                shared
                    .streaming
                    .store(state == StreamState::Streaming, Ordering::Release);
                if let StreamState::Error(error) = state {
                    Shared::set_text(&shared.error, Some(error));
                }
            }
        })
        .io_changed(move |_, (), id, area, _| {
            if id == spa_sys::SPA_IO_Position {
                position.store(area.cast(), Ordering::Release);
            }
        })
        .register()?;
    connect(
        &stream,
        Direction::Output,
        StreamFlags::DRIVER,
        rate,
        channels,
    )?;
    Ok(CaptureNode {
        _process: process,
        _events: events,
        stream,
    })
}

/// The capture node's process call, on the data thread: for the cycle that
/// the pacing thread started, sets the graph clock and fills the buffer
/// from the capture ring. In a cycle that another driver started it gives
/// nothing.
///
/// Each trigger of the pacing thread makes one process call, so each call
/// takes one planned cycle, in order: a data thread that runs late still
/// runs every block.
fn capture_process(stream: &Stream, state: &mut CaptureState) {
    let Ok(cycle) = state.cycles.pop() else {
        state.shared.foreign.fetch_add(1, Ordering::Relaxed);
        return;
    };
    if let Some(position) = NonNull::new(state.position.load(Ordering::Acquire)) {
        // SAFETY: the pointer is the stream's live position area, which
        // PipeWire gave in `io_changed`. The stream drives the graph and
        // this cycle has not started: until this call returns, no other
        // thread uses the clock.
        let clock = unsafe { &mut (*position.as_ptr()).clock };
        set_clock(clock, &cycle, state.rate, state.monotonic);
    }
    state.shared.block.store(cycle.block.0, Ordering::Relaxed);
    state.shared.ran.fetch_add(1, Ordering::Release);

    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let Some(data) = buffer.datas_mut().first_mut() else {
        return;
    };
    let channels = usize::from(state.reader.channels());
    let stride = channels * SAMPLE_BYTES;
    let Some(bytes) = data.data() else {
        return;
    };
    let frames = (cycle.frames as usize)
        .min(bytes.len() / stride)
        .min(state.samples.len() / channels);
    let samples = &mut state.samples[..frames * channels];
    state.reader.read(cycle.block, samples);
    for (out, sample) in bytes.chunks_exact_mut(SAMPLE_BYTES).zip(samples.iter()) {
        out.copy_from_slice(&sample.to_ne_bytes());
    }
    let chunk = data.chunk_mut();
    *chunk.offset_mut() = 0;
    *chunk.stride_mut() = i32::try_from(stride).unwrap_or(i32::MAX);
    *chunk.size_mut() = u32::try_from(frames * stride).unwrap_or(u32::MAX);
}

/// Sets the graph clock for `cycle`, as a driver does before each cycle:
/// the position is the media time of the cycle's capture block, and the
/// rate and duration stay the card's.
fn set_clock(clock: &mut spa_sys::spa_io_clock, cycle: &Cycle, rate: SampleRate, monotonic: u64) {
    let rate = spa_sys::spa_fraction {
        num: 1,
        denom: rate.hz(),
    };
    let duration = u64::from(cycle.frames);
    clock.nsec = monotonic.saturating_add(cycle.due.as_nanos());
    clock.rate = rate;
    clock.position = cycle.block.0;
    clock.duration = duration;
    clock.delay = 0;
    clock.rate_diff = cycle.rate_diff;
    clock.next_nsec = monotonic.saturating_add(cycle.next.as_nanos());
    clock.target_rate = rate;
    clock.target_duration = duration;
}

/// `CLOCK_MONOTONIC` at host time zero, in nanoseconds. The host clock of
/// a device reads the same OS clock from its own origin.
fn monotonic_origin(host: &dyn Clock) -> u64 {
    let now = clock_gettime(ClockId::Monotonic);
    let nanos = u64::try_from(now.tv_sec).unwrap_or_default() * 1_000_000_000
        + u64::try_from(now.tv_nsec).unwrap_or_default();
    nanos.saturating_sub(host.now().as_nanos())
}

/// The playback node's state on the data thread.
struct PlaybackState {
    writer: Arc<PlaybackWriter>,
    /// One cycle of interleaved samples.
    samples: Vec<i32>,
    /// The playback offset O.
    offset: u64,
    /// `Shared::ran` at the last cycle that the node wrote.
    last: u64,
    shared: Arc<Shared>,
}

fn playback_node(
    core: &CoreRc,
    setup: &Setup,
    rate: SampleRate,
    writer: Arc<PlaybackWriter>,
) -> Result<PlaybackNode, SoundCardError> {
    let config = &setup.config;
    let channels = writer.channels();
    let stream = StreamRc::new(
        core.clone(),
        &node_name(&config.name, "playback"),
        properties(config, rate, "playback", "Audio/Sink"),
    )?;
    let state = PlaybackState {
        writer,
        samples: vec![0; config.quantum as usize * usize::from(channels)],
        offset: config.playback_offset(),
        last: setup.shared.ran.load(Ordering::Acquire),
        shared: Arc::clone(&setup.shared),
    };
    let process = stream
        .add_local_listener_with_user_data(state)
        .process(playback_process)
        .register()?;
    // Not a driver: the group puts it in the capture node's graph.
    connect(
        &stream,
        Direction::Input,
        StreamFlags::empty(),
        rate,
        channels,
    )?;
    Ok(PlaybackNode {
        _process: process,
        _stream: stream,
    })
}

/// The playback node's process call, on the data thread: in a cycle that
/// the card started, writes one cycle of frames (the buffer's audio, then
/// zeros) to the playback ring at the playback offset from the cycle's
/// capture block.
fn playback_process(stream: &Stream, state: &mut PlaybackState) {
    let Some(mut buffer) = stream.dequeue_buffer() else {
        return;
    };
    let ran = state.shared.ran.load(Ordering::Acquire);
    if ran == state.last {
        return;
    }
    state.last = ran;
    let block = state.shared.block.load(Ordering::Relaxed);
    state.samples.fill(0);
    if let Some(data) = buffer.datas_mut().first_mut() {
        let chunk = data.chunk();
        let offset = chunk.offset() as usize;
        let size = chunk.size() as usize;
        if let Some(bytes) = data
            .data()
            .and_then(|bytes| bytes.get(offset..offset + size))
        {
            for (sample, word) in state
                .samples
                .iter_mut()
                .zip(bytes.chunks_exact(SAMPLE_BYTES))
            {
                *sample = i32::from_ne_bytes([word[0], word[1], word[2], word[3]]);
            }
        }
    }
    state.writer.write(
        MediaTime(block.saturating_add(state.offset)),
        &state.samples,
    );
}

/// The capture stream, for the pacing thread.
struct StreamPtr(NonNull<pw_sys::pw_stream>);

// SAFETY: PipeWire lets a helper thread call `pw_stream_is_driving` and
// `pw_stream_trigger_process` ("Driving the graph" in pipewire/stream.h).
// The pacing thread calls nothing else, and `Graph` stops the thread before
// it destroys the stream.
unsafe impl Send for StreamPtr {}

struct PacingSetup {
    stream: StreamPtr,
    ptp: PtpClock,
    host: Arc<dyn Clock>,
    pacer: Pacer,
    period: Period,
    cycles: Producer<Cycle>,
    shared: Arc<Shared>,
}

/// The pacing thread. Dropping it stops and joins the thread.
struct Pacing {
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Pacing {
    fn start(setup: PacingSetup) -> Result<Self, SoundCardError> {
        let stop = Arc::new(AtomicBool::new(false));
        let thread = thread::Builder::new()
            .name(String::from("tunnel-pw-pacing"))
            .spawn({
                let stop = Arc::clone(&stop);
                move || pace(setup, &stop)
            })?;
        Ok(Self {
            stop,
            thread: Some(thread),
        })
    }
}

impl Drop for Pacing {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Starts each cycle when it is due, until `stop`.
fn pace(mut setup: PacingSetup, stop: &AtomicBool) {
    let promotion = priority::promote(PACING_PRIORITY, setup.period);
    let granted = match &promotion {
        Ok(promotion) => promotion.granted.clone(),
        Err(refusal) => format!("normal priority: real-time refused ({refusal})"),
    };
    Shared::set_text(&setup.shared.pacing, Some(granted));
    while !stop.load(Ordering::Relaxed) {
        let wake = match setup.pacer.step(&setup.ptp.mapping(), setup.host.now()) {
            Step::Run(cycle) => {
                start_cycle(&mut setup, cycle);
                cycle.next
            }
            Step::Wait(at) => at,
        };
        let left = wake.saturating_since(setup.host.now());
        if !left.is_zero() {
            thread::sleep(left);
        }
    }
}

/// Starts `cycle` when the capture stream streams and drives its graph.
fn start_cycle(setup: &mut PacingSetup, cycle: Cycle) {
    let shared = &setup.shared;
    if cycle.resync {
        shared.resyncs.fetch_add(1, Ordering::Relaxed);
    }
    if !shared.streaming.load(Ordering::Acquire) {
        return;
    }
    // SAFETY: see `StreamPtr`.
    let driving = unsafe { pw_sys::pw_stream_is_driving(setup.stream.0.as_ptr()) };
    shared.driving.store(driving, Ordering::Relaxed);
    // A full queue means that the data thread took no cycle for a while:
    // start no more until it does.
    if !driving || setup.cycles.push(cycle).is_err() {
        return;
    }
    // SAFETY: see `StreamPtr`.
    unsafe { pw_sys::pw_stream_trigger_process(setup.stream.0.as_ptr()) };
    shared.cycles.fetch_add(1, Ordering::Relaxed);
}
