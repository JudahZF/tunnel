//! The client.

mod driver;

use std::io;
use std::net::SocketAddrV4;
use std::path::Path;
use std::sync::mpsc;
use std::task::Waker;
use std::time::Duration;

use tunnel_control::{
    AdoptRequest, CreateSystem, IdentifyReply, Message, ProtectSide, ReleaseRequest,
    ResolveEndpoint, RouteRequest, RunPreflight, SetActive, SetProtection, SetRoutePolicy,
    SetSystemConfig,
};
use tunnel_host::driver::DriverClass;
use tunnel_host::net::NetError;
use tunnel_host::records;
use tunnel_host::runtime::{Runtime, RuntimeError, WorkerSpec};
use tunnel_host::store::{FileStore, Store, StoreError, StoreKey};
use tunnel_routing::master::QueryValue;
use tunnel_types::cbor::{self, CborError};
use tunnel_types::{
    DeviceId, EndpointId, ErrorBody, GroupId, ProtectGroups, QueryKind, ResolveReply, RoleChanges,
    RouteOp, RoutePolicy, SampleRate, Side, SystemConfig, SystemId, SystemKey, TxnReply,
};

use self::driver::{Answer, Call, ClientDriver, Request, Target};
use crate::discovery::{Discovery, DiscoveryError};

/// The sender ID of a client ([CTL-12]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ClientIdentity {
    /// A random client ID, kept for the life of the client.
    Random,
    /// A device that acts as a client uses its device ID.
    Device(DeviceId),
}

/// The system ID and system key that tagged requests need ([DISC-36]).
#[derive(Clone, Debug)]
pub struct Credentials {
    /// The system ID.
    pub system: SystemId,
    /// The system key. Keep it as a secret ([PROF-28]).
    pub key: SystemKey,
}

impl Credentials {
    /// The credentials of a device on this host, from its state directory:
    /// the operator action of [DISC-36] for a CLI on the device's host.
    ///
    /// # Errors
    ///
    /// [`StoreError`] when the directory has no valid membership.
    pub fn load(state_dir: &Path) -> Result<Self, StoreError> {
        let not_found = |reason| StoreError::Io {
            key: StoreKey::Membership,
            source: io::Error::new(io::ErrorKind::NotFound, reason),
        };
        // Opening makes a missing directory; a read must not.
        if !state_dir.is_dir() {
            return Err(not_found("no state directory"));
        }
        let store = FileStore::open(state_dir).map_err(|source| StoreError::Io {
            key: StoreKey::Membership,
            source,
        })?;
        Self::from_store(&store)?.ok_or_else(|| not_found("the device is not adopted"))
    }

    /// The credentials in a device's store, or `None` when it is not
    /// adopted.
    pub(crate) fn from_store(store: &dyn Store) -> Result<Option<Self>, StoreError> {
        let membership = records::load::<records::Membership>(store)?;
        let key = records::load::<SystemKey>(store)?;
        Ok(membership.zip(key).map(|(membership, key)| Self {
            system: membership.system,
            key,
        }))
    }
}

/// How a client starts.
#[derive(Clone, Debug)]
pub struct ClientConfig {
    /// The sender ID.
    pub identity: ClientIdentity,
    /// The system credentials. `None`: only pre-adoption requests
    /// (`CreateSystem`, `Identify`).
    pub credentials: Option<Credentials>,
    /// The master's control address. `None`: find it by mDNS, an instance
    /// with this system's `sys` and `m=1` ([DISC-05]). The client follows
    /// `NOT_MASTER` key 3 ([CTL-30]).
    pub master: Option<SocketAddrV4>,
}

/// A client error.
#[derive(Debug, thiserror::Error)]
pub enum ClientError {
    /// The request got no response by its deadline ([CTL-24]).
    #[error("no response")]
    NoResponse,
    /// The responder replied Error. An unlisted code acts as `INTERNAL`
    /// ([CTL-48]).
    #[error("rejected: {0:?}")]
    Rejected(ErrorBody),
    /// No master address is configured or found.
    #[error("no master found")]
    NoMaster,
    /// The request needs system credentials.
    #[error("the request needs system credentials")]
    NoCredentials,
    /// [`Pending::wait`] gave up.
    #[error("timed out")]
    Timeout,
    /// The client's driver stopped.
    #[error("the client stopped")]
    Stopped,
    /// A reply did not decode.
    #[error("bad reply: {0}")]
    BadReply(&'static str),
    /// The client's socket cannot be bound.
    #[error(transparent)]
    Net(#[from] NetError),
    /// The client's driver cannot start.
    #[error(transparent)]
    Runtime(#[from] RuntimeError),
    /// mDNS fails.
    #[error(transparent)]
    Discovery(#[from] DiscoveryError),
}

/// The reply to one request, when it comes.
pub struct Pending<T> {
    reply: mpsc::Receiver<Result<T, ClientError>>,
}

impl<T> std::fmt::Debug for Pending<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending").finish_non_exhaustive()
    }
}

impl<T> Pending<T> {
    /// The reply, or `None` while it has not come. In the simulation, run
    /// the scheduler between calls (`SimSystem::wait` does).
    pub fn try_take(&mut self) -> Option<Result<T, ClientError>> {
        match self.reply.try_recv() {
            Ok(reply) => Some(reply),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => Some(Err(ClientError::Stopped)),
        }
    }

    /// Waits up to `timeout` for the reply. Production only: in the
    /// simulation nothing moves while the caller waits.
    ///
    /// # Errors
    ///
    /// The request's error, or [`ClientError::Timeout`].
    pub fn wait(self, timeout: Duration) -> Result<T, ClientError> {
        match self.reply.recv_timeout(timeout) {
            Ok(reply) => reply,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(ClientError::Timeout),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(ClientError::Stopped),
        }
    }
}

/// A client: a driver with its own control socket on path A and on
/// loopback, a request tracker ([CTL-22] to [CTL-27]) and chunked reads
/// ([CTL-40] to [CTL-44]). Requests return at once with a [`Pending`].
/// Dropping the client stops its driver's work and closes its sockets.
#[derive(Debug)]
pub struct Client {
    /// `None` only while the client drops.
    calls: Option<mpsc::Sender<Call>>,
    waker: Waker,
}

impl Drop for Client {
    /// Closes the call channel first, then wakes the driver, so that it
    /// sees the channel closed, closes its sockets and stays idle.
    fn drop(&mut self) {
        drop(self.calls.take());
        self.waker.wake_by_ref();
    }
}

/// A reply that is not the expected response type.
fn unexpected<T>(_: Answer) -> Result<T, ClientError> {
    Err(ClientError::BadReply("unexpected response type"))
}

impl Client {
    /// Starts a client driver on `runtime`.
    ///
    /// # Errors
    ///
    /// [`ClientError::Net`] and [`ClientError::Runtime`].
    pub fn start<R: Runtime>(
        runtime: &mut R,
        config: ClientConfig,
        discovery: Option<Box<dyn Discovery>>,
    ) -> Result<Self, ClientError> {
        let mut worker = runtime.worker(WorkerSpec {
            name: "tunnel-client",
            class: DriverClass::Normal,
        })?;
        let (calls, inbox) = mpsc::channel();
        let driver =
            ClientDriver::new(&mut worker.net, config, discovery, inbox, runtime.random())?;
        let waker = worker.waker.clone();
        runtime.start(worker, Box::new(driver))?;
        Ok(Self {
            calls: Some(calls),
            waker,
        })
    }

    /// Hands one request to the driver. `decode` turns the response into
    /// the caller's value; an Error response is [`ClientError::Rejected`].
    fn ask<T, F>(&self, target: Target, request: Request, decode: F) -> Pending<T>
    where
        T: Send + 'static,
        F: FnOnce(Answer) -> Result<T, ClientError> + Send + 'static,
    {
        let (sender, reply) = mpsc::channel();
        let call = Call {
            target,
            request,
            reply: Box::new(move |answer| {
                // The caller may have dropped its Pending: nobody waits.
                let _ = sender.send(answer.and_then(decode));
            }),
        };
        // A closed channel drops the call, and with it the sender: the
        // Pending then reports Stopped.
        if self
            .calls
            .as_ref()
            .is_some_and(|calls| calls.send(call).is_ok())
        {
            self.waker.wake_by_ref();
        }
        Pending { reply }
    }

    /// `CreateSystem` to the device at `device`, a loopback address of this
    /// host ([DISC-09], [DISC-10]).
    pub fn create_system(
        &self,
        device: SocketAddrV4,
        rate: SampleRate,
        ptp_domain: Option<u8>,
    ) -> Pending<SystemId> {
        let message = Message::CreateSystem(CreateSystem {
            sample_rate: rate,
            ptp_domain,
        });
        self.ask(
            Target::Address(device),
            Request::Single(message),
            |answer| match answer {
                Answer::Message(Message::CreateSystemReply(reply)) => Ok(reply.system),
                other => unexpected(other),
            },
        )
    }

    /// `Identify` to an address ([DISC-06]).
    pub fn identify(&self, address: SocketAddrV4) -> Pending<IdentifyReply> {
        self.ask(
            Target::Address(address),
            Request::Single(Message::Identify),
            |answer| match answer {
                Answer::Message(Message::IdentifyReply(reply)) => Ok(reply),
                other => unexpected(other),
            },
        )
    }

    /// A master request whose success is Ack.
    fn ask_ack(&self, message: Message) -> Pending<()> {
        self.ask(
            Target::Master,
            Request::Single(message),
            |answer| match answer {
                Answer::Message(Message::Ack) => Ok(()),
                other => unexpected(other),
            },
        )
    }

    /// A master request whose success is `TxnReply`.
    fn ask_txn(&self, message: Message) -> Pending<TxnReply> {
        self.ask(
            Target::Master,
            Request::Single(message),
            |answer| match answer {
                Answer::Message(Message::TxnReply(reply)) => Ok(reply),
                other => unexpected(other),
            },
        )
    }

    /// `AdoptRequest`: the master adopts `device` at `address` ([DISC-18]).
    pub fn adopt(&self, device: DeviceId, address: SocketAddrV4) -> Pending<()> {
        self.ask_ack(Message::AdoptRequest(AdoptRequest { device, address }))
    }

    /// `ReleaseRequest` ([DISC-34]).
    pub fn release(&self, device: DeviceId) -> Pending<()> {
        self.ask_ack(Message::ReleaseRequest(ReleaseRequest { device }))
    }

    /// `RouteRequest` ([ROUTE-35]).
    pub fn route(&self, ops: Vec<RouteOp>) -> Pending<TxnReply> {
        self.ask_txn(Message::RouteRequest(RouteRequest { ops }))
    }

    /// `SetActive` ([ROUTE-58]).
    pub fn set_active(&self, endpoint: EndpointId, device: DeviceId) -> Pending<TxnReply> {
        self.ask_txn(Message::SetActive(SetActive { endpoint, device }))
    }

    /// `SetRoles`: hand over the master role, name or clear the backup, set
    /// priority2 ([ROUTE-17] to [ROUTE-19], [ROUTE-72]).
    pub fn set_roles(&self, roles: RoleChanges) -> Pending<TxnReply> {
        self.ask_txn(Message::SetRoles(roles))
    }

    /// `SetSystemConfig` ([ROUTE-67]).
    pub fn set_system_config(&self, config: SystemConfig) -> Pending<TxnReply> {
        self.ask_txn(Message::SetSystemConfig(SetSystemConfig { config }))
    }

    /// `SetRoutePolicy`: replace the route policy, or remove it with
    /// [`RoutePolicy::Open`] ([ROUTE-82]). Routes that the new policy
    /// refuses go in the same transaction.
    pub fn set_route_policy(&self, policy: RoutePolicy) -> Pending<TxnReply> {
        self.ask_txn(Message::SetRoutePolicy(SetRoutePolicy { policy }))
    }

    /// `SetProtection`: replace every protected group ([ROUTE-86]). One
    /// transaction writes the groups to every device and builds the main and
    /// backup flows of their protected routes ([ROUTE-87], [ROUTE-88]).
    /// [`ProtectGroups::none`] removes them all.
    pub fn set_protection(&self, groups: ProtectGroups) -> Pending<TxnReply> {
        self.ask_txn(Message::SetProtection(SetProtection { groups }))
    }

    /// `ProtectSelect`: an operator command for one protected group
    /// ([ROUTE-92]). [`Side::Main`] returns the group to the main;
    /// [`Side::Backup`] switches it to the backup by hand. The master
    /// answers at once and sends `ProtectSwitch` to every receiver and both
    /// senders of the group; this is not a transaction.
    pub fn protect_select(&self, group: GroupId, side: Side) -> Pending<()> {
        self.ask_ack(Message::ProtectSelect(ProtectSide { group, side }))
    }

    /// `Query`, as a whole chunked read ([ROUTE-69], [ROUTE-70]). Kind
    /// telemetry gives every device's last Status; kind route policy gives
    /// [`QueryValue::RoutePolicy`].
    pub fn query(&self, kind: QueryKind, device: Option<DeviceId>) -> Pending<QueryValue> {
        self.ask(
            Target::Master,
            Request::Query { kind, device },
            move |answer| match answer {
                Answer::Value(value) => decode_query(kind, &value)
                    .map_err(|_| ClientError::BadReply("query value does not decode")),
                other @ Answer::Message(_) => unexpected(other),
            },
        )
    }

    /// `ResolveEndpoint` ([ROUTE-68]).
    pub fn resolve(&self, endpoint: EndpointId) -> Pending<ResolveReply> {
        self.ask(
            Target::Master,
            Request::Single(Message::ResolveEndpoint(ResolveEndpoint { endpoint })),
            |answer| match answer {
                Answer::Message(Message::ResolveReply(reply)) => Ok(reply),
                other => unexpected(other),
            },
        )
    }

    /// `RunPreflight` ([ROUTE-71], [NET-23]).
    pub fn run_preflight(&self, devices: Option<Vec<DeviceId>>) -> Pending<()> {
        self.ask_ack(Message::RunPreflight(RunPreflight { devices }))
    }
}

/// Decodes the value of a Query by its kind ([ROUTE-69]).
fn decode_query(kind: QueryKind, value: &[u8]) -> Result<QueryValue, CborError> {
    Ok(match kind {
        QueryKind::System => QueryValue::System(cbor::decode(value)?),
        QueryKind::Devices => QueryValue::Devices(cbor::decode(value)?),
        QueryKind::Endpoints => QueryValue::Endpoints(cbor::decode(value)?),
        QueryKind::Routes => QueryValue::Routes(cbor::decode(value)?),
        QueryKind::Flows => QueryValue::Flows(cbor::decode(value)?),
        QueryKind::Telemetry => QueryValue::Telemetry(cbor::decode(value)?),
        QueryKind::Preflight => QueryValue::Preflight(cbor::decode(value)?),
        QueryKind::RoutePolicy => QueryValue::RoutePolicy(cbor::decode(value)?),
        QueryKind::Protection => QueryValue::Protection(cbor::decode(value)?),
    })
}

#[cfg(test)]
mod tests {
    use tunnel_types::{
        ChannelRef, DeviceId, Epoch, PreflightRecord, PreflightState, Route, SystemRecord,
    };

    use super::*;

    /// [ROUTE-69]: the client decodes each kind's value as the master
    /// encodes it.
    #[test]
    fn query_values_decode_by_kind() {
        let channel = |n| ChannelRef {
            endpoint: EndpointId([n; 16]),
            channel: 0,
        };
        let values = [
            (
                QueryKind::System,
                QueryValue::System(SystemRecord {
                    system: SystemId([3; 16]),
                    sample_rate: SampleRate::Hz96000,
                    epoch: Epoch(4),
                    master: DeviceId([2; 8]),
                    backup: None,
                    system_config: SystemConfig::defaults(SampleRate::Hz96000),
                    ptp_domain: 84,
                }),
            ),
            (
                QueryKind::Routes,
                QueryValue::Routes(vec![Route {
                    source: channel(1),
                    sink: channel(2),
                }]),
            ),
            (
                QueryKind::Preflight,
                QueryValue::Preflight(PreflightRecord {
                    run: 1,
                    state: PreflightState::Done,
                    results: Vec::new(),
                }),
            ),
            (
                QueryKind::RoutePolicy,
                QueryValue::RoutePolicy(RoutePolicy::Open),
            ),
        ];
        for (kind, value) in values {
            assert_eq!(decode_query(kind, &value.encode()), Ok(value));
        }
        assert!(decode_query(QueryKind::Devices, &[0xa0]).is_err());
    }
}
