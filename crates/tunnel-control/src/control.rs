//! The receive procedure (04-control-protocol.md section 4), the role and
//! authority checks (section 5.5), the pre-adoption rate limit ([CTL-19])
//! and responses through the duplicate cache (section 6).

use alloc::vec::Vec;
use core::net::SocketAddrV4;
use core::time::Duration;

use tunnel_types::{
    DeviceId, Epoch, ErrorBody, ErrorCode, Grandmaster, Instant, RequestId, SenderId,
};

use crate::body::{BodyError, Message};
use crate::cache::{CacheLookup, DuplicateCache};
use crate::envelope::{Header, Membership, OpenError, Opened, SealError, open, seal};
use crate::registry::{Auth, Kind, MessageType};
use crate::tracker::RequestTracker;

/// This node as a sender and receiver of control datagrams.
#[derive(Clone, Copy, Debug)]
pub struct Local<'k> {
    /// Own ID: the device ID, or the client ID of a client ([CTL-12]).
    pub id: SenderId,
    /// The system that this node is a member of, if any.
    pub membership: Membership<'k>,
    /// The epoch field of the tagged messages that this node sends
    /// ([CTL-10]): `E` on a master, `E_acc` on another device, the epoch of
    /// the last master response on a client. Pre-adoption messages and
    /// `AdoptDone` carry 0 whatever this is.
    pub epoch: Epoch,
}

/// A datagram for the caller to send. The caller marks it with the control
/// DSCP ([CTL-02]) and sends it from its path A interface ([CTL-05]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transmit {
    /// The destination address and port ([CTL-03]).
    pub destination: SocketAddrV4,
    /// The UDP payload.
    pub datagram: Vec<u8>,
}

/// Whether this node is master, for master requests ([CTL-30]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Role {
    /// This device is master: it accepts master requests.
    Master,
    /// This node is not master. It replies `NOT_MASTER`, with the current
    /// master's control address in key 3 when it knows it ([CTL-30],
    /// [DISC-15], ROUTE-20).
    NotMaster {
        /// The current master's control address.
        master: Option<SocketAddrV4>,
    },
}

/// The caller's current view of authority: the input of step 12 of
/// [CTL-20].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct AuthorityView {
    /// `E_acc`: the stored accepted epoch (ROUTE-08). 0 on a node with none.
    pub accepted_epoch: Epoch,
    /// The current grandmaster G as the PTP clock state machine reports it,
    /// or `None` when there is none (for example while listening, claiming
    /// or master).
    pub grandmaster: Option<Grandmaster>,
    /// Master or not.
    pub role: Role,
}

impl AuthorityView {
    /// The master that this device accepts (ROUTE-09): G when it is
    /// established and its epoch equals `E_acc`.
    ///
    /// ROUTE-09 makes a device store `E_acc = e` when an established G has
    /// `e > E_acc`. The caller does that when it processes G's Announce,
    /// before it builds this view, so a view with `e > E_acc` has no
    /// accepted master yet.
    pub fn accepted_master(&self) -> Option<Grandmaster> {
        self.grandmaster
            .filter(|g| g.established && g.epoch == self.accepted_epoch)
    }

    /// The role and authority checks of 04 section 5.5 for a request of
    /// `message_type` with `header`. Implements [CTL-29] (master commands)
    /// and [CTL-30] (master requests). Other types pass.
    ///
    /// # Errors
    ///
    /// The Error body to reply: `STALE_EPOCH` with key 4 = `E_acc`,
    /// `WRONG_MASTER`, or `NOT_MASTER` with key 3 when the master address
    /// is known.
    pub fn check(&self, header: &Header, message_type: MessageType) -> Result<(), ErrorBody> {
        match message_type.auth() {
            Auth::MasterCommand => {
                let is_sender = |device: DeviceId| SenderId::from(device) == header.sender;
                if self
                    .accepted_master()
                    .is_some_and(|master| is_sender(master.device) && header.epoch == master.epoch)
                {
                    return Ok(());
                }
                let stale = header.epoch < self.accepted_epoch
                    || self
                        .grandmaster
                        .is_some_and(|g| is_sender(g.device) && g.epoch < self.accepted_epoch);
                Err(if stale {
                    ErrorBody::stale_epoch(self.accepted_epoch)
                } else {
                    ErrorCode::WrongMaster.into()
                })
            }
            Auth::MasterRequest => match self.role {
                Role::Master => Ok(()),
                Role::NotMaster { master } => Err(ErrorBody::not_master(master)),
            },
            Auth::PreAdoption | Auth::Tagged | Auth::AsRequest => Ok(()),
        }
    }
}

/// A request that passed steps 1 to 12 of [CTL-20]. The caller processes it
/// (step 13) and answers with [`Control::respond`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InboundRequest {
    /// The source address. The response goes here ([CTL-03]).
    pub source: SocketAddrV4,
    /// The envelope header.
    pub header: Header,
    /// The decoded request.
    pub message: Message,
}

/// A response that matched a pending request ([CTL-26]). Retries of that
/// request have stopped ([CTL-27]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MatchedResponse {
    /// The source address.
    pub source: SocketAddrV4,
    /// The envelope header. `header.request` is the request ID.
    pub header: Header,
    /// The type of the request that this answers.
    pub request_type: MessageType,
    /// The decoded response.
    pub message: Message,
}

/// Why [`Control::receive`] drops a datagram with no response.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DropReason {
    /// Steps 1 to 6 failed, or the version is unsupported on a response type
    /// (see [`Control::receive`]).
    #[error(transparent)]
    Envelope(#[from] OpenError),
    /// A datagram from a loopback address that is neither `CreateSystem`
    /// nor a response to this node's `CreateSystem` ([CTL-01]).
    #[error("only CreateSystem and its responses are accepted from loopback")]
    Loopback,
    /// Step 7: the response matches no pending request ([CTL-26], [CTL-27]).
    /// This includes a null-system response to a tagged request that is not
    /// Error `UNSUPPORTED_VERSION` ([CTL-16], [CTL-18]).
    #[error("response matches no pending request")]
    UnmatchedResponse,
    /// A matched response whose body fails steps 9 to 11. The request stays
    /// pending.
    #[error("response body is invalid: {0}")]
    BadResponse(BodyError),
    /// Step 8: a repeat of a request in progress ([CTL-32]).
    #[error("request is in progress")]
    InProgress,
    /// Over 20 pre-adoption responses in one second ([CTL-19]).
    #[error("pre-adoption response rate limit")]
    RateLimited,
    /// The Error response cannot be made.
    #[error("cannot make the Error response: {0}")]
    Unsendable(RespondError),
}

/// The result of the receive procedure for one datagram.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Received {
    /// A request to process (step 13).
    Request(InboundRequest),
    /// A response to a request of this node.
    Response(MatchedResponse),
    /// A repeat of a request with a stored response: send these bytes again
    /// ([CTL-32]).
    Duplicate(Transmit),
    /// The datagram is rejected: send this Error response.
    Rejected {
        /// The error code.
        code: ErrorCode,
        /// The Error datagram.
        reply: Transmit,
    },
    /// Discarded with no response.
    Dropped(DropReason),
}

/// Why [`Control::respond`] cannot answer a request.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RespondError {
    /// The response type does not answer the request type (04 section 7).
    #[error("{response:?} does not answer {request:?}")]
    NotAResponse {
        /// The request type.
        request: MessageType,
        /// The response type.
        response: MessageType,
    },
    /// The response must be tagged and this node holds no key of the
    /// request's system (or no key at all for `AdoptDone`).
    #[error("the response needs the system key")]
    NotAMember,
    /// The datagram cannot be sealed, for example because it is larger than
    /// 1400 bytes.
    #[error(transparent)]
    Seal(#[from] SealError),
}

/// The most pre-adoption responses in one window ([CTL-19]).
const PRE_ADOPTION_LIMIT: usize = 20;
const PRE_ADOPTION_WINDOW: Duration = Duration::from_secs(1);

/// The times of the last 20 pre-adoption responses. Allows a response when
/// fewer than 20 went out in the last second ([CTL-19]).
#[derive(Clone, Debug, Default)]
struct PreAdoptionLimiter {
    sent: [Instant; PRE_ADOPTION_LIMIT],
    len: usize,
    oldest: usize,
}

impl PreAdoptionLimiter {
    fn try_acquire(&mut self, now: Instant) -> bool {
        if self.len < PRE_ADOPTION_LIMIT {
            self.sent[self.len] = now;
            self.len += 1;
            true
        } else if now >= self.sent[self.oldest].saturating_add(PRE_ADOPTION_WINDOW) {
            self.sent[self.oldest] = now;
            self.oldest = (self.oldest + 1) % PRE_ADOPTION_LIMIT;
            true
        } else {
            false
        }
    }
}

/// The control state of one device or client: its pending requests, its
/// duplicate cache and its pre-adoption rate limit. Sans-IO: the caller
/// passes each received datagram and the time, and sends what comes back.
#[derive(Clone, Debug)]
pub struct Control {
    /// The requests that this node sent ([`RequestTracker::send`]).
    pub requests: RequestTracker,
    /// The duplicate response cache.
    pub cache: DuplicateCache,
    limiter: PreAdoptionLimiter,
}

impl Control {
    /// Makes the control state. `initial_request` is a random request ID
    /// ([CTL-22]). `cache_entries` is the duplicate cache size: at least
    /// [`DuplicateCache::DEVICE_ENTRIES`], or
    /// [`DuplicateCache::MASTER_ENTRIES`] on a master-capable device
    /// ([CTL-34]).
    pub fn new(initial_request: RequestId, cache_entries: usize) -> Self {
        Self {
            requests: RequestTracker::new(initial_request),
            cache: DuplicateCache::new(cache_entries),
            limiter: PreAdoptionLimiter::default(),
        }
    }

    /// Runs the receive procedure of [CTL-20] on a datagram from `source`.
    ///
    /// Steps 1 to 6 are [`open`]. Step 7 matches responses against
    /// [`Self::requests`]; step 8 uses [`Self::cache`]; steps 9 to 11 decode
    /// the body; step 12 is [`AuthorityView::check`], plus the loopback rule
    /// of [DISC-09] (`CreateSystem` from another address gets `NOT_LOCAL`).
    /// Also implements [CTL-01]: the only request from a loopback address
    /// is `CreateSystem`, and the only response is one that matches a
    /// `CreateSystem` of this node (a client on the device's host gets its
    /// `CreateSystemReply`). Also [CTL-08], [CTL-19] and [CTL-36].
    ///
    /// Error responses of steps 8 to 12 go into the duplicate cache like any
    /// other response. Two choices where 04 is silent:
    /// - A datagram with an unsupported version and a v0 response type gets
    ///   no `UNSUPPORTED_VERSION` reply, so two nodes cannot answer each
    ///   other's Errors forever.
    /// - A matched response whose body fails steps 9 to 11 is dropped, not
    ///   answered, and its request stays pending.
    pub fn receive(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        authority: &AuthorityView,
        source: SocketAddrV4,
        datagram: &[u8],
    ) -> Received {
        let opened = match open(datagram, local.id, local.membership) {
            Ok(opened) => opened,
            Err(OpenError::UnsupportedVersion {
                sender,
                request,
                message_type,
                ..
            }) if MessageType::from_code(message_type)
                .is_none_or(|t| t.kind() == Kind::Request) =>
            {
                if !self.limiter.try_acquire(now) {
                    return Received::Dropped(DropReason::RateLimited);
                }
                let header = Header {
                    system: None,
                    sender,
                    to: Some(local.id),
                    epoch: Epoch(0),
                    request,
                };
                return self.reject(
                    now,
                    local,
                    &header,
                    source,
                    None,
                    ErrorCode::UnsupportedVersion.into(),
                );
            }
            Err(error) => return Received::Dropped(error.into()),
        };
        let loopback = source.ip().is_loopback();
        match opened.known_type() {
            Some(response) if response.kind() == Kind::Response => {
                self.accept_response(response, &opened, source)
            }
            _ if loopback && opened.message_type != MessageType::CreateSystem.code() => {
                Received::Dropped(DropReason::Loopback)
            }
            request_type => {
                self.accept_request(now, local, authority, source, request_type, &opened)
            }
        }
    }

    /// Step 7, then steps 9 to 11, for a response. From a loopback address
    /// only a response to `CreateSystem` passes ([CTL-01]).
    fn accept_response(
        &mut self,
        response: MessageType,
        opened: &Opened<'_>,
        source: SocketAddrV4,
    ) -> Received {
        let header = opened.header;
        let Some(request_type) = self.requests.matching(&header, response, source) else {
            return Received::Dropped(DropReason::UnmatchedResponse);
        };
        if source.ip().is_loopback() && request_type != MessageType::CreateSystem {
            return Received::Dropped(DropReason::Loopback);
        }
        let message = match opened.message() {
            Ok(message) => message,
            Err(error) => return Received::Dropped(DropReason::BadResponse(error)),
        };
        // CTL-16 to CTL-18: a null system answers a pre-adoption request, or
        // reports UNSUPPORTED_VERSION. A tagged response is authenticated, so
        // it may answer either kind of request.
        let reports_version =
            matches!(&message, Message::Error(e) if e.code == ErrorCode::UnsupportedVersion.into());
        if header.system.is_none() && request_type.auth() != Auth::PreAdoption && !reports_version {
            return Received::Dropped(DropReason::UnmatchedResponse);
        }
        self.requests.cancel(header.request);
        Received::Response(MatchedResponse {
            source,
            header,
            request_type,
            message,
        })
    }

    /// Steps 8 to 12 for a request, or for a reserved or unknown type.
    fn accept_request(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        authority: &AuthorityView,
        source: SocketAddrV4,
        request_type: Option<MessageType>,
        opened: &Opened<'_>,
    ) -> Received {
        let header = opened.header;
        let cached = request_type.filter(|t| t.is_cached());
        // Step 8.
        if cached.is_some() {
            match self.cache.lookup(now, header.sender, header.request) {
                CacheLookup::Miss => {}
                CacheLookup::InProgress => return Received::Dropped(DropReason::InProgress),
                CacheLookup::Stored(bytes) => {
                    if header.system.is_none() && !self.limiter.try_acquire(now) {
                        return Received::Dropped(DropReason::RateLimited);
                    }
                    return Received::Duplicate(Transmit {
                        destination: source,
                        datagram: bytes.to_vec(),
                    });
                }
            }
        }
        // CTL-19: one token per pre-adoption request covers its response.
        if header.system.is_none() && !self.limiter.try_acquire(now) {
            return Received::Dropped(DropReason::RateLimited);
        }
        if let Some(class) = cached.and_then(MessageType::deadline)
            && self
                .cache
                .begin(now, header.sender, header.request, class)
                .is_err()
        {
            return self.reject(
                now,
                local,
                &header,
                source,
                request_type,
                ErrorCode::Busy.into(),
            );
        }
        // Steps 9 to 11.
        let message = match opened.message() {
            Ok(message) => message,
            Err(error) => {
                return self.reject(
                    now,
                    local,
                    &header,
                    source,
                    request_type,
                    error.code().into(),
                );
            }
        };
        // Step 12.
        let message_type = message.message_type();
        let checked = if message_type == MessageType::CreateSystem && !source.ip().is_loopback() {
            Err(ErrorCode::NotLocal.into())
        } else {
            authority.check(&header, message_type)
        };
        if let Err(error) = checked {
            return self.reject(now, local, &header, source, request_type, error);
        }
        Received::Request(InboundRequest {
            source,
            header,
            message,
        })
    }

    /// Seals an Error response to a request and caches it like any response.
    fn reject(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        request: &Header,
        source: SocketAddrV4,
        request_type: Option<MessageType>,
        error: ErrorBody,
    ) -> Received {
        let code = error.code.effective();
        match self.reply(
            now,
            local,
            request,
            source,
            request_type,
            &Message::Error(error),
        ) {
            Ok(reply) => Received::Rejected { code, reply },
            // Not expected: the request passed the system checks of `open`,
            // so a key of its system is at hand, and Error answers every
            // request type.
            Err(error) => Received::Dropped(DropReason::Unsendable(error)),
        }
    }

    /// Answers `request` with `response`, and stores the bytes in the
    /// duplicate cache when the request type is cached ([CTL-33]).
    ///
    /// The header follows 04: `to` is the request's sender ([CTL-09]); a
    /// response to a pre-adoption request has a null system, no tag and
    /// epoch 0 ([CTL-17]); `AdoptDone` carries the new system ID, a tag with
    /// the new key and epoch 0, so `local` must already hold the new system
    /// ([DISC-24]); any other response carries the request's system, a tag
    /// and `local.epoch` ([CTL-18], [CTL-10]).
    ///
    /// # Errors
    ///
    /// [`RespondError`] when `response` does not answer the request type,
    /// when `local` has no key for the response, or when the datagram is too
    /// large.
    pub fn respond(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        request: &InboundRequest,
        response: &Message,
    ) -> Result<Transmit, RespondError> {
        let request_type = request.message.message_type();
        self.reply(
            now,
            local,
            &request.header,
            request.source,
            Some(request_type),
            response,
        )
    }

    fn reply(
        &mut self,
        now: Instant,
        local: &Local<'_>,
        request: &Header,
        source: SocketAddrV4,
        request_type: Option<MessageType>,
        response: &Message,
    ) -> Result<Transmit, RespondError> {
        let response_type = response.message_type();
        if let Some(request_type) = request_type
            && !request_type.responses().contains(&response_type)
        {
            return Err(RespondError::NotAResponse {
                request: request_type,
                response: response_type,
            });
        }
        let (system, key, epoch) = match (response_type, request.system, local.membership) {
            (MessageType::AdoptDone, _, Membership::Member { system, key }) => {
                (Some(system), Some(key), Epoch(0))
            }
            (MessageType::AdoptDone, _, Membership::Unadopted) => {
                return Err(RespondError::NotAMember);
            }
            (_, None, _) => (None, None, Epoch(0)),
            (_, Some(asked), Membership::Member { system, key }) if asked == system => {
                (Some(system), Some(key), local.epoch)
            }
            (_, Some(_), _) => return Err(RespondError::NotAMember),
        };
        let header = Header {
            system,
            sender: local.id,
            to: Some(request.sender),
            epoch,
            request: request.request,
        };
        let datagram =
            seal(&header, response_type.code(), &response.encode_body(), key)?.into_bytes();
        if request_type.is_some_and(MessageType::is_cached) {
            self.cache
                .store(now, request.sender, request.request, datagram.clone());
        }
        Ok(Transmit {
            destination: source,
            datagram,
        })
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use core::net::Ipv4Addr;

    use tunnel_types::{
        ControlAddresses, EndpointId, QueryKind, Registration, RequestId, SampleRate, Stage,
        SystemId, SystemKey, TableVersion, TxnId,
    };

    use super::*;
    use crate::body::{Cancel, CreateSystem, IdentifyReply, Query, ResolveEndpoint, StageAck};
    use crate::test_util::{
        DEVICE, DEVICE_ADDR, MASTER, MASTER_ADDR, SYSTEM, addresses, at_ms, capabilities, hex,
        info, system_key,
    };

    const OTHER: DeviceId = DeviceId([0x02, 0, 0, 0xff, 0xfe, 0, 0, 0x03]);
    const LOOPBACK: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 40000);

    fn local(id: DeviceId, key: &SystemKey) -> Local<'_> {
        Local {
            id: id.into(),
            membership: Membership::Member {
                system: SYSTEM,
                key,
            },
            epoch: Epoch(5),
        }
    }

    /// A device that accepts MASTER in epoch 5.
    fn device_view() -> AuthorityView {
        AuthorityView {
            accepted_epoch: Epoch(5),
            grandmaster: Some(Grandmaster {
                device: MASTER,
                epoch: Epoch(5),
                established: true,
                control: ControlAddresses {
                    a: MASTER_ADDR,
                    b: None,
                },
            }),
            role: Role::NotMaster {
                master: Some(MASTER_ADDR),
            },
        }
    }

    fn master_view() -> AuthorityView {
        AuthorityView {
            accepted_epoch: Epoch(5),
            grandmaster: None,
            role: Role::Master,
        }
    }

    /// Seals `message` from `sender` to DEVICE with `epoch` and `request`.
    fn command(sender: DeviceId, epoch: u32, request: u32, message: &Message) -> Vec<u8> {
        let header = Header {
            system: Some(SYSTEM),
            sender: sender.into(),
            to: Some(DEVICE.into()),
            epoch: Epoch(epoch),
            request: RequestId(request),
        };
        seal(
            &header,
            message.message_type().code(),
            &message.encode_body(),
            Some(&system_key()),
        )
        .unwrap()
        .into_bytes()
    }

    fn stage(txn: u32) -> Message {
        Message::Stage(Stage {
            txn: TxnId(txn),
            total: 2,
            offset: 0,
            data: vec![0x81, 0x00],
        })
    }

    /// Opens a reply as `to` and returns its Error body.
    fn error_body(reply: &Transmit, to: DeviceId) -> ErrorBody {
        let key = system_key();
        let opened = open(&reply.datagram, to.into(), local(to, &key).membership).unwrap();
        match opened.message() {
            Ok(Message::Error(body)) => body,
            other => panic!("not an Error: {other:?}"),
        }
    }

    /// A full exchange: request, duplicate cache, response matching.
    /// [CTL-26], [CTL-27], [CTL-31] to [CTL-33], CT-CTL-05.
    #[test]
    fn request_response_and_duplicates() {
        let key = system_key();
        let (master, device) = (local(MASTER, &key), local(DEVICE, &key));
        let mut master_control = Control::new(RequestId(100), DuplicateCache::MASTER_ENTRIES);
        let mut device_control = Control::new(RequestId(900), DuplicateCache::DEVICE_ENTRIES);

        let (id, sent) = master_control
            .requests
            .send(
                at_ms(0),
                &master,
                DEVICE_ADDR,
                Some(DEVICE.into()),
                &stage(1),
            )
            .unwrap();
        assert_eq!(id, RequestId(100));
        let receive = |control: &mut Control, ms| {
            control.receive(
                at_ms(ms),
                &device,
                &device_view(),
                MASTER_ADDR,
                &sent.datagram,
            )
        };
        let Received::Request(request) = receive(&mut device_control, 0) else {
            panic!("not accepted")
        };
        assert_eq!(request.message, stage(1));
        assert_eq!(
            receive(&mut device_control, 50),
            Received::Dropped(DropReason::InProgress)
        );

        let ack = Message::StageAck(StageAck {
            txn: TxnId(1),
            next: 2,
        });
        let reply = device_control
            .respond(at_ms(60), &device, &request, &ack)
            .unwrap();
        assert_eq!(reply.destination, MASTER_ADDR);
        for ms in [100, 200, 400] {
            assert_eq!(
                receive(&mut device_control, ms),
                Received::Duplicate(reply.clone())
            );
        }
        assert_eq!(
            device_control.respond(at_ms(60), &device, &request, &Message::Ack),
            Err(RespondError::NotAResponse {
                request: MessageType::Stage,
                response: MessageType::Ack
            })
        );

        let from_device = |control: &mut Control| {
            control.receive(
                at_ms(70),
                &master,
                &master_view(),
                DEVICE_ADDR,
                &reply.datagram,
            )
        };
        let Received::Response(response) = from_device(&mut master_control) else {
            panic!("response not matched")
        };
        assert_eq!(response.request_type, MessageType::Stage);
        assert_eq!(response.header.request, id);
        assert_eq!(response.header.epoch, Epoch(5));
        assert_eq!(response.message, ack);
        assert!(master_control.requests.is_empty());
        assert_eq!(
            from_device(&mut master_control),
            Received::Dropped(DropReason::UnmatchedResponse)
        );
    }

    /// [CTL-29] and [CTL-30], CT-CTL-04.
    #[test]
    fn authority_checks() {
        let key = system_key();
        let device = local(DEVICE, &key);
        let mut control = Control::new(RequestId(1), 64);
        let mut check = |view: AuthorityView,
                         (sender, epoch, request): (DeviceId, u32, u32),
                         message: &Message| {
            let datagram = command(sender, epoch, request, message);
            match control.receive(at_ms(0), &device, &view, MASTER_ADDR, &datagram) {
                Received::Request(_) => None,
                Received::Rejected { code, reply } => {
                    let body = error_body(&reply, sender);
                    assert_eq!(body.code.effective(), code);
                    Some(body)
                }
                other => panic!("unexpected {other:?}"),
            }
        };
        let stale = Some(ErrorBody {
            accepted_epoch: Some(Epoch(5)),
            ..ErrorCode::StaleEpoch.into()
        });
        let wrong = Some(ErrorCode::WrongMaster.into());

        assert_eq!(check(device_view(), (MASTER, 5, 1), &stage(1)), None);
        assert_eq!(check(device_view(), (MASTER, 4, 2), &stage(1)), stale);
        assert_eq!(check(device_view(), (OTHER, 5, 3), &stage(1)), wrong);
        assert_eq!(check(device_view(), (MASTER, 6, 4), &stage(1)), wrong);

        // G is established with an epoch below E_acc: its commands are stale
        // even with the envelope epoch E_acc (ROUTE-09 last row).
        let mut low = device_view();
        low.grandmaster = Some(Grandmaster {
            epoch: Epoch(4),
            ..low.grandmaster.unwrap()
        });
        assert_eq!(check(low, (MASTER, 5, 5), &stage(1)), stale);
        // A claiming G is not a master.
        let mut claiming = device_view();
        claiming.grandmaster = Some(Grandmaster {
            established: false,
            ..claiming.grandmaster.unwrap()
        });
        assert_eq!(check(claiming, (MASTER, 5, 6), &stage(1)), wrong);

        // A master request on a node that is not master, then on the master.
        let resolve = Message::ResolveEndpoint(ResolveEndpoint {
            endpoint: EndpointId([1; 16]),
        });
        assert_eq!(
            check(device_view(), (OTHER, 0, 7), &resolve),
            Some(ErrorBody {
                master: Some(MASTER_ADDR),
                ..ErrorCode::NotMaster.into()
            })
        );
        let mut is_master = device_view();
        is_master.role = Role::Master;
        assert_eq!(check(is_master, (OTHER, 0, 8), &resolve), None);
    }

    /// [CTL-08], CT-CTL-02: version 1 gets `UNSUPPORTED_VERSION` with a null
    /// system, no tag and epoch 0. A version-1 response gets nothing.
    #[test]
    fn unsupported_version() {
        let key = system_key();
        let device = local(DEVICE, &key);
        let mut control = Control::new(RequestId(1), 32);
        let mut datagram = command(
            MASTER,
            5,
            0x0102_0304,
            &Message::Cancel(Cancel { txn: TxnId(3) }),
        );
        datagram[1] = 0x01;
        let Received::Rejected { code, reply } =
            control.receive(at_ms(0), &device, &device_view(), MASTER_ADDR, &datagram)
        else {
            panic!("no reply")
        };
        assert_eq!(code, ErrorCode::UnsupportedVersion);
        assert_eq!(reply.destination, MASTER_ADDR);
        assert_eq!(
            reply.datagram,
            hex("88 00 f6 48 020000fffe000002 48 020000fffe000001 00 1a 01020304 02 a1 00 02")
        );

        let mut ack = command(MASTER, 5, 9, &Message::Ack);
        ack[1] = 0x01;
        assert!(matches!(
            control.receive(at_ms(0), &device, &device_view(), MASTER_ADDR, &ack),
            Received::Dropped(DropReason::Envelope(OpenError::UnsupportedVersion { .. }))
        ));
    }

    /// Steps 9 to 11, CT-CTL-03, [CTL-36]: Error replies are tagged and
    /// carry the request ID.
    #[test]
    fn body_rejections() {
        let key = system_key();
        let device = local(DEVICE, &key);
        let mut control = Control::new(RequestId(1), 32);
        let mut code_of = |datagram: Vec<u8>| match control.receive(
            at_ms(0),
            &device,
            &device_view(),
            MASTER_ADDR,
            &datagram,
        ) {
            Received::Rejected { code, reply } => {
                let opened = open(&reply.datagram, OTHER.into(), device.membership).unwrap();
                assert_eq!(opened.header.to, Some(OTHER.into()));
                assert!(opened.header.system.is_some());
                Some((code, opened.header.request))
            }
            Received::Request(_) => None,
            other => panic!("unexpected {other:?}"),
        };
        let raw = |message_type: u16, request: u32, body: &str| {
            let header = Header {
                system: Some(SYSTEM),
                sender: OTHER.into(),
                to: None,
                epoch: Epoch(0),
                request: RequestId(request),
            };
            seal(&header, message_type, &hex(body), Some(&system_key()))
                .unwrap()
                .into_bytes()
        };
        assert_eq!(
            code_of(raw(200, 1, "a0")),
            Some((ErrorCode::UnknownType, RequestId(1)))
        );
        assert_eq!(
            code_of(raw(101, 2, "a2 00 00 02 09")),
            Some((ErrorCode::UnknownValue, RequestId(2)))
        );
        assert_eq!(
            code_of(raw(101, 3, "a1 00 00")),
            Some((ErrorCode::Malformed, RequestId(3)))
        );
        // A valid read with an unknown key is processed (as the master).
        let header_ok = raw(101, 4, "a3 00 00 02 00 18 63 00");
        let Received::Request(request) =
            control.receive(at_ms(0), &device, &master_view(), MASTER_ADDR, &header_ok)
        else {
            panic!("not accepted")
        };
        assert_eq!(
            request.message,
            Message::Query(Query {
                offset: 0,
                snapshot: None,
                kind: QueryKind::System,
                device: None
            })
        );
    }

    /// [CTL-01] and [DISC-09]: loopback carries only `CreateSystem`, and
    /// `CreateSystem` comes only from loopback.
    #[test]
    fn loopback_rules() {
        let mut control = Control::new(RequestId(1), 32);
        let unadopted = Local {
            id: DEVICE.into(),
            membership: Membership::Unadopted,
            epoch: Epoch(0),
        };
        let pre = |message: &Message, request: u32| {
            let header = Header {
                system: None,
                sender: OTHER.into(),
                to: None,
                epoch: Epoch(0),
                request: RequestId(request),
            };
            seal(
                &header,
                message.message_type().code(),
                &message.encode_body(),
                None,
            )
            .unwrap()
            .into_bytes()
        };
        let create = Message::CreateSystem(CreateSystem {
            sample_rate: SampleRate::Hz96000,
            ptp_domain: None,
        });
        let view = AuthorityView {
            accepted_epoch: Epoch(0),
            grandmaster: None,
            role: Role::NotMaster { master: None },
        };
        assert!(matches!(
            control.receive(at_ms(0), &unadopted, &view, LOOPBACK, &pre(&create, 1)),
            Received::Request(_)
        ));
        assert!(matches!(
            control.receive(at_ms(0), &unadopted, &view, MASTER_ADDR, &pre(&create, 2)),
            Received::Rejected {
                code: ErrorCode::NotLocal,
                ..
            }
        ));
        assert_eq!(
            control.receive(
                at_ms(0),
                &unadopted,
                &view,
                LOOPBACK,
                &pre(&Message::Identify, 3)
            ),
            Received::Dropped(DropReason::Loopback)
        );
    }

    /// [CTL-01], [DISC-09]: a client on the device's host sends
    /// `CreateSystem` to 127.0.0.1 and gets the `CreateSystemReply` from
    /// there. A loopback response to any other request is dropped.
    #[test]
    fn loopback_carries_the_create_system_reply() {
        let unadopted = |id: DeviceId| Local {
            id: id.into(),
            membership: Membership::Unadopted,
            epoch: Epoch(0),
        };
        let device_port = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5141);
        let view = AuthorityView {
            accepted_epoch: Epoch(0),
            grandmaster: None,
            role: Role::NotMaster { master: None },
        };
        let mut client = Control::new(RequestId(10), 32);
        let mut device = Control::new(RequestId(90), 32);
        let ask = |client: &mut Control, message: &Message| {
            client
                .requests
                .send(at_ms(0), &unadopted(OTHER), device_port, None, message)
                .unwrap()
                .1
        };
        let answer = |device: &mut Control, request: &Transmit, reply: &Message| {
            let Received::Request(inbound) = device.receive(
                at_ms(0),
                &unadopted(DEVICE),
                &view,
                LOOPBACK,
                &request.datagram,
            ) else {
                panic!("the device dropped the request");
            };
            device
                .respond(at_ms(0), &unadopted(DEVICE), &inbound, reply)
                .unwrap()
        };

        let create = Message::CreateSystem(CreateSystem {
            sample_rate: SampleRate::Hz96000,
            ptp_domain: None,
        });
        let request = ask(&mut client, &create);
        let reply = answer(
            &mut device,
            &request,
            &Message::CreateSystemReply(crate::body::CreateSystemReply { system: SYSTEM }),
        );
        assert!(matches!(
            client.receive(
                at_ms(0),
                &unadopted(OTHER),
                &view,
                device_port,
                &reply.datagram
            ),
            Received::Response(MatchedResponse {
                message: Message::CreateSystemReply(_),
                ..
            })
        ));

        // A device never answers Identify on loopback; a forged answer from
        // there is dropped all the same.
        let identify = ask(&mut client, &Message::Identify);
        let header = Header {
            system: None,
            sender: DEVICE.into(),
            to: Some(OTHER.into()),
            epoch: Epoch(0),
            request: open(&identify.datagram, DEVICE.into(), Membership::Unadopted)
                .unwrap()
                .header
                .request,
        };
        let forged = Message::IdentifyReply(IdentifyReply {
            info: info(),
            capabilities: capabilities(),
            state: crate::body::AdoptionState::Unadopted,
            system: None,
        });
        let datagram = seal(
            &header,
            forged.message_type().code(),
            &forged.encode_body(),
            None,
        )
        .unwrap()
        .into_bytes();
        assert_eq!(
            client.receive(at_ms(0), &unadopted(OTHER), &view, device_port, &datagram),
            Received::Dropped(DropReason::Loopback)
        );
    }

    /// [CTL-19]: at most 20 pre-adoption responses in any second.
    #[test]
    fn pre_adoption_rate_limit() {
        let mut control = Control::new(RequestId(1), 32);
        let unadopted = Local {
            id: DEVICE.into(),
            membership: Membership::Unadopted,
            epoch: Epoch(0),
        };
        let view = master_view();
        let identify = |request: u32| {
            let header = Header {
                system: None,
                sender: OTHER.into(),
                to: None,
                epoch: Epoch(0),
                request: RequestId(request),
            };
            seal(&header, 16, &hex("a0"), None).unwrap().into_bytes()
        };
        for n in 0..20 {
            assert!(matches!(
                control.receive(
                    at_ms(n * 10),
                    &unadopted,
                    &view,
                    MASTER_ADDR,
                    &identify(u32::try_from(n).unwrap())
                ),
                Received::Request(_)
            ));
        }
        assert_eq!(
            control.receive(at_ms(999), &unadopted, &view, MASTER_ADDR, &identify(20)),
            Received::Dropped(DropReason::RateLimited)
        );
        assert!(matches!(
            control.receive(at_ms(1000), &unadopted, &view, MASTER_ADDR, &identify(21)),
            Received::Request(_)
        ));
    }

    /// Seals a response to MASTER. A `system` tags it with the test key.
    fn response(
        request: RequestId,
        sender: DeviceId,
        system: Option<SystemId>,
        message: &Message,
    ) -> Vec<u8> {
        let header = Header {
            system,
            sender: sender.into(),
            to: Some(MASTER.into()),
            epoch: Epoch(0),
            request,
        };
        let key = system_key();
        seal(
            &header,
            message.message_type().code(),
            &message.encode_body(),
            system.map(|_| &key),
        )
        .unwrap()
        .into_bytes()
    }

    /// [CTL-26] checks 2 and 4 for Identify to an address: any sender ID
    /// matches, the source IP and the response type must.
    #[test]
    fn identify_matching() {
        let key = system_key();
        let master = local(MASTER, &key);
        let mut control = Control::new(RequestId(10), 256);
        let (id, _) = control
            .requests
            .send(at_ms(0), &master, DEVICE_ADDR, None, &Message::Identify)
            .unwrap();
        let reply = Message::IdentifyReply(IdentifyReply {
            info: info(),
            capabilities: capabilities(),
            state: crate::body::AdoptionState::Unadopted,
            system: None,
        });
        let mut receive = |from: SocketAddrV4, datagram: Vec<u8>| {
            control.receive(at_ms(1), &master, &master_view(), from, &datagram)
        };
        let unmatched = Received::Dropped(DropReason::UnmatchedResponse);
        assert_eq!(
            receive(MASTER_ADDR, response(id, OTHER, None, &reply)),
            unmatched
        );
        assert_eq!(
            receive(
                DEVICE_ADDR,
                response(id, OTHER, Some(SYSTEM), &Message::Ack)
            ),
            unmatched
        );
        assert!(matches!(
            receive(DEVICE_ADDR, response(id, OTHER, None, &reply)),
            Received::Response(MatchedResponse {
                request_type: MessageType::Identify,
                ..
            })
        ));
    }

    /// [CTL-26] check 3, and [CTL-16]: a tagged request takes a response only
    /// from the named sender, and a null-system Error only when it reports
    /// `UNSUPPORTED_VERSION`.
    #[test]
    fn tagged_request_matching() {
        let key = system_key();
        let master = local(MASTER, &key);
        let mut control = Control::new(RequestId(10), 256);
        let register = Message::Register(Registration {
            info: info(),
            capabilities: capabilities(),
            addresses: addresses(),
            config_version: 1,
            endpoint_count: 0,
            table_version: TableVersion::default(),
        });
        let (id, _) = control
            .requests
            .send(
                at_ms(0),
                &master,
                DEVICE_ADDR,
                Some(DEVICE.into()),
                &register,
            )
            .unwrap();
        let mut receive = |datagram: Vec<u8>| {
            control.receive(at_ms(1), &master, &master_view(), DEVICE_ADDR, &datagram)
        };
        let unmatched = Received::Dropped(DropReason::UnmatchedResponse);
        assert_eq!(
            receive(response(id, OTHER, Some(SYSTEM), &Message::Ack)),
            unmatched
        );
        let busy = Message::Error(ErrorCode::Busy.into());
        assert_eq!(receive(response(id, DEVICE, None, &busy)), unmatched);
        let version = Message::Error(ErrorCode::UnsupportedVersion.into());
        assert!(matches!(
            receive(response(id, DEVICE, None, &version)),
            Received::Response(MatchedResponse {
                message: Message::Error(_),
                ..
            })
        ));
    }

    /// [CTL-34]: a cache full of requests in progress replies `BUSY` and does
    /// not cache it.
    #[test]
    fn busy_when_cache_is_full() {
        let key = system_key();
        let device = local(DEVICE, &key);
        let mut control = Control::new(RequestId(1), 1);
        let mut receive = |datagram: &[u8]| {
            control.receive(at_ms(0), &device, &device_view(), MASTER_ADDR, datagram)
        };
        assert!(matches!(
            receive(&command(MASTER, 5, 1, &stage(1))),
            Received::Request(_)
        ));
        let second = command(MASTER, 5, 2, &stage(2));
        for _ in 0..2 {
            assert!(matches!(
                receive(&second),
                Received::Rejected {
                    code: ErrorCode::Busy,
                    ..
                }
            ));
        }
    }
}
