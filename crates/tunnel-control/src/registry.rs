//! The message type registry (04-control-protocol.md section 7) and the
//! retry classes of section 5.2.

use core::time::Duration;

/// A control message type: the `type` element of the envelope. The registry
/// of 04 section 7 and CDDL `message`.
///
/// Types 0, 4 to 15, 29 to 63, 72, 75 to 91, 94 and 105 to 65535 are
/// reserved and have no variant. [`MessageType::from_code`] returns `None` for them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[repr(u16)]
pub enum MessageType {
    /// Success with no data.
    Ack = 1,
    /// An error code (04 section 8).
    Error = 2,
    /// One chunk of an encoded value (04 section 9.1).
    Chunk = 3,
    /// Ask a device for its info, capabilities and adoption state.
    Identify = 16,
    /// The answer to `Identify`.
    IdentifyReply = 17,
    /// Make an unadopted device create a system. Same host only.
    CreateSystem = 18,
    /// The new system ID.
    CreateSystemReply = 19,
    /// A client asks the master to adopt a device.
    AdoptRequest = 20,
    /// The master's ephemeral X25519 public key and the system ID.
    AdoptOffer = 21,
    /// The device's ephemeral X25519 public key.
    AdoptAccept = 22,
    /// The AEAD-sealed `adopt-secret`.
    AdoptKey = 23,
    /// Proof that the device holds the system key.
    AdoptDone = 24,
    /// A client asks the master to release a device.
    ReleaseRequest = 25,
    /// The master tells a device to wipe its system key.
    Release = 26,
    /// A device registers with the master.
    Register = 27,
    /// Chunked read of the endpoint list.
    ReadEndpoints = 28,
    /// Liveness and telemetry.
    Status = 64,
    /// The answer to `Status`.
    StatusAck = 65,
    /// One chunk of an encoded `stage-changes`.
    Stage = 66,
    /// The next expected Stage offset.
    StageAck = 67,
    /// Apply the staged transaction at media time T.
    Commit = 68,
    /// The swap is done.
    CommitAck = 69,
    /// Discard a staged transaction.
    Cancel = 70,
    /// Chunked read of the device table.
    ReadTable = 71,
    /// A receiver cut a protected group to the backup by itself
    /// ([ROUTE-90], 03 AB-27).
    ProtectReport = 73,
    /// The master's switch command for a protected group. Not a
    /// transaction ([ROUTE-90], [CTL-49]).
    ProtectSwitch = 74,
    /// An operator command: return a protected group to the main, or switch
    /// it to the backup ([ROUTE-92]).
    ProtectSelect = 92,
    /// Replace the protected groups ([ROUTE-86]).
    SetProtection = 93,
    /// Replace or remove the route policy. Type 95, not 105: a v0 vector
    /// uses 105 as an unknown type.
    SetRoutePolicy = 95,
    /// Add or remove route ranges.
    RouteRequest = 96,
    /// Transaction ID and commit time.
    TxnReply = 97,
    /// Make a device the active host of an endpoint.
    SetActive = 98,
    /// Hand over the master role, name the backup, set priority2.
    SetRoles = 99,
    /// Replace the system configuration.
    SetSystemConfig = 100,
    /// Chunked read of system, devices, endpoints, routes, flows, telemetry,
    /// preflight results or the route policy.
    Query = 101,
    /// Find the active host of an endpoint.
    ResolveEndpoint = 102,
    /// The answer to `ResolveEndpoint`.
    ResolveReply = 103,
    /// Start a network preflight run.
    RunPreflight = 104,
}

/// Request or response: column Kind of 04 section 7.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    /// The sender waits for a response and retries (04 section 5).
    Request,
    /// Answers a request with the same request ID.
    Response,
}

/// Authentication class: column Auth of 04 section 7.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Auth {
    /// P: pre-adoption, null system and no tag ([CTL-16]).
    PreAdoption,
    /// T: tagged with the system key. For `AdoptDone`, the new system key.
    Tagged,
    /// M: master command, tagged, and checked by [CTL-29].
    MasterCommand,
    /// R: master request, tagged, and checked by [CTL-30].
    MasterRequest,
    /// The response has the class of the request it answers (Ack, Error).
    AsRequest,
}

/// The retry and deadline class of a request (04 section 5.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeadlineClass {
    /// Transmissions at 0, 50, 100, 200 and 400 ms. Fails at 800 ms.
    Short,
    /// Transmissions at 0, 50, 100, 200 and 400 ms, then every 400 ms.
    /// Fails at 5000 ms.
    Long,
    /// "none" in 04: one transmission. Fails at 1000 ms.
    NoRetry,
}

impl DeadlineClass {
    /// The time after the first transmission at which the request fails
    /// with no response ([CTL-24]).
    pub const fn deadline(self) -> Duration {
        Duration::from_millis(match self {
            Self::Short => 800,
            Self::Long => 5000,
            Self::NoRetry => 1000,
        })
    }

    /// The time of transmission `n` after the first one (`n` = 0), or
    /// `None` when the class sends no transmission `n` ([CTL-24]).
    pub fn transmission(self, n: u32) -> Option<Duration> {
        let millis = match (self, n) {
            (_, 0) => 0,
            (Self::NoRetry, _) => return None,
            (_, 1) => 50,
            (_, 2) => 100,
            (_, 3) => 200,
            (_, 4) => 400,
            (Self::Short, _) => return None,
            // Every 400 ms after 400 ms: transmission 5 is at 800 ms.
            (Self::Long, _) => 400 * u64::from(n - 3),
        };
        let offset = Duration::from_millis(millis);
        (offset < self.deadline()).then_some(offset)
    }
}

impl MessageType {
    /// Every registered type, in code order.
    pub const ALL: [Self; 38] = [
        Self::Ack,
        Self::Error,
        Self::Chunk,
        Self::Identify,
        Self::IdentifyReply,
        Self::CreateSystem,
        Self::CreateSystemReply,
        Self::AdoptRequest,
        Self::AdoptOffer,
        Self::AdoptAccept,
        Self::AdoptKey,
        Self::AdoptDone,
        Self::ReleaseRequest,
        Self::Release,
        Self::Register,
        Self::ReadEndpoints,
        Self::Status,
        Self::StatusAck,
        Self::Stage,
        Self::StageAck,
        Self::Commit,
        Self::CommitAck,
        Self::Cancel,
        Self::ReadTable,
        Self::ProtectReport,
        Self::ProtectSwitch,
        Self::ProtectSelect,
        Self::SetProtection,
        Self::SetRoutePolicy,
        Self::RouteRequest,
        Self::TxnReply,
        Self::SetActive,
        Self::SetRoles,
        Self::SetSystemConfig,
        Self::Query,
        Self::ResolveEndpoint,
        Self::ResolveReply,
        Self::RunPreflight,
    ];

    /// The type code on the wire.
    pub const fn code(self) -> u16 {
        self as u16
    }

    /// Returns the type with this code, or `None` for a reserved or unknown
    /// code ([CTL-36]).
    pub const fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::Ack,
            2 => Self::Error,
            3 => Self::Chunk,
            16 => Self::Identify,
            17 => Self::IdentifyReply,
            18 => Self::CreateSystem,
            19 => Self::CreateSystemReply,
            20 => Self::AdoptRequest,
            21 => Self::AdoptOffer,
            22 => Self::AdoptAccept,
            23 => Self::AdoptKey,
            24 => Self::AdoptDone,
            25 => Self::ReleaseRequest,
            26 => Self::Release,
            27 => Self::Register,
            28 => Self::ReadEndpoints,
            64 => Self::Status,
            65 => Self::StatusAck,
            66 => Self::Stage,
            67 => Self::StageAck,
            68 => Self::Commit,
            69 => Self::CommitAck,
            70 => Self::Cancel,
            71 => Self::ReadTable,
            73 => Self::ProtectReport,
            74 => Self::ProtectSwitch,
            92 => Self::ProtectSelect,
            93 => Self::SetProtection,
            95 => Self::SetRoutePolicy,
            96 => Self::RouteRequest,
            97 => Self::TxnReply,
            98 => Self::SetActive,
            99 => Self::SetRoles,
            100 => Self::SetSystemConfig,
            101 => Self::Query,
            102 => Self::ResolveEndpoint,
            103 => Self::ResolveReply,
            104 => Self::RunPreflight,
            _ => return None,
        })
    }

    /// Request or response.
    pub const fn kind(self) -> Kind {
        match self {
            Self::Ack
            | Self::Error
            | Self::Chunk
            | Self::IdentifyReply
            | Self::CreateSystemReply
            | Self::AdoptAccept
            | Self::AdoptDone
            | Self::StatusAck
            | Self::StageAck
            | Self::CommitAck
            | Self::TxnReply
            | Self::ResolveReply => Kind::Response,
            Self::Identify
            | Self::CreateSystem
            | Self::AdoptRequest
            | Self::AdoptOffer
            | Self::AdoptKey
            | Self::ReleaseRequest
            | Self::Release
            | Self::Register
            | Self::ReadEndpoints
            | Self::Status
            | Self::Stage
            | Self::Commit
            | Self::Cancel
            | Self::ReadTable
            | Self::ProtectReport
            | Self::ProtectSwitch
            | Self::ProtectSelect
            | Self::SetProtection
            | Self::RouteRequest
            | Self::SetActive
            | Self::SetRoles
            | Self::SetSystemConfig
            | Self::SetRoutePolicy
            | Self::Query
            | Self::ResolveEndpoint
            | Self::RunPreflight => Kind::Request,
        }
    }

    /// The authentication class.
    pub const fn auth(self) -> Auth {
        match self {
            Self::Ack | Self::Error => Auth::AsRequest,
            Self::Identify
            | Self::IdentifyReply
            | Self::CreateSystem
            | Self::CreateSystemReply
            | Self::AdoptOffer
            | Self::AdoptAccept
            | Self::AdoptKey => Auth::PreAdoption,
            Self::Chunk
            | Self::AdoptDone
            | Self::StatusAck
            | Self::StageAck
            | Self::CommitAck
            | Self::TxnReply
            | Self::ResolveReply => Auth::Tagged,
            Self::Release
            | Self::ReadEndpoints
            | Self::Stage
            | Self::Commit
            | Self::Cancel
            | Self::ReadTable
            | Self::ProtectSwitch => Auth::MasterCommand,
            Self::AdoptRequest
            | Self::ReleaseRequest
            | Self::Register
            | Self::Status
            | Self::ProtectReport
            | Self::ProtectSelect
            | Self::SetProtection
            | Self::RouteRequest
            | Self::SetActive
            | Self::SetRoles
            | Self::SetSystemConfig
            | Self::SetRoutePolicy
            | Self::Query
            | Self::ResolveEndpoint
            | Self::RunPreflight => Auth::MasterRequest,
        }
    }

    /// The deadline class of a request, `None` for a response.
    pub const fn deadline(self) -> Option<DeadlineClass> {
        match self {
            Self::Identify
            | Self::CreateSystem
            | Self::AdoptOffer
            | Self::AdoptKey
            | Self::Release
            | Self::Register
            | Self::ReadEndpoints
            | Self::Stage
            | Self::Cancel
            | Self::ReadTable
            | Self::ProtectReport
            | Self::ProtectSwitch
            | Self::ProtectSelect
            | Self::Query
            | Self::ResolveEndpoint
            | Self::RunPreflight => Some(DeadlineClass::Short),
            Self::AdoptRequest
            | Self::ReleaseRequest
            | Self::Commit
            | Self::RouteRequest
            | Self::SetActive
            | Self::SetRoles
            | Self::SetSystemConfig
            | Self::SetRoutePolicy
            | Self::SetProtection => Some(DeadlineClass::Long),
            Self::Status => Some(DeadlineClass::NoRetry),
            _ => None,
        }
    }

    /// True for a request marked "Cache: yes": the receiver keeps a
    /// duplicate cache entry for it ([CTL-31]). Other requests are reads
    /// that a receiver may process again ([CTL-35]).
    pub const fn is_cached(self) -> bool {
        matches!(
            self,
            Self::CreateSystem
                | Self::AdoptRequest
                | Self::AdoptOffer
                | Self::AdoptKey
                | Self::ReleaseRequest
                | Self::Release
                | Self::Register
                | Self::Stage
                | Self::Commit
                | Self::Cancel
                | Self::RouteRequest
                | Self::SetActive
                | Self::SetRoles
                | Self::SetSystemConfig
                | Self::SetRoutePolicy
                | Self::ProtectReport
                | Self::ProtectSwitch
                | Self::ProtectSelect
                | Self::SetProtection
                | Self::RunPreflight
        )
    }

    /// The response types that answer a request of this type ([CTL-26]
    /// check 2). Empty for a response type.
    pub const fn responses(self) -> &'static [Self] {
        match self {
            Self::Identify => &[Self::IdentifyReply, Self::Error],
            Self::CreateSystem => &[Self::CreateSystemReply, Self::Error],
            Self::AdoptOffer => &[Self::AdoptAccept, Self::Error],
            Self::AdoptKey => &[Self::AdoptDone, Self::Error],
            Self::AdoptRequest
            | Self::ReleaseRequest
            | Self::Release
            | Self::Register
            | Self::Cancel
            | Self::ProtectReport
            | Self::ProtectSwitch
            | Self::ProtectSelect
            | Self::RunPreflight => &[Self::Ack, Self::Error],
            Self::ReadEndpoints | Self::ReadTable | Self::Query => &[Self::Chunk, Self::Error],
            Self::Status => &[Self::StatusAck, Self::Error],
            Self::Stage => &[Self::StageAck, Self::Error],
            Self::Commit => &[Self::CommitAck, Self::Error],
            Self::RouteRequest
            | Self::SetActive
            | Self::SetRoles
            | Self::SetSystemConfig
            | Self::SetRoutePolicy
            | Self::SetProtection => &[Self::TxnReply, Self::Error],
            Self::ResolveEndpoint => &[Self::ResolveReply, Self::Error],
            _ => &[],
        }
    }

    /// True for the types that may carry a null system ID ([CTL-16]): the
    /// pre-adoption types and Error. Implements step 5 of [CTL-20]. Whether
    /// a null-system Error is valid depends on the request it answers; the
    /// response check of [`crate::Control::receive`] tests that.
    pub const fn allows_null_system(self) -> bool {
        matches!(self.auth(), Auth::PreAdoption) || matches!(self, Self::Error)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 04 section 5.2: the exact transmission times of each class.
    #[test]
    fn transmission_schedule() {
        let times = |class: DeadlineClass| -> alloc::vec::Vec<u128> {
            (0..20)
                .map_while(|n| class.transmission(n))
                .map(|t| t.as_millis())
                .collect()
        };
        assert_eq!(times(DeadlineClass::Short), [0, 50, 100, 200, 400]);
        assert_eq!(
            times(DeadlineClass::Long),
            [
                0, 50, 100, 200, 400, 800, 1200, 1600, 2000, 2400, 2800, 3200, 3600, 4000, 4400,
                4800
            ]
        );
        assert_eq!(times(DeadlineClass::NoRetry), [0]);
        assert_eq!(DeadlineClass::Short.deadline().as_millis(), 800);
        assert_eq!(DeadlineClass::Long.deadline().as_millis(), 5000);
        assert_eq!(DeadlineClass::NoRetry.deadline().as_millis(), 1000);
    }

    /// The registry is consistent: codes round trip, every request has a
    /// deadline and responses of the response kind, and every response has
    /// neither.
    #[test]
    fn registry_is_consistent() {
        for ty in MessageType::ALL {
            assert_eq!(MessageType::from_code(ty.code()), Some(ty));
            match ty.kind() {
                Kind::Request => {
                    assert!(ty.deadline().is_some(), "{ty:?}");
                    assert!(!ty.responses().is_empty(), "{ty:?}");
                    assert!(
                        ty.responses().iter().all(|r| r.kind() == Kind::Response),
                        "{ty:?}"
                    );
                }
                Kind::Response => {
                    assert!(ty.deadline().is_none() && !ty.is_cached(), "{ty:?}");
                    assert!(ty.responses().is_empty(), "{ty:?}");
                }
            }
        }
        for reserved in [0, 4, 15, 29, 63, 72, 94, 105, u16::MAX] {
            assert_eq!(MessageType::from_code(reserved), None);
        }
    }
}
