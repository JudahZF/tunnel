//! The device side of adoption (06-discovery-and-adoption.md section 6.3)
//! and system creation (section 4).

use core::net::SocketAddrV4;
use core::time::Duration;

use tunnel_types::constants::{PTP_DOMAIN_DEFAULT, PTP_DOMAIN_MAX};
use tunnel_types::{
    Capabilities, ClockRole, DeviceId, Epoch, ErrorCode, Instant, RequestId, SampleRate, SenderId,
    SystemConfig, SystemId, SystemKey,
};

use super::crypto::{AdoptAad, AdoptionKey, X25519Public, X25519Secret};
use crate::body::{AdoptAccept, AdoptKey, AdoptOffer, AdoptionState, CreateSystem};
use crate::control::InboundRequest;

/// The adoption timer of the OFFERED state ([DISC-22]).
pub const ADOPTION_TIMEOUT: Duration = Duration::from_secs(10);

/// What a device keeps between `AdoptOffer` and `AdoptKey`.
#[derive(Debug)]
struct Offer {
    master: SenderId,
    request: RequestId,
    master_address: SocketAddrV4,
    system: SystemId,
    master_public: X25519Public,
    public: X25519Public,
    key: AdoptionKey,
    expires: Instant,
}

#[derive(Debug)]
enum State {
    Unadopted,
    Offered(Offer),
    Adopted,
}

/// The system state that a device stores before it sends `AdoptDone`
/// ([DISC-23]). The caller also stores `E_s` = 0, `E_acc` = 0, an empty
/// table and `SystemConfig::defaults(sample_rate)`, then answers with
/// `AdoptDone` under the new system ([DISC-24]) and enters the listening
/// state ([DISC-25]).
#[derive(Clone, Debug)]
pub struct AdoptedSystem {
    /// The system ID, from `AdoptOffer`.
    pub system: SystemId,
    /// The system key, from `adopt-secret`.
    pub system_key: SystemKey,
    /// The sample rate, from `adopt-secret`.
    pub sample_rate: SampleRate,
    /// priority2, from `adopt-secret`.
    pub priority2: u8,
    /// The PTP domainNumber, from `adopt-secret`.
    pub ptp_domain: u8,
    /// The master's device ID: the `AdoptOffer` sender.
    pub master: DeviceId,
    /// The `AdoptOffer` source address: the last master address
    /// ([DISC-13]).
    pub master_address: SocketAddrV4,
}

/// The random inputs of system creation ([DISC-10], [DISC-11]).
#[derive(Clone, Copy)]
pub struct SystemSeed {
    /// 16 random bytes for the system ID. Creation sets the version 4 UUID
    /// version and variant bits.
    pub system_id: [u8; 16],
    /// 32 random bytes: the system key.
    pub system_key: [u8; 32],
}

impl core::fmt::Debug for SystemSeed {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SystemSeed").finish_non_exhaustive()
    }
}

/// A new system: what the device stores before it replies
/// `CreateSystemReply` ([DISC-10] steps 1 to 5). The caller then replies
/// with `system` and enters the master state with `epoch` (02 section 7.4
/// row 2), and starts authority.
#[derive(Clone, Debug)]
pub struct NewSystem {
    /// The system ID, a version 4 UUID.
    pub system: SystemId,
    /// The system key.
    pub system_key: SystemKey,
    /// The system sample rate.
    pub sample_rate: SampleRate,
    /// The PTP domainNumber: the request's key 1, or 84.
    pub ptp_domain: u8,
    /// priority1 = 1 (master), priority2 = 128.
    pub clock_role: ClockRole,
    /// The default `system-config` for the rate (ROUTE-40).
    pub system_config: SystemConfig,
    /// Epoch 1: `E_s`, `E_m` and `E_acc` (ROUTE-11, ROUTE-15).
    pub epoch: Epoch,
}

/// The adoption state machine of a device: [DISC-22]. It also runs system
/// creation, which needs the same unadopted state ([DISC-10]).
///
/// The receive procedure and the duplicate cache come first: a retry of
/// `AdoptOffer` or `AdoptKey` gets the cached response and never reaches
/// this state machine, so a retry never makes a new key pair.
#[derive(Debug)]
pub struct DeviceAdoption {
    state: State,
}

impl DeviceAdoption {
    /// A device with no system.
    pub const fn unadopted() -> Self {
        Self {
            state: State::Unadopted,
        }
    }

    /// A device that restored a stored system at boot.
    pub const fn adopted() -> Self {
        Self {
            state: State::Adopted,
        }
    }

    /// The adoption state for `IdentifyReply` and the TXT record. OFFERED is
    /// still unadopted.
    pub fn state(&self) -> AdoptionState {
        match self.state {
            State::Unadopted | State::Offered(_) => AdoptionState::Unadopted,
            State::Adopted => AdoptionState::Adopted,
        }
    }

    /// When the adoption timer expires, in the OFFERED state.
    pub fn next_deadline(&self) -> Option<Instant> {
        match &self.state {
            State::Offered(offer) => Some(offer.expires),
            State::Unadopted | State::Adopted => None,
        }
    }

    /// Runs the adoption timer: at expiry, wipe `priv_D`, the shared secret
    /// and K, and go back to UNADOPTED ([DISC-22]).
    pub fn on_timeout(&mut self, now: Instant) {
        if self.next_deadline().is_some_and(|expires| now >= expires) {
            self.state = State::Unadopted;
        }
    }

    /// Release from the current master ([DISC-35]): the device becomes
    /// unadopted. The caller wipes its stored system state.
    pub fn release(&mut self) {
        self.state = State::Unadopted;
    }

    /// Handles `AdoptOffer` ([DISC-22]). In UNADOPTED: make the key pair from
    /// `ephemeral` (32 random bytes), derive K, start the 10 s timer and
    /// reply `AdoptAccept` `{pub_D}`.
    ///
    /// # Errors
    ///
    /// The code to reply: `ADOPTED` when adopted; `BUSY` in OFFERED for
    /// another offer; `ADOPT_FAILED` when the shared secret is all zero
    /// ([DISC-26]). An offer with the request key of the current one gets
    /// the same `AdoptAccept` again.
    pub fn on_offer(
        &mut self,
        now: Instant,
        request: &InboundRequest,
        offer: &AdoptOffer,
        ephemeral: [u8; 32],
    ) -> Result<AdoptAccept, ErrorCode> {
        self.on_timeout(now);
        match &self.state {
            State::Adopted => Err(ErrorCode::Adopted),
            State::Offered(current) => {
                if current.master == request.header.sender
                    && current.request == request.header.request
                {
                    Ok(AdoptAccept {
                        public: current.public,
                    })
                } else {
                    Err(ErrorCode::Busy)
                }
            }
            State::Unadopted => {
                let secret = X25519Secret::from_bytes(ephemeral);
                let shared = secret
                    .agree(&offer.public)
                    .map_err(|_| ErrorCode::AdoptFailed)?;
                let public = secret.public_key();
                self.state = State::Offered(Offer {
                    master: request.header.sender,
                    request: request.header.request,
                    master_address: request.source,
                    system: offer.system,
                    master_public: offer.public,
                    public,
                    key: AdoptionKey::derive(&offer.system, &shared),
                    expires: now.saturating_add(ADOPTION_TIMEOUT),
                });
                Ok(AdoptAccept { public })
            }
        }
    }

    /// Handles `AdoptKey` ([DISC-22], [DISC-27], [DISC-28]). In OFFERED:
    /// decrypt with the AAD of 06 section 6.5 (`own` is this device's ID),
    /// check the rate against `sample_rates`, and become ADOPTED. The caller
    /// stores the result ([DISC-23]) and replies `AdoptDone`.
    ///
    /// # Errors
    ///
    /// The code to reply: `BAD_STATE` in UNADOPTED; `ADOPTED` when already
    /// adopted (06 gives no rule; a late retry after the cache entry
    /// expired); `ADOPT_FAILED` when decryption or the schema check fails,
    /// and `CAPABILITY` for an unsupported rate. These two wipe the keys and
    /// return to UNADOPTED.
    pub fn on_key(
        &mut self,
        now: Instant,
        own: DeviceId,
        key: &AdoptKey,
        sample_rates: &[SampleRate],
    ) -> Result<AdoptedSystem, ErrorCode> {
        self.on_timeout(now);
        let offer = match core::mem::replace(&mut self.state, State::Unadopted) {
            State::Offered(offer) => offer,
            State::Unadopted => return Err(ErrorCode::BadState),
            State::Adopted => {
                self.state = State::Adopted;
                return Err(ErrorCode::Adopted);
            }
        };
        let master = DeviceId::from(offer.master);
        let aad = AdoptAad::new(
            &offer.system,
            master,
            own,
            &offer.master_public,
            &offer.public,
        );
        let secret = offer
            .key
            .open(&aad, key)
            .map_err(|_| ErrorCode::AdoptFailed)?;
        if !sample_rates.contains(&secret.sample_rate) {
            return Err(ErrorCode::Capability);
        }
        self.state = State::Adopted;
        Ok(AdoptedSystem {
            system: offer.system,
            system_key: secret.system_key,
            sample_rate: secret.sample_rate,
            priority2: secret.priority2,
            ptp_domain: secret.ptp_domain,
            master,
            master_address: offer.master_address,
        })
    }

    /// Handles `CreateSystem`, or system creation from a product's local
    /// interface ([DISC-09], [DISC-10]). The receive procedure has already
    /// answered a request from another host with `NOT_LOCAL`.
    ///
    /// Checks, in order: unadopted (`ADOPTED`), master-capable
    /// (`CAPABILITY`), rate supported (`CAPABILITY`). Then makes the system
    /// from `seed` and becomes ADOPTED. 06 gives no rule for OFFERED; this
    /// replies `BUSY`, as for a second `AdoptOffer`, so an adoption in
    /// progress is not cut off.
    ///
    /// # Errors
    ///
    /// The code to reply. A PTP domain above 127 gets `MALFORMED`; a
    /// `CreateSystem` body cannot hold one.
    pub fn on_create_system(
        &mut self,
        request: &CreateSystem,
        capabilities: &Capabilities,
        seed: SystemSeed,
    ) -> Result<NewSystem, ErrorCode> {
        match self.state {
            State::Adopted => return Err(ErrorCode::Adopted),
            State::Offered(_) => return Err(ErrorCode::Busy),
            State::Unadopted => {}
        }
        if !capabilities.master_capable || !capabilities.sample_rates.contains(&request.sample_rate)
        {
            return Err(ErrorCode::Capability);
        }
        let ptp_domain = request.ptp_domain.unwrap_or(PTP_DOMAIN_DEFAULT);
        if ptp_domain > PTP_DOMAIN_MAX {
            return Err(ErrorCode::Malformed);
        }
        self.state = State::Adopted;
        Ok(NewSystem {
            system: SystemId::from_random(seed.system_id),
            system_key: SystemKey::from_bytes(seed.system_key),
            sample_rate: request.sample_rate,
            ptp_domain,
            clock_role: ClockRole {
                priority1: ClockRole::PRIORITY1_MASTER,
                priority2: ClockRole::PRIORITY2_DEFAULT,
            },
            system_config: SystemConfig::defaults(request.sample_rate),
            epoch: Epoch(1),
        })
    }
}
