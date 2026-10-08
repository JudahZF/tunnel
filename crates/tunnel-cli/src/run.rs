//! `tunnel run`: one host device on this host (09 section 5.3).

use std::fmt::{self, Formatter};
use std::net::SocketAddrV4;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use tunnel_device::{Adoption, Device, DeviceConfig, DeviceStatus};
use tunnel_host::audio::AudioApp;
use tunnel_host::audio::apps::{Loopback, Silence, TestPattern};
#[cfg(all(feature = "pipewire", target_os = "linux"))]
use tunnel_host::audio::bridge::BridgePort;
use tunnel_host::config::Ports;
use tunnel_host::net::Interfaces;
use tunnel_types::constants::{
    CONTROL_PORT, MEDIA_PORT, PRODUCT_PORT, PTP_EVENT_PORT, PTP_GENERAL_PORT,
};
use tunnel_types::{DeviceId, EndpointDecl, EndpointId, EndpointKind, Interface, SampleRate};

use crate::CliError;
use crate::parse::{
    EndpointArg, parse_control_address, parse_device_id, parse_endpoint, parse_interface,
    parse_rate,
};
use crate::report::{Format, Name, Report, ToJson, media_human};
#[cfg(all(feature = "pipewire", target_os = "linux"))]
use crate::sound_card::CardArgs;

/// How often `tunnel run` prints the device's state.
const STATUS_INTERVAL: Duration = Duration::from_secs(1);

/// The most configured master addresses ([DISC-12]).
const MAX_MASTER_ADDRESSES: usize = 4;

/// `tunnel run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// The device name (`device-info` key 0, the mDNS instance name).
    #[arg(long)]
    name: String,
    /// A fixed device ID, 16 hex digits; default: the stored one, else a
    /// random one that is stored once (DISC-08).
    #[arg(long, value_parser = parse_device_id)]
    device_id: Option<DeviceId>,
    /// The path A interface, as address/prefix.
    #[arg(long, value_parser = parse_interface)]
    interface: Interface,
    /// The path B interface, as address/prefix. With it the device declares
    /// A/B redundancy (capabilities key 6, AB-01).
    #[arg(long, value_parser = parse_interface)]
    interface_b: Option<Interface>,
    /// The state directory (PROF-20, PROF-25).
    #[arg(long)]
    state_dir: PathBuf,
    /// The control port.
    #[arg(long, default_value_t = CONTROL_PORT)]
    control_port: u16,
    /// The media port.
    #[arg(long, default_value_t = MEDIA_PORT)]
    media_port: u16,
    /// The product channel port.
    #[arg(long, default_value_t = PRODUCT_PORT)]
    product_port: u16,
    /// The PTP event port.
    #[arg(long, default_value_t = PTP_EVENT_PORT)]
    ptp_event_port: u16,
    /// The PTP general port.
    #[arg(long, default_value_t = PTP_GENERAL_PORT)]
    ptp_general_port: u16,
    /// A source endpoint, as label:channels or label:channels:uuid. Without
    /// a UUID the device gets a new `UUIDv7` at each start: pass the printed
    /// one to keep its routes.
    #[arg(long = "source", value_parser = parse_endpoint)]
    sources: Vec<EndpointArg>,
    /// A sink endpoint, as label:channels or label:channels:uuid.
    #[arg(long = "sink", value_parser = parse_endpoint)]
    sinks: Vec<EndpointArg>,
    /// What the app does with the audio.
    #[arg(long, value_enum, default_value_t = AppMode::Silence)]
    app: AppMode,
    /// The system rate of the impulse marker: 48000 or 96000 (CONF-08).
    #[arg(long, value_parser = parse_rate, required_if_eq("app", "impulse"))]
    marker_rate: Option<SampleRate>,
    /// A configured master control address for routed subnets, up to 4
    /// (DISC-12).
    #[arg(long = "master-address", value_parser = parse_control_address)]
    master_addresses: Vec<SocketAddrV4>,
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    #[command(flatten)]
    card: CardArgs,
}

/// The app of `tunnel run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum AppMode {
    /// Send silence.
    Silence,
    /// Loop the first sink back to the first source with no delay
    /// (CONF-08 `loopback`).
    Loopback,
    /// The test pattern on the first source (10 section 2.4).
    Pattern,
    /// The test pattern with the impulse marker on channel 0 (CONF-08
    /// `impulse`).
    Impulse,
    /// A PipeWire sound card: the first sink to its capture node, its
    /// playback node to the first source (09 section 5.5).
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    #[value(name = "pipewire")]
    PipeWire,
}

impl AppMode {
    fn name(self) -> &'static str {
        match self {
            Self::Silence => "silence",
            Self::Loopback => "loopback",
            Self::Pattern => "pattern",
            Self::Impulse => "impulse",
            #[cfg(all(feature = "pipewire", target_os = "linux"))]
            Self::PipeWire => "pipewire",
        }
    }
}

/// What runs on the network thread, and the sound card's side of it.
struct App {
    network: Box<dyn AudioApp>,
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    card: Option<BridgePort>,
}

/// One declared endpoint, and whether this start made its ID.
struct Declared {
    decl: EndpointDecl,
    new_id: bool,
}

impl RunArgs {
    /// The sources, then the sinks: the app indexes them in this order.
    fn endpoints(&self) -> Vec<Declared> {
        let sources = self.sources.iter().map(|arg| (EndpointKind::Source, arg));
        let sinks = self.sinks.iter().map(|arg| (EndpointKind::Sink, arg));
        sources
            .chain(sinks)
            .map(|(kind, arg)| Declared {
                decl: EndpointDecl {
                    id: arg
                        .id
                        .unwrap_or_else(|| EndpointId(uuid::Uuid::now_v7().into_bytes())),
                    kind,
                    channel_count: arg.channels.get(),
                    label: arg.label.clone(),
                    channel_labels: None,
                },
                new_id: arg.id.is_none(),
            })
            .collect()
    }

    /// The host profile (09 section 5.3) with these interfaces, ports and
    /// endpoints.
    fn config(&self, endpoints: &[Declared]) -> Result<DeviceConfig, CliError> {
        if self.master_addresses.len() > MAX_MASTER_ADDRESSES {
            return Err(CliError::Invalid(format!(
                "at most {MAX_MASTER_ADDRESSES} master addresses (DISC-12)"
            )));
        }
        let interfaces = Interfaces {
            a: self.interface,
            b: self.interface_b,
        };
        let mut config = DeviceConfig::host(&self.name, interfaces);
        config.capabilities.ab = self.interface_b.is_some();
        config.ports = Ports {
            control: self.control_port,
            media: self.media_port,
            product: self.product_port,
            ptp_event: self.ptp_event_port,
            ptp_general: self.ptp_general_port,
        };
        config.endpoints = endpoints.iter().map(|e| e.decl.clone()).collect();
        config.master_addresses.clone_from(&self.master_addresses);
        config.device_id = self.device_id;
        Ok(config)
    }

    /// The app on the first source and the first sink.
    fn app(&self) -> Result<App, CliError> {
        let source = (!self.sources.is_empty()).then_some(0);
        let sink = (!self.sinks.is_empty()).then_some(self.sources.len());
        let needs =
            |what: &str| CliError::Invalid(format!("the {} app needs {what}", self.app.name()));
        #[cfg(all(feature = "pipewire", target_os = "linux"))]
        let mut card = None;
        let network: Box<dyn AudioApp> = match self.app {
            AppMode::Silence => Box::new(Silence),
            AppMode::Pattern => Box::new(TestPattern::new(
                source.ok_or_else(|| needs("a --source"))?,
                None,
            )),
            AppMode::Impulse => Box::new(TestPattern::new(
                source.ok_or_else(|| needs("a --source"))?,
                self.marker_rate,
            )),
            AppMode::Loopback => Box::new(Loopback::new(
                sink.ok_or_else(|| needs("a --sink"))?,
                source.ok_or_else(|| needs("a --source"))?,
            )),
            #[cfg(all(feature = "pipewire", target_os = "linux"))]
            AppMode::PipeWire => {
                let (network, port) = self.card.bridge(&self.name, &self.sources, &self.sinks)?;
                card = Some(port);
                Box::new(network)
            }
        };
        Ok(App {
            network,
            #[cfg(all(feature = "pipewire", target_os = "linux"))]
            card,
        })
    }
}

/// Starts the device, prints what it declares, then prints its state every
/// second until the process is stopped or stdout closes. The stored state
/// survives a stop at any time ([PROF-20]).
pub fn run(args: &RunArgs, format: Format) -> Result<(), CliError> {
    let endpoints = args.endpoints();
    let config = args.config(&endpoints)?;
    let app = args.app()?;
    let device = Device::start(config.clone(), &args.state_dir, app.network)?;
    format.print(&Started {
        device: device.id(),
        config,
        endpoints,
        app: args.app,
    })?;
    #[cfg(all(feature = "pipewire", target_os = "linux"))]
    let card = app
        .card
        .map(|port| args.card.start(&args.name, port, &device))
        .transpose()?;
    let start = Instant::now();
    loop {
        thread::sleep(STATUS_INTERVAL);
        let status = device.status();
        #[cfg(all(feature = "pipewire", target_os = "linux"))]
        let adoption = status.adoption;
        format.print(&Running {
            uptime: start.elapsed(),
            status,
        })?;
        #[cfg(all(feature = "pipewire", target_os = "linux"))]
        if let Some(card) = &card {
            format.print(&card.update(adoption))?;
        }
    }
}

/// What a started device declares.
struct Started {
    device: DeviceId,
    config: DeviceConfig,
    endpoints: Vec<Declared>,
    app: AppMode,
}

impl ToJson for Started {
    fn to_json(&self) -> Value {
        let ports = self.config.ports;
        let endpoints: Vec<Value> = self
            .endpoints
            .iter()
            .map(|declared| {
                let mut value = declared.decl.to_json();
                value["new_id"] = declared.new_id.into();
                value
            })
            .collect();
        json!({
            "event": "started",
            "device": self.device.to_json(),
            "name": self.config.info.name,
            "interfaces": {
                "a": self.config.interfaces.a.to_json(),
                "b": self.config.interfaces.b.to_json(),
            },
            "ports": {
                "control": ports.control,
                "media": ports.media,
                "product": ports.product,
                "ptp_event": ports.ptp_event,
                "ptp_general": ports.ptp_general,
            },
            "endpoints": endpoints,
            "app": self.app.name(),
            "master_addresses": self.config.master_addresses.to_json(),
        })
    }
}

impl Report for Started {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let Interface { address, prefix } = self.config.interfaces.a;
        let ports = self.config.ports;
        writeln!(
            f,
            "device {} \"{}\" on {address}/{prefix}",
            self.device, self.config.info.name
        )?;
        if let Some(Interface { address, prefix }) = self.config.interfaces.b {
            writeln!(f, "  path B on {address}/{prefix}")?;
        }
        writeln!(
            f,
            "  ports: control {}, media {}, product {}, PTP {} and {}",
            ports.control, ports.media, ports.product, ports.ptp_event, ports.ptp_general
        )?;
        for Declared { decl, new_id } in &self.endpoints {
            writeln!(
                f,
                "  {} {} \"{}\", {} channels",
                decl.kind.name(),
                decl.id,
                decl.label,
                decl.channel_count
            )?;
            if *new_id {
                writeln!(
                    f,
                    "    new ID: give {}:{}:{} to keep it",
                    decl.label, decl.channel_count, decl.id
                )?;
            }
        }
        writeln!(f, "  app: {}", self.app.name())
    }
}

/// The state of a running device, once per second.
struct Running {
    uptime: Duration,
    status: DeviceStatus,
}

impl ToJson for Running {
    fn to_json(&self) -> Value {
        let status = &self.status;
        let adoption = match status.adoption {
            Adoption::Unadopted => Value::Null,
            Adoption::Adopted {
                system,
                sample_rate,
                ptp_domain,
            } => json!({
                "system": system.to_json(),
                "sample_rate": sample_rate.to_json(),
                "ptp_domain": ptp_domain,
            }),
        };
        json!({
            "event": "status",
            "uptime_s": self.uptime.as_secs(),
            "device": status.device.to_json(),
            "adoption": adoption,
            "clock": status.clock.to_json(),
            "grandmaster": status.grandmaster.to_json(),
            "master": status.master,
            "accepted_epoch": status.accepted_epoch.0,
            "table_version": status.table_version.to_json(),
            "registered": status.registered,
            "links": status.links.to_json(),
            "media": status.media.to_json(),
        })
    }
}

impl Report for Running {
    fn human(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let status = &self.status;
        let adoption = match status.adoption {
            Adoption::Unadopted => "unadopted".to_owned(),
            Adoption::Adopted {
                system,
                sample_rate,
                ..
            } => format!("system {system} at {} Hz", sample_rate.hz()),
        };
        let clock = status.clock.map_or("off", Name::name);
        let role = if status.master {
            "master"
        } else if status.registered {
            "registered"
        } else {
            "not registered"
        };
        writeln!(
            f,
            "{:>6} s  {adoption}, clock {}, {role}, epoch {}, table {}/{}",
            self.uptime.as_secs(),
            clock,
            status.accepted_epoch.0,
            status.table_version.epoch.0,
            status.table_version.txn.0,
        )?;
        match &status.media {
            Some(media) => media_human(f, media),
            None => Ok(()),
        }
    }
}
