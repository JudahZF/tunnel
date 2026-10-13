//! Device assembly, generic over the runtime: production and simulation
//! build a device with the same code (`docs/architecture.md` section 6).

use std::sync::Arc;

use tunnel_host::audio::AudioApp;
use tunnel_host::driver::DriverClass;
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::packet::PacketBackend;
use tunnel_host::media::types::MediaConfig;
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
use crate::device::DeviceError;
use crate::discovery::Discovery;

/// A running device's handles.
pub(crate) struct Parts {
    pub(crate) device: DeviceId,
    /// The PTP, media, product and control workers.
    pub(crate) workers: Vec<WorkerId>,
    pub(crate) status: StatusCell,
    pub(crate) port: ProductPort,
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

/// Assembles and starts one device: the PTP, media, product and control
/// drivers, wired to each other. A port that cannot be bound stops the
/// start ([PROF-29]).
pub(crate) fn assemble<R: Runtime>(
    runtime: &mut R,
    config: DeviceConfig,
    store: Arc<dyn Store>,
    discovery: Box<dyn Discovery>,
    app: Box<dyn AudioApp>,
) -> Result<Parts, DeviceError> {
    assemble_with(runtime, config, store, discovery, app, None)
}

/// As [`assemble`], with an optional packet backend: its packet half goes
/// to the media driver and its control half to the control driver. The
/// same four workers run either way.
pub(crate) fn assemble_with<R: Runtime>(
    runtime: &mut R,
    config: DeviceConfig,
    store: Arc<dyn Store>,
    discovery: Box<dyn Discovery>,
    app: Box<dyn AudioApp>,
    backend: Option<PacketBackend>,
) -> Result<Parts, DeviceError> {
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
    let ptp = PtpDriver::new(
        &mut ptp_worker.net,
        PtpSetup {
            ports: config.ports,
            ends: ptp_ends,
            clock: writer,
            host_clock: runtime.clock(),
            store: Arc::clone(&store),
            time: TimeBase::Software,
        },
    )?;
    let media_config = MediaConfig {
        port: config.ports.media,
        endpoints: config.endpoints.clone(),
        max_tx_flows: config.capabilities.max_tx_flows,
        max_rx_flows: config.capabilities.max_rx_flows,
    };
    let net = &mut media_worker.net;
    let waker = media_worker.waker.clone();
    let (media, media_handle) = match packet {
        Some(packet) => {
            MediaDriver::new_with_packet_rx(net, waker, media_config, clock.clone(), app, packet)?
        }
        None => MediaDriver::new(net, waker, media_config, clock.clone(), app)?,
    };
    let product = ProductDriver::new(
        &mut product_worker.net,
        config.ports.product,
        product_ends,
        clock.clone(),
        runtime.random(),
    )?;
    let setup = ControlSetup {
        config,
        device_id: device,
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
    runtime.start(ptp_worker, Box::new(ptp))?;
    runtime.start(media_worker, Box::new(media))?;
    runtime.start(product_worker, Box::new(product))?;
    runtime.start(control_worker, Box::new(control))?;
    Ok(Parts {
        device,
        workers,
        status,
        port,
        clock,
    })
}
