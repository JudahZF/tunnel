//! `tunnel ptp-open`: the open PTP profile (`tunnel_ptp::Profile::Open`) on
//! one interface of this host, for checks against other IEEE 1588 clocks
//! such as linuxptp `ptp4l`. It needs no system and no adoption. It binds
//! UDP 319 and 320, so it needs root or `CAP_NET_BIND_SERVICE`.

use std::fmt::{self, Formatter};
use std::sync::Arc;
use std::task::Waker;
use std::thread;
use std::time::Duration;

use clap::Args;
use serde_json::{Value, json};
use tunnel_host::config::Ports;
use tunnel_host::driver::DriverClass;
use tunnel_host::net::Interfaces;
use tunnel_host::ptp::driver::{PtpDriver, PtpSetup};
use tunnel_host::ptp::hardware::TimeBase;
use tunnel_host::ptp::messages::{self, PtpCommand, PtpEvent, PtpStatus};
use tunnel_host::ptp_clock::PtpClockWriter;
use tunnel_host::runtime::thread::ThreadRuntime;
use tunnel_host::runtime::{Runtime, WorkerSpec};
use tunnel_host::store::MemoryStore;
use tunnel_ptp::{ClockConfig, OpenMaster, Profile, StoredClock};
use tunnel_types::{ClockRole, DeviceId, Epoch, Interface, LatencyClass};

use crate::CliError;
use crate::parse::{parse_device_id, parse_interface};
use crate::report::{Format, Name, Report, ToJson};

/// How often `tunnel ptp-open` prints the clock state.
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// `tunnel ptp-open`.
#[derive(Debug, Args)]
pub struct PtpOpenArgs {
    /// The interface, as address/prefix.
    #[arg(long, value_parser = parse_interface)]
    interface: Interface,
    /// The PTP domain, 0 to 127 (the AES67 default is 0).
    #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u8).range(0..=127))]
    domain: u8,
    /// Be master while no better master is on the network, with the AES67
    /// media profile intervals and clockClass 248. Without it, only follow.
    #[arg(long)]
    master: bool,
    /// The master's priority1.
    #[arg(long, default_value_t = 250, requires = "master")]
    priority1: u8,
    /// The PTP clockIdentity, 16 hex digits; default: a random one.
    #[arg(long, value_parser = parse_device_id)]
    device_id: Option<DeviceId>,
}

/// Runs the open-profile clock until interrupted, and prints its Status
/// every second.
pub fn run(args: &PtpOpenArgs, format: Format) -> Result<(), CliError> {
    let mut runtime = ThreadRuntime::new(Interfaces {
        a: args.interface,
        b: None,
    });
    let mut random = runtime.random();
    let mut worker = runtime
        .worker(WorkerSpec {
            name: "tunnel-ptp",
            class: DriverClass::Timing,
        })
        .map_err(|error| CliError::Invalid(error.to_string()))?;
    // This thread polls the events: nothing to wake.
    let (mut control, ends) = messages::wire(worker.waker.clone(), Waker::noop().clone());
    let driver = PtpDriver::new(
        &mut worker.net,
        PtpSetup {
            ports: Ports::default(),
            ends,
            clock: PtpClockWriter::new(),
            host_clock: runtime.clock(),
            // The open profile stores nothing.
            store: Arc::new(MemoryStore::new()),
            time: TimeBase::Software,
        },
    )
    .map_err(|error| CliError::Invalid(format!("bind PTP ports 319 and 320: {error}")))?;
    runtime
        .start(worker, Box::new(driver))
        .map_err(|error| CliError::Invalid(error.to_string()))?;

    let device_id = args
        .device_id
        .unwrap_or_else(|| DeviceId::from_random(random.array()));
    let master = args.master.then(|| OpenMaster {
        priority1: args.priority1,
        ..OpenMaster::default()
    });
    control.commands.send(PtpCommand::Start {
        config: ClockConfig {
            device_id,
            profile: Profile::Open { master },
            domain: args.domain,
            latency_class: LatencyClass::Host,
            transparent_clocks: false,
            // TAI − UTC since 2017. A master announces it as valid, so a
            // follower such as ptp4l takes it from the master.
            utc_offset: Some(37),
            seed: u64::from_le_bytes(random.array()),
        },
        stored: StoredClock {
            role: ClockRole {
                priority1: ClockRole::PRIORITY1_NOT_MASTER_CAPABLE,
                priority2: ClockRole::PRIORITY2_DEFAULT,
            },
            epoch: Epoch(0),
        },
    });
    format.print(&Started {
        device_id,
        domain: args.domain,
        master,
    })?;
    loop {
        control.commands.send(PtpCommand::TakeStatus);
        thread::sleep(STATUS_INTERVAL);
        while let Some(event) = control.events.try_recv() {
            if let PtpEvent::Status(Some(status)) = event {
                format.print(&status)?;
            }
        }
    }
}

/// The first line of `tunnel ptp-open`.
struct Started {
    device_id: DeviceId,
    domain: u8,
    master: Option<OpenMaster>,
}

impl ToJson for Started {
    fn to_json(&self) -> Value {
        json!({
            "device_id": self.device_id.to_json(),
            "domain": self.domain,
            "priority1": self.master.map(|master| master.priority1),
        })
    }
}

impl Report for Started {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let role = match self.master {
            Some(master) => format!("master-capable, priority1 {}", master.priority1),
            None => "follower".into(),
        };
        writeln!(
            f,
            "open PTP clock {} on domain {}: {role}",
            self.device_id, self.domain
        )
    }
}

impl ToJson for PtpStatus {
    fn to_json(&self) -> Value {
        json!({
            "state": self.state.to_json(),
            "offset_ns": self.offset_ns,
            "grandmaster": self.grandmaster.to_json(),
        })
    }
}

impl Report for PtpStatus {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:<9} offset {:>9} ns",
            self.state.name(),
            self.offset_ns
        )?;
        match self.grandmaster {
            Some(grandmaster) => writeln!(f, "  grandmaster {grandmaster}"),
            None => writeln!(f),
        }
    }
}
