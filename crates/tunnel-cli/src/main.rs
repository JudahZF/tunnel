//! `tunnel`: the host tool of Tunnel v0 (`docs/architecture.md` section
//! 13).
//!
//! - `tunnel run` runs one host device on this host ([`tunnel_device::Device`])
//!   and prints its state every second, with the cycle lateness of
//!   [PROF-39] and the arrival margins of its RX flows.
//! - `tunnel ptp-open` runs only a PTP clock of the open profile
//!   (`tunnel_ptp::Profile::Open`), follower or master, and prints its
//!   state and offset every second: an interoperability check with other
//!   IEEE 1588 clocks.
//! - Every other command is one client request ([`tunnel_device::Client`]):
//!   `create-system` and `identify` need no system; the master requests take
//!   the credentials of a device on this host from its state directory
//!   ([DISC-36]). A state-changing request that gets `BUSY` is asked again
//!   ([ROUTE-03], [ROUTE-24]).
//!
//! Output is text for people, or JSON with `--json` (one object per line).

mod master;
mod parse;
mod ptp_open;
mod report;
mod run;
#[cfg(all(feature = "pipewire", target_os = "linux"))]
mod sound_card;

use std::net::{Ipv4Addr, SocketAddrV4};
use std::num::NonZeroU16;
use std::process::ExitCode;
use std::time::Duration;

use clap::{ArgGroup, Args, Parser, Subcommand, ValueEnum};
use tunnel_device::{ClientError, DeviceError, DiscoveryError};
use tunnel_host::store::StoreError;
use tunnel_types::{
    BackupChange, DeviceId, EndpointId, ErrorBody, Interface, QueryKind, RoleChanges, RouteOp,
    RouteOpKind, RoutePolicy, RouteRange, SampleRate, SinkGrant,
};

use crate::master::{ConfigChanges, MasterArgs, REQUEST_LIMIT, Session, ask_again_while_busy};
use crate::parse::{
    parse_control_address, parse_device_id, parse_endpoint_id, parse_grant, parse_interface,
    parse_rate,
};
use crate::ptp_open::PtpOpenArgs;
use crate::report::{Created, Done, Format, Identified};
use crate::run::RunArgs;

/// The `tunnel` command.
#[derive(Debug, Parser)]
#[command(name = "tunnel", version, about = "Tunnel v0 host tool")]
struct Cli {
    /// Print JSON, one object per line, instead of text.
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run a host device until interrupted; print its state every second.
    Run(RunArgs),
    /// Run an open-profile PTP clock (IEEE 1588 default profile, AES67)
    /// until interrupted; print its state and offset every second.
    PtpOpen(PtpOpenArgs),
    /// Create a system on the device of this host (`CreateSystem` over
    /// loopback, DISC-09, DISC-10).
    CreateSystem {
        /// The device's control port.
        #[arg(long, default_value_t = tunnel_types::constants::CONTROL_PORT)]
        port: u16,
        /// The system sample rate: 48000 or 96000.
        #[arg(long, default_value = "48000", value_parser = parse_rate)]
        rate: SampleRate,
        /// The PTP domain, 0 to 127 (default 84).
        #[arg(long, value_parser = clap::value_parser!(u8).range(0..=127))]
        domain: Option<u8>,
    },
    /// Identify the device at a control address (DISC-06).
    Identify {
        /// The device's control address. Not a loopback address: a device
        /// drops every request but `CreateSystem` from loopback (CTL-01).
        #[arg(value_parser = parse_control_address)]
        address: SocketAddrV4,
        /// The local interface to send from, as address/prefix; default:
        /// any.
        #[arg(long, value_parser = parse_interface)]
        interface: Option<Interface>,
    },
    /// List the Tunnel devices on the link (mDNS, DISC-01 to DISC-03).
    Discover {
        /// The local interface address to browse on.
        #[arg(long)]
        interface: Ipv4Addr,
        /// How long to browse, in seconds.
        #[arg(long, default_value_t = 3)]
        seconds: u64,
    },
    /// Adopt a device into the system (DISC-18).
    Adopt {
        /// The device ID, 16 hex digits.
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        /// The device's control address (not loopback, CTL-01).
        #[arg(value_parser = parse_control_address)]
        address: SocketAddrV4,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Release a device from the system (DISC-34).
    Release {
        /// The device ID, 16 hex digits.
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Add or remove a range of routes (ROUTE-35).
    Route(RouteArgs),
    /// Make a device the active host of an endpoint (ROUTE-58).
    SetActive {
        /// The endpoint ID (UUID).
        #[arg(value_parser = parse_endpoint_id)]
        endpoint: EndpointId,
        /// The device ID, 16 hex digits.
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Hand the master role to another device (ROUTE-18).
    Handover {
        /// The device ID of the new master, 16 hex digits.
        #[arg(value_parser = parse_device_id)]
        device: DeviceId,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Name or clear the backup master (ROUTE-17).
    Backup {
        /// The device ID of the new backup, 16 hex digits.
        #[arg(value_parser = parse_device_id, required_unless_present = "clear")]
        device: Option<DeviceId>,
        /// Clear the backup: the system has none.
        #[arg(long, conflicts_with = "device")]
        clear: bool,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// List what the master knows (ROUTE-69).
    List {
        /// What to list.
        #[arg(value_enum)]
        what: ListArg,
        /// Only records of this device (ROUTE-70).
        #[arg(long, value_parser = parse_device_id)]
        device: Option<DeviceId>,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Show the last Status of every device (ROUTE-62, ROUTE-69).
    ///
    /// Clock state and offset, links, drop counters and the arrival margin
    /// of each RX flow. The cycle lateness is a local diagnostic that is not
    /// in Status: `tunnel run` prints it (PROF-39).
    Telemetry {
        /// Only the record of this device (ROUTE-70).
        #[arg(long, value_parser = parse_device_id)]
        device: Option<DeviceId>,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Read or change the system config (ROUTE-67, 08 section 3).
    SystemConfig {
        #[command(subcommand)]
        action: SystemConfigAction,
    },
    /// Run the network preflight or read its results (ROUTE-71, NET-23,
    /// NET-24).
    Preflight {
        #[command(subcommand)]
        action: PreflightAction,
    },
    /// Read, replace or remove the route policy (05 section 8.6).
    ///
    /// With a policy, the master refuses routes that it does not grant
    /// (DENIED). With none, every route is allowed. It is admission
    /// control, not security.
    RoutePolicy {
        #[command(subcommand)]
        action: RoutePolicyAction,
    },
}

#[derive(Debug, Subcommand)]
enum RoutePolicyAction {
    /// Print the route policy.
    Show {
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Replace the route policy (ROUTE-82). A source with no grant gets no
    /// sink. Routes that the new policy refuses are removed in the same
    /// transaction.
    #[command(group(ArgGroup::new("policy").required(true).multiple(true)))]
    Set {
        /// A grant: SOURCE=SINK (endpoint UUIDs) or SOURCE=DEVICE (16 hex
        /// digits: every sink while that device hosts it). Repeat it for
        /// more grants.
        #[arg(long = "allow", value_name = "GRANT", value_parser = parse_grant, group = "policy")]
        grants: Vec<(EndpointId, SinkGrant)>,
        /// Set a policy with no rules: refuse every route.
        #[arg(long, group = "policy", conflicts_with = "grants")]
        deny_all: bool,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Remove the route policy: every route is allowed again.
    Clear {
        #[command(flatten)]
        master: MasterArgs,
    },
}

#[derive(Debug, Subcommand)]
enum SystemConfigAction {
    /// Print the committed system config.
    Get {
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Change some values; the others keep their committed values.
    Set {
        #[command(flatten)]
        changes: ConfigChanges,
        #[command(flatten)]
        master: MasterArgs,
    },
}

#[derive(Debug, Subcommand)]
enum PreflightAction {
    /// Start a run, wait for its end (60 s) and print the results.
    Run {
        /// A device under test; default: every online device.
        #[arg(long = "device", value_parser = parse_device_id)]
        devices: Vec<DeviceId>,
        /// Return when the test flows are committed; do not wait for the
        /// results.
        #[arg(long)]
        no_wait: bool,
        #[command(flatten)]
        master: MasterArgs,
    },
    /// Print the current or last run, with the PF-2 and PF-4 results of
    /// now.
    Show {
        #[command(flatten)]
        master: MasterArgs,
    },
}

/// `tunnel route`: `count` channels from `source_first` of the source to
/// `sink_first` of the sink.
#[derive(Debug, Args)]
struct RouteArgs {
    /// Add or remove.
    #[arg(value_enum)]
    op: RouteOpArg,
    /// The source endpoint ID (UUID).
    #[arg(value_parser = parse_endpoint_id)]
    source: EndpointId,
    /// The first source channel.
    source_first: u16,
    /// The sink endpoint ID (UUID).
    #[arg(value_parser = parse_endpoint_id)]
    sink: EndpointId,
    /// The first sink channel.
    sink_first: u16,
    /// The number of channels.
    count: NonZeroU16,
    #[command(flatten)]
    master: MasterArgs,
}

impl RouteArgs {
    fn op(&self) -> RouteOp {
        RouteOp {
            kind: match self.op {
                RouteOpArg::Add => RouteOpKind::Add,
                RouteOpArg::Remove => RouteOpKind::Remove,
            },
            range: RouteRange {
                source: self.source,
                source_first: self.source_first,
                sink: self.sink,
                sink_first: self.sink_first,
                count: self.count,
            },
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum RouteOpArg {
    Add,
    Remove,
}

/// The record kinds of `tunnel list`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ListArg {
    System,
    Devices,
    Endpoints,
    Routes,
    Flows,
}

impl From<ListArg> for QueryKind {
    fn from(what: ListArg) -> Self {
        match what {
            ListArg::System => Self::System,
            ListArg::Devices => Self::Devices,
            ListArg::Endpoints => Self::Endpoints,
            ListArg::Routes => Self::Routes,
            ListArg::Flows => Self::Flows,
        }
    }
}

/// Why a command failed.
#[derive(Debug, thiserror::Error)]
enum CliError {
    /// The responder answered Error ([CTL-28]).
    #[error("rejected: {}", report::describe_error(.0))]
    Rejected(ErrorBody),
    /// Any other client failure.
    #[error(transparent)]
    Client(ClientError),
    /// The device cannot start.
    #[error(transparent)]
    Device(#[from] DeviceError),
    /// The state directory cannot be read.
    #[error("state directory: {0}")]
    Store(#[from] StoreError),
    /// mDNS cannot start.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
    /// stdout cannot take the output.
    #[error("output: {0}")]
    Output(#[from] std::io::Error),
    /// The arguments do not fit, or the master gave an answer that the
    /// command cannot use.
    #[error("{0}")]
    Invalid(String),
}

impl From<ClientError> for CliError {
    fn from(error: ClientError) -> Self {
        match error {
            ClientError::Rejected(body) => Self::Rejected(body),
            other => Self::Client(other),
        }
    }
}

fn execute(command: Command, format: Format) -> Result<(), CliError> {
    match command {
        Command::Run(args) => run::run(&args, format)?,
        Command::PtpOpen(args) => ptp_open::run(&args, format)?,
        Command::CreateSystem { port, rate, domain } => {
            let session = Session::without_system(None)?;
            let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
            let system = session
                .client
                .create_system(address, rate, domain)
                .wait(REQUEST_LIMIT)?;
            format.print(&Created {
                system,
                address,
                rate,
                domain,
            })?;
        }
        Command::Identify { address, interface } => {
            let session = Session::without_system(interface)?;
            let reply = session.client.identify(address).wait(REQUEST_LIMIT)?;
            format.print(&Identified { address, reply })?;
        }
        Command::Discover { interface, seconds } => {
            let found = master::discover(interface, Duration::from_secs(seconds))?;
            format.print(&found)?;
        }
        Command::Adopt {
            device,
            address,
            master,
        } => {
            let session = Session::of_system(&master)?;
            ask_again_while_busy(|| session.client.adopt(device, address))?;
            format.print(&Done::Adopted(device))?;
        }
        Command::Release { device, master } => {
            let session = Session::of_system(&master)?;
            ask_again_while_busy(|| session.client.release(device))?;
            format.print(&Done::Released(device))?;
        }
        Command::Route(args) => {
            let session = Session::of_system(&args.master)?;
            format.print(&ask_again_while_busy(|| {
                session.client.route(vec![args.op()])
            })?)?;
        }
        Command::SetActive {
            endpoint,
            device,
            master,
        } => {
            let session = Session::of_system(&master)?;
            format.print(&ask_again_while_busy(|| {
                session.client.set_active(endpoint, device)
            })?)?;
        }
        Command::Handover { device, master } => {
            let changes = RoleChanges {
                master: Some(device),
                ..RoleChanges::default()
            };
            set_roles(&master, &changes, format)?;
        }
        Command::Backup { device, master, .. } => {
            // Clap gives exactly one of the device and --clear.
            let changes = RoleChanges {
                backup: Some(device.map_or(BackupChange::Clear, BackupChange::Name)),
                ..RoleChanges::default()
            };
            set_roles(&master, &changes, format)?;
        }
        Command::List {
            what,
            device,
            master,
        } => {
            let session = Session::of_system(&master)?;
            format.print(
                &session
                    .client
                    .query(what.into(), device)
                    .wait(REQUEST_LIMIT)?,
            )?;
        }
        Command::Telemetry { device, master } => {
            let session = Session::of_system(&master)?;
            format.print(
                &session
                    .client
                    .query(QueryKind::Telemetry, device)
                    .wait(REQUEST_LIMIT)?,
            )?;
        }
        Command::SystemConfig { action } => system_config(action, format)?,
        Command::Preflight { action } => preflight(action, format)?,
        Command::RoutePolicy { action } => route_policy(action, format)?,
    }
    Ok(())
}

/// `SetRoles` ([ROUTE-17], [ROUTE-18]).
fn set_roles(master: &MasterArgs, changes: &RoleChanges, format: Format) -> Result<(), CliError> {
    let session = Session::of_system(master)?;
    format.print(&ask_again_while_busy(|| {
        session.client.set_roles(changes.clone())
    })?)?;
    Ok(())
}

fn system_config(action: SystemConfigAction, format: Format) -> Result<(), CliError> {
    match action {
        SystemConfigAction::Get { master } => {
            let session = Session::of_system(&master)?;
            format.print(&session.system()?.system_config)?;
        }
        SystemConfigAction::Set { changes, master } => {
            let session = Session::of_system(&master)?;
            let config = changes.apply(session.system()?.system_config);
            format.print(&ask_again_while_busy(|| {
                session.client.set_system_config(config)
            })?)?;
        }
    }
    Ok(())
}

/// Query kind route-policy ([ROUTE-69]) and `SetRoutePolicy` ([ROUTE-82]).
fn route_policy(action: RoutePolicyAction, format: Format) -> Result<(), CliError> {
    let (policy, master) = match action {
        RoutePolicyAction::Show { master } => {
            let session = Session::of_system(&master)?;
            let value = session
                .client
                .query(QueryKind::RoutePolicy, None)
                .wait(REQUEST_LIMIT)?;
            return Ok(format.print(&value)?);
        }
        // `--deny-all` gives no grants: a policy with no rules.
        RoutePolicyAction::Set { grants, master, .. } => {
            (RoutePolicy::Rules(grants.into_iter().collect()), master)
        }
        RoutePolicyAction::Clear { master } => (RoutePolicy::Open, master),
    };
    let session = Session::of_system(&master)?;
    format.print(&ask_again_while_busy(|| {
        session.client.set_route_policy(policy.clone())
    })?)?;
    Ok(())
}

fn preflight(action: PreflightAction, format: Format) -> Result<(), CliError> {
    match action {
        PreflightAction::Run {
            devices,
            no_wait,
            master,
        } => {
            let session = Session::of_system(&master)?;
            let devices = (!devices.is_empty()).then_some(devices.as_slice());
            match session.preflight(devices, !no_wait)? {
                Some(record) => format.print(&record)?,
                None => format.print(&Done::PreflightStarted)?,
            }
        }
        PreflightAction::Show { master } => {
            let session = Session::of_system(&master)?;
            let record = session
                .client
                .query(QueryKind::Preflight, None)
                .wait(REQUEST_LIMIT)?;
            format.print(&record)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let format = if cli.json {
        Format::Json
    } else {
        Format::Human
    };
    match execute(cli.command, format) {
        Ok(()) => ExitCode::SUCCESS,
        // The reader of the output has gone (`tunnel list devices | head`).
        Err(CliError::Output(error)) if error.kind() == std::io::ErrorKind::BrokenPipe => {
            ExitCode::SUCCESS
        }
        Err(error) => {
            format.print_error(&error);
            ExitCode::FAILURE
        }
    }
}
