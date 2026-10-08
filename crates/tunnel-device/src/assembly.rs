//! Device assembly, generic over the runtime: production and simulation
//! build a device with the same code (`docs/architecture.md` section 6).

use std::sync::Arc;

use tunnel_host::audio::AudioApp;
use tunnel_host::driver::DriverClass;
use tunnel_host::media::driver::MediaDriver;
use tunnel_host::media::types::MediaConfig;
use tunnel_host::product::driver::ProductDriver;
use tunnel_host::product::port::ProductPort;
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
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
    let device = device_id(runtime, &config, &*store)?;
    let spec = |name, class| WorkerSpec { name, class };
    let mut ptp_worker = runtime.worker(spec("tunnel-ptp", DriverClass::Normal))?;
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
        },
    )?;
    let (media, media_handle) = MediaDriver::new(
        &mut media_worker.net,
        media_worker.waker.clone(),
        MediaConfig {
            port: config.ports.media,
            endpoints: config.endpoints.clone(),
            max_tx_flows: config.capabilities.max_tx_flows,
            max_rx_flows: config.capabilities.max_rx_flows,
        },
        clock.clone(),
        app,
    )?;
    let product = ProductDriver::new(
        &mut product_worker.net,
        config.ports.product,
        product_ends,
        clock.clone(),
        runtime.random(),
    )?;
    let control = ControlDriver::new(
        &mut control_worker.net,
        ControlSetup {
            config,
            device_id: device,
            store,
            ptp: ptp_control,
            media: media_handle,
            product: product_control,
            clock: clock.clone(),
            discovery,
            random: runtime.random(),
        },
    )?;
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
