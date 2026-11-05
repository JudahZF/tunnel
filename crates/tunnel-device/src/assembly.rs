//! Device assembly, generic over the runtime: production and simulation
//! build a device with the same code (`docs/architecture.md` section 6).

use std::sync::Arc;
use std::sync::mpsc::{self, Receiver};
use std::task::Waker;

use tunnel_host::audio::AudioApp;
use tunnel_host::driver::{Driver, DriverClass};
use tunnel_host::mac::model::{MacNet, WithMac};
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::handle::MediaHandle;
use tunnel_host::media::packet::{PacketBackend, PacketRx};
use tunnel_host::media::types::MediaConfig;
use tunnel_host::net::{Net, NetError};
use tunnel_host::pl::model::{LaneNet, SharedEngine, WithEngine};
use tunnel_host::product::driver::ProductDriver;
use tunnel_host::product::port::ProductPort;
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
use tunnel_host::ptp::hardware::TimeBase;
use tunnel_host::ptp_clock::{PtpClock, PtpClockWriter};
use tunnel_host::records;
use tunnel_host::runtime::{Runtime, WorkerId, WorkerSpec};
use tunnel_host::store::{Store, StoreError};
use tunnel_host::{product, ptp};
use tunnel_types::DeviceId;

use crate::config::DeviceConfig;
use crate::control::{ControlDriver, ControlSetup, StatusCell};
use crate::device::{DeviceError, ProtectSwitch};
use crate::discovery::Discovery;
use crate::hardware::{Boundary, HardwareParts};

/// The latency class that a device runs, with what it needs.
pub(crate) enum Class {
    /// Host class: software timestamps and the CPU media driver, with an
    /// optional packet backend.
    Host(Option<PacketBackend>),
    /// Hardware class (`crate::hardware`).
    Hardware(HardwareParts),
}

/// A running device's handles.
pub(crate) struct Parts {
    pub(crate) device: DeviceId,
    /// The PTP, media, product and control workers.
    pub(crate) workers: Vec<WorkerId>,
    pub(crate) status: StatusCell,
    pub(crate) port: ProductPort,
    /// The app's end of the protected-group switches (03 AB-32).
    pub(crate) switches: Receiver<ProtectSwitch>,
    /// A reader of the device's software PTP clock.
    pub(crate) clock: PtpClock,
}

/// The device ID: the configured one, else the stored one, else a random
/// one that is stored once ([DISC-08], README Identifiers).
fn device_id<R: Runtime>(
    runtime: &mut R,
    config: &DeviceConfig,
    store: &dyn Store,
) -> Result<DeviceId, StoreError> {
    if let Some(device) = config.device_id {
        return Ok(device);
    }
    match records::load::<DeviceId>(store) {
        Ok(Some(device)) => Ok(device),
        Ok(None) | Err(StoreError::Corrupt(_)) => {
            let device = DeviceId::from_random(runtime.random().array());
            records::save(store, &device)?;
            Ok(device)
        }
        Err(error) => Err(error),
    }
}

/// Assembles and starts one device of `class`: the PTP, media, product and
/// control drivers, wired to each other. A port that cannot be bound stops
/// the start ([PROF-29]).
///
/// With a packet backend its packet half goes to the media driver and its
/// control half to the control driver. The hardware class also gives the
/// PTP driver its time base and, in the simulation, puts the PL models at
/// the drivers' nets. The same four workers run either way.
pub(crate) fn assemble<R: Runtime>(
    runtime: &mut R,
    config: DeviceConfig,
    store: Arc<dyn Store>,
    discovery: Box<dyn Discovery>,
    app: Box<dyn AudioApp>,
    class: Class,
) -> Result<Parts, DeviceError> {
    let (time, backend, boundary) = match class {
        Class::Host(backend) => (TimeBase::Software, backend, None),
        Class::Hardware(parts) => (
            TimeBase::Hardware(parts.time),
            Some(parts.media),
            Some(parts.boundary),
        ),
    };
    let (mac, engine) = match boundary {
        Some(Boundary::Model { mac, engine }) => (Some(mac), Some(engine)),
        Some(Boundary::Board) | None => (None, None),
    };
    let (packet, rx_control) = backend.map_or((None, None), |backend| {
        (Some(backend.packet), Some(backend.control))
    });
    let device = device_id(runtime, &config, &*store)?;
    let spec = |name, class| WorkerSpec { name, class };
    let mut ptp_worker = runtime.worker(spec("tunnel-ptp", DriverClass::Timing))?;
    let mut media_worker = runtime.worker(spec("tunnel-media", DriverClass::Realtime))?;
    let mut product_worker = runtime.worker(spec("tunnel-product", DriverClass::Normal))?;
    let mut control_worker = runtime.worker(spec("tunnel-control", DriverClass::Normal))?;
    let (ptp_control, ptp_ends) =
        ptp::messages::wire(ptp_worker.waker.clone(), control_worker.waker.clone());
    let (product_control, product_ends, port) =
        product::messages::wire(product_worker.waker.clone(), control_worker.waker.clone());
    let writer = PtpClockWriter::new();
    let clock = writer.reader();
    let setup = PtpSetup {
        ports: config.ports,
        ends: ptp_ends,
        clock: writer,
        host_clock: runtime.clock(),
        store: Arc::clone(&store),
        time,
    };
    let ptp: Box<dyn Driver> = match mac {
        Some(mac) => {
            let driver = PtpDriver::new(&mut MacNet::new(&mut ptp_worker.net, &mac), setup)?;
            Box::new(WithMac::new(driver, mac))
        }
        None => Box::new(PtpDriver::new(&mut ptp_worker.net, setup)?),
    };
    let (media, media_handle) = media_driver(
        &mut media_worker.net,
        media_worker.waker.clone(),
        media_config(&config, control_worker.waker.clone()),
        clock.clone(),
        app,
        (packet, engine),
    )?;
    let product = ProductDriver::new(
        &mut product_worker.net,
        config.ports.product,
        product_ends,
        clock.clone(),
        runtime.random(),
    )?;
    let (switch_sender, switches) = mpsc::channel();
    let setup = ControlSetup {
        config,
        device_id: device,
        switches: switch_sender,
        store,
        ptp: ptp_control,
        media: media_handle,
        product: product_control,
        clock: clock.clone(),
        discovery,
        random: runtime.random(),
    };
    let control = match rx_control {
        Some(rx_control) => {
            ControlDriver::with_packet_rx(&mut control_worker.net, setup, rx_control)?
        }
        None => ControlDriver::new(&mut control_worker.net, setup)?,
    };
    let status = control.published();
    let workers = vec![
        ptp_worker.id(),
        media_worker.id(),
        product_worker.id(),
        control_worker.id(),
    ];
    runtime.start(ptp_worker, ptp)?;
    runtime.start(media_worker, media)?;
    runtime.start(product_worker, Box::new(product))?;
    runtime.start(control_worker, Box::new(control))?;
    Ok(Parts {
        device,
        workers,
        status,
        port,
        switches,
        clock,
    })
}

/// The media driver's configuration. The control driver's waker hears of
/// protected cuts and state changes at once (03 AB-27).
fn media_config(config: &DeviceConfig, control: Waker) -> MediaConfig {
    MediaConfig {
        port: config.ports.media,
        endpoints: config.endpoints.clone(),
        max_tx_flows: config.capabilities.max_tx_flows,
        max_rx_flows: config.capabilities.max_rx_flows,
        cut_waker: Some(control),
    }
}

/// The media driver, with the packet backend's half and, in the
/// simulation of the hardware class, the PL media lane at its net.
fn media_driver(
    net: &mut dyn Net,
    waker: Waker,
    media_config: MediaConfig,
    clock: PtpClock,
    app: Box<dyn AudioApp>,
    (packet, engine): (Option<Box<dyn PacketRx>>, Option<SharedEngine>),
) -> Result<(Box<dyn Driver>, MediaHandle), NetError> {
    Ok(match (packet, engine) {
        (Some(packet), Some(engine)) => {
            let (driver, handle) = MediaDriver::new_with_packet_rx(
                &mut LaneNet::new(net, &engine),
                waker,
                media_config,
                clock,
                app,
                packet,
            )?;
            (Box::new(WithEngine::new(driver, engine)), handle)
        }
        (Some(packet), None) => {
            let (driver, handle) =
                MediaDriver::new_with_packet_rx(net, waker, media_config, clock, app, packet)?;
            (Box::new(driver), handle)
        }
        (None, _) => {
            let (driver, handle) = MediaDriver::new(net, waker, media_config, clock, app)?;
            (Box::new(driver), handle)
        }
    })
}
