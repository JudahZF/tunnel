//! The master side of adoption (06-discovery-and-adoption.md section 6.2).

use alloc::boxed::Box;
use core::net::SocketAddrV4;

use tunnel_types::{
    Capabilities, ClockRole, DeviceId, DeviceInfo, ErrorBody, ErrorCode, SampleRate, SenderId,
    SystemId, SystemKey,
};

use super::crypto::{AdoptAad, AdoptSecret, AdoptionKey, X25519Public, X25519Secret};
use crate::body::{AdoptOffer, AdoptRequest, AdoptionState, Message};
use crate::control::MatchedResponse;

/// A request for the caller to send with [`crate::RequestTracker::send`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundRequest {
    /// The destination address.
    pub destination: SocketAddrV4,
    /// The receiver's ID, when known ([CTL-09]).
    pub to: Option<SenderId>,
    /// The request.
    pub message: Message,
}

/// The system that the master adopts a device into.
#[derive(Clone, Debug)]
pub struct AdoptingSystem {
    /// The system ID.
    pub system: SystemId,
    /// The system key.
    pub key: SystemKey,
    /// The system sample rate.
    pub sample_rate: SampleRate,
    /// The system's PTP domainNumber.
    pub ptp_domain: u8,
    /// The master's device ID: the sender of `AdoptOffer`.
    pub master: DeviceId,
}

#[derive(Debug)]
enum Step {
    /// Step 1: wait for `IdentifyReply`.
    Identify(X25519Secret),
    /// Step 2: wait for `AdoptAccept`.
    Offer(X25519Secret, Identified),
    /// Step 3: wait for `AdoptDone`. The ephemeral key and K are gone.
    Key(Identified),
}

/// A device that adoption added to the registry: step 4 of [DISC-18]. The
/// values come from its `IdentifyReply`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identified {
    /// The device.
    pub device: DeviceId,
    /// `IdentifyReply` key 0.
    pub info: DeviceInfo,
    /// `IdentifyReply` key 1.
    pub capabilities: Capabilities,
}

/// The master's state for one `AdoptRequest`: steps 1 to 4 of [DISC-18].
///
/// Every transition takes `self` by value (unbox the state of
/// [`MasterStep::Continue`] with `*`). The ephemeral private key, the
/// shared secret and K drop (and are wiped) as soon as the step that needs
/// them ends, so nothing is left when adoption ends ([DISC-20]).
#[derive(Debug)]
pub struct MasterAdoption {
    device: DeviceId,
    address: SocketAddrV4,
    system: AdoptingSystem,
    step: Step,
}

/// The result of one event of [`MasterAdoption`].
#[derive(Debug)]
pub enum MasterStep {
    /// Send this request, then pass its response or its failure to the
    /// returned state.
    Continue(Box<MasterAdoption>, OutboundRequest),
    /// Step 4 passed: add the device to the registry with state `adopting`,
    /// and reply Ack to the client ([DISC-18]).
    Adopted(Identified),
    /// Adoption failed: reply this Error to the client. Key 2 names the
    /// device ([CTL-38]).
    Failed(ErrorBody),
}

impl MasterAdoption {
    /// Starts adoption for a client's `AdoptRequest`: step 1 sends Identify
    /// to the address, with a null `to` ([CTL-09]). `ephemeral` is 32 random
    /// bytes for the new X25519 key pair ([DISC-11], [DISC-26]).
    pub fn start(
        request: &AdoptRequest,
        system: AdoptingSystem,
        ephemeral: [u8; 32],
    ) -> MasterStep {
        let adoption = Self {
            device: request.device,
            address: request.address,
            system,
            step: Step::Identify(X25519Secret::from_bytes(ephemeral)),
        };
        let identify = adoption.request(None, Message::Identify);
        MasterStep::Continue(Box::new(adoption), identify)
    }

    /// The device being adopted.
    pub fn device(&self) -> DeviceId {
        self.device
    }

    fn request(&self, to: Option<SenderId>, message: Message) -> OutboundRequest {
        OutboundRequest {
            destination: self.address,
            to,
            message,
        }
    }

    /// Takes the response to the last request.
    ///
    /// - Step 1, `IdentifyReply`: the sender must be the requested device
    ///   (`UNKNOWN_DEVICE`), unadopted (`ADOPTED`) and list the system rate
    ///   (`CAPABILITY`). Then step 2 sends `AdoptOffer` `{system ID,
    ///   pub_M}`.
    /// - Step 2, `AdoptAccept`: derive K (06 section 6.4) and send
    ///   `AdoptKey` with `adopt-secret` (priority2 128, the system's PTP
    ///   domain, [DISC-19]). An all-zero shared secret fails with
    ///   `ADOPT_FAILED` ([DISC-26]).
    /// - Step 3, `AdoptDone`: the receive procedure has checked its tag with
    ///   the system key, so adoption succeeds.
    /// - An Error from the device fails adoption with the device's code
    ///   ([CTL-38]); an unlisted code acts as `INTERNAL` ([CTL-48]).
    pub fn on_response(self, response: &MatchedResponse) -> MasterStep {
        let sender = response.header.sender;
        let device = self.device;
        match (self.step, &response.message) {
            (_, Message::Error(error)) => failed(device, error.code.effective()),
            (Step::Identify(ephemeral), Message::IdentifyReply(reply)) => {
                if sender != SenderId::from(device) {
                    return failed(device, ErrorCode::UnknownDevice);
                }
                if reply.state != AdoptionState::Unadopted {
                    return failed(device, ErrorCode::Adopted);
                }
                if !reply
                    .capabilities
                    .sample_rates
                    .contains(&self.system.sample_rate)
                {
                    return failed(device, ErrorCode::Capability);
                }
                let offer = Message::AdoptOffer(AdoptOffer {
                    system: self.system.system,
                    public: ephemeral.public_key(),
                });
                let identified = Identified {
                    device,
                    info: reply.info.clone(),
                    capabilities: reply.capabilities.clone(),
                };
                let adoption = Self {
                    step: Step::Offer(ephemeral, identified),
                    ..self
                };
                let request = adoption.request(Some(sender), offer);
                MasterStep::Continue(Box::new(adoption), request)
            }
            (Step::Offer(ephemeral, identified), Message::AdoptAccept(accept)) => {
                let adoption = Self {
                    step: Step::Key(identified),
                    ..self
                };
                match adoption.key_message(&ephemeral, &accept.public) {
                    Ok(key) => {
                        let request = adoption.request(Some(sender), key);
                        MasterStep::Continue(Box::new(adoption), request)
                    }
                    Err(_) => failed(device, ErrorCode::AdoptFailed),
                }
            }
            (Step::Key(identified), Message::AdoptDone) => MasterStep::Adopted(identified),
            // The tracker matches each response to its request type, so no
            // other pair reaches here.
            _ => failed(device, ErrorCode::Internal),
        }
    }

    /// Builds `AdoptKey` (06 section 6.5) for `device_public`.
    fn key_message(
        &self,
        ephemeral: &X25519Secret,
        device_public: &X25519Public,
    ) -> Result<Message, super::crypto::AdoptError> {
        let shared = ephemeral.agree(device_public)?;
        let key = AdoptionKey::derive(&self.system.system, &shared);
        let aad = AdoptAad::new(
            &self.system.system,
            self.system.master,
            self.device,
            &ephemeral.public_key(),
            device_public,
        );
        let secret = AdoptSecret {
            system_key: self.system.key.clone(),
            sample_rate: self.system.sample_rate,
            priority2: ClockRole::PRIORITY2_DEFAULT,
            ptp_domain: self.system.ptp_domain,
        };
        Ok(Message::AdoptKey(key.seal(&aad, &secret)))
    }

    /// The last request got no response before its deadline: adoption fails
    /// with `TIMEOUT` ([DISC-18], [CTL-38]).
    pub fn on_no_response(self) -> MasterStep {
        failed(self.device, ErrorCode::Timeout)
    }
}

/// Adoption of `device` failed with `code`. Key 2 names the device
/// ([CTL-38]).
fn failed(device: DeviceId, code: ErrorCode) -> MasterStep {
    MasterStep::Failed(ErrorBody::caused_by(code, device))
}
