//! Client sessions: requests to one device or to the master of a system
//! ([CTL-12], [DISC-36]).

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU8;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use clap::Args;
use tunnel_core::routing::master::QueryValue;
use tunnel_core::routing::preflight::RUN_DURATION;
use tunnel_device::{
    Client, ClientConfig, ClientError, ClientIdentity, Credentials, Discovery, DiscoveryEvent,
    MdnsDiscovery, Pending, ServiceInstance,
};
use tunnel_host::net::Interfaces;
use tunnel_host::runtime::thread::ThreadRuntime;
use tunnel_types::{
    DeviceId, Dscp, ErrorCode, Interface, MulticastRange, PreflightRecord, PreflightState,
    QueryKind, SystemConfig, SystemRecord,
};

use crate::CliError;
use crate::parse::{parse_control_address, parse_dscp, parse_interface, parse_multicast_range};

/// How long the CLI waits for one answer. The client's request tracker
/// gives up first (5 s for a long request, [CTL-24]); the master holds a
/// queued request until its turn ([ROUTE-03]).
pub const REQUEST_LIMIT: Duration = Duration::from_secs(30);

/// How long a state-changing request is asked again while the master
/// answers `BUSY`: its rebuild takes about 2 s ([ROUTE-24]), a full queue
/// empties as its work commits.
const BUSY_LIMIT: Duration = Duration::from_secs(15);

/// The wait between two requests after `BUSY`.
const BUSY_RETRY: Duration = Duration::from_millis(500);

/// How often `preflight run` reads the record while a run goes on.
const PREFLIGHT_POLL: Duration = Duration::from_secs(1);

/// How long after the end of a run its results may take to show.
const PREFLIGHT_GRACE: Duration = Duration::from_secs(15);

/// How the CLI reaches the master of a system.
#[derive(Debug, Args)]
pub struct MasterArgs {
    /// The state directory of a device on this host: its system ID and key
    /// are the client's credentials (DISC-36).
    #[arg(long)]
    state_dir: PathBuf,
    /// The local path A interface, as address/prefix. Requests leave from
    /// it: a device drops control datagrams from loopback (CTL-01).
    #[arg(long, value_parser = parse_interface)]
    interface: Interface,
    /// The master's control address (not loopback, CTL-01); default: find
    /// it by mDNS (DISC-05).
    #[arg(long, value_parser = parse_control_address)]
    master: Option<SocketAddrV4>,
}

/// Values of `tunnel system-config set`. At least one is given.
#[derive(Debug, Args)]
#[group(required = true, multiple = true)]
pub struct ConfigChanges {
    /// Declared latency of hardware-class flows, in samples (key 0).
    #[arg(long)]
    latency_hardware: Option<u32>,
    /// Declared latency of host-class flows, in samples (key 1).
    #[arg(long)]
    latency_host: Option<u32>,
    /// The media multicast range, as base/prefix in 239.0.0.0/8 (key 2).
    #[arg(long, value_parser = parse_multicast_range)]
    multicast_range: Option<MulticastRange>,
    /// The DSCP of PTP messages, 0 to 63 (key 3).
    #[arg(long, value_parser = parse_dscp)]
    dscp_ptp: Option<Dscp>,
    /// The DSCP of media, 0 to 63 (key 4).
    #[arg(long, value_parser = parse_dscp)]
    dscp_media: Option<Dscp>,
    /// The DSCP of control and product datagrams, 0 to 63 (key 5).
    #[arg(long, value_parser = parse_dscp)]
    dscp_control: Option<Dscp>,
    /// The PTP multicast TTL, 1 to 255 (key 6).
    #[arg(long)]
    ptp_ttl: Option<NonZeroU8>,
    /// Every path has E2E transparent clocks or direct cables (key 7).
    #[arg(long)]
    transparent_clocks: Option<bool>,
}

impl ConfigChanges {
    /// `config` with the given values changed.
    pub fn apply(&self, config: SystemConfig) -> SystemConfig {
        SystemConfig {
            latency_hardware: self.latency_hardware.unwrap_or(config.latency_hardware),
            latency_host: self.latency_host.unwrap_or(config.latency_host),
            multicast_range: self.multicast_range.unwrap_or(config.multicast_range),
            dscp_ptp: self.dscp_ptp.unwrap_or(config.dscp_ptp),
            dscp_media: self.dscp_media.unwrap_or(config.dscp_media),
            dscp_control: self.dscp_control.unwrap_or(config.dscp_control),
            ptp_ttl: self.ptp_ttl.unwrap_or(config.ptp_ttl),
            transparent_clocks: self.transparent_clocks.unwrap_or(config.transparent_clocks),
        }
    }
}

/// A client and the runtime of its driver thread.
pub struct Session {
    /// The client. Declared first: it drops before its runtime.
    pub client: Client,
    _runtime: ThreadRuntime,
}

impl Session {
    /// A client with no system: only `CreateSystem` and Identify
    /// ([DISC-06], [DISC-09]). `None`: send from any local address.
    pub fn without_system(interface: Option<Interface>) -> Result<Self, CliError> {
        let interface = interface.unwrap_or(Interface {
            address: Ipv4Addr::UNSPECIFIED,
            prefix: 0,
        });
        let config = ClientConfig {
            identity: ClientIdentity::Random,
            credentials: None,
            master: None,
        };
        Self::start(interface, config, None)
    }

    /// A client of the system of the device in `args.state_dir`, with a
    /// random client ID ([CTL-12]). Without `--master` it finds the master
    /// by mDNS ([DISC-05]).
    pub fn of_system(args: &MasterArgs) -> Result<Self, CliError> {
        let credentials = Credentials::load(&args.state_dir)?;
        let discovery = match args.master {
            Some(_) => None,
            None => {
                Some(Box::new(MdnsDiscovery::new(args.interface.address)?) as Box<dyn Discovery>)
            }
        };
        let config = ClientConfig {
            identity: ClientIdentity::Random,
            credentials: Some(credentials),
            master: args.master,
        };
        Self::start(args.interface, config, discovery)
    }

    fn start(
        interface: Interface,
        config: ClientConfig,
        discovery: Option<Box<dyn Discovery>>,
    ) -> Result<Self, CliError> {
        let mut runtime = ThreadRuntime::new(Interfaces {
            a: interface,
            b: None,
        });
        let client = Client::start(&mut runtime, config, discovery)?;
        Ok(Self {
            client,
            _runtime: runtime,
        })
    }

    /// The system record.
    pub fn system(&self) -> Result<SystemRecord, CliError> {
        match self
            .client
            .query(QueryKind::System, None)
            .wait(REQUEST_LIMIT)?
        {
            QueryValue::System(record) => Ok(record),
            other => Err(unexpected(&other)),
        }
    }

    fn preflight_record(&self) -> Result<PreflightRecord, CliError> {
        match self
            .client
            .query(QueryKind::Preflight, None)
            .wait(REQUEST_LIMIT)?
        {
            QueryValue::Preflight(record) => Ok(record),
            other => Err(unexpected(&other)),
        }
    }

    /// Starts a preflight run on `devices` (`None`: every online device).
    /// With `wait`, reads the record until the run is done and returns it
    /// ([ROUTE-71], [NET-23]).
    pub fn preflight(
        &self,
        devices: Option<&[DeviceId]>,
        wait: bool,
    ) -> Result<Option<PreflightRecord>, CliError> {
        let before = self.preflight_record()?.run;
        ask_again_while_busy(|| self.client.run_preflight(devices.map(<[DeviceId]>::to_vec)))?;
        if !wait {
            return Ok(None);
        }
        eprintln!("tunnel: preflight runs for {} s", RUN_DURATION.as_secs());
        let end = Instant::now() + RUN_DURATION + PREFLIGHT_GRACE;
        while Instant::now() < end {
            thread::sleep(PREFLIGHT_POLL);
            let record = self.preflight_record()?;
            if record.run > before && record.state == PreflightState::Done {
                return Ok(Some(record));
            }
        }
        Err(CliError::Invalid(
            "the preflight run did not end in time".into(),
        ))
    }
}

/// A Query answer of the wrong kind.
fn unexpected(value: &QueryValue) -> CliError {
    CliError::Invalid(format!("unexpected query value: {value:?}"))
}

/// Asks `ask` again every 500 ms while the master answers `BUSY`, for up
/// to 15 s: during its rebuild, and while its queue is full ([ROUTE-03],
/// [ROUTE-24]).
pub fn ask_again_while_busy<T>(mut ask: impl FnMut() -> Pending<T>) -> Result<T, ClientError> {
    let end = Instant::now() + BUSY_LIMIT;
    loop {
        match ask().wait(REQUEST_LIMIT) {
            Err(ClientError::Rejected(error))
                if error.code.effective() == ErrorCode::Busy && Instant::now() < end =>
            {
                thread::sleep(BUSY_RETRY);
            }
            result => return result,
        }
    }
}

/// Browses for `_tunnel._udp` on `interface` for `wait`, and returns the
/// instances that are there at the end, by name ([DISC-01] to [DISC-04]).
pub fn discover(interface: Ipv4Addr, wait: Duration) -> Result<Vec<ServiceInstance>, CliError> {
    let mut discovery = MdnsDiscovery::new(interface)?;
    discovery.browse()?;
    let end = Instant::now() + wait;
    let mut found = BTreeMap::new();
    loop {
        while let Some(event) = discovery.poll_event() {
            match event {
                DiscoveryEvent::Found(instance) => {
                    found.insert(instance.name.clone(), instance);
                }
                DiscoveryEvent::Lost { name } => {
                    found.remove(&name);
                }
            }
        }
        if Instant::now() >= end {
            return Ok(found.into_values().collect());
        }
        thread::sleep(Duration::from_millis(100));
    }
}
