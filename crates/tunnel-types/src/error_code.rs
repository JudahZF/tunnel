//! Control error codes and the Error body (04-control-protocol.md sections
//! 5.4 and 8).

use alloc::string::String;
use core::net::SocketAddrV4;

use minicbor::{Decode, Encode};

use crate::id::{DeviceId, Epoch};

/// The error code of an Error response. CDDL `error-code`, table in 04
/// section 8.
///
/// Both the control layer (which encodes Error bodies) and the routing state
/// machines (which decide the code) use it. CBOR decoding of this type alone
/// reports a code that is not in the table as an unknown enum value. Key 0 of
/// an Error body accepts every `u16` through [`ErrorBodyCode`] ([CTL-48]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(index_only)]
#[repr(u16)]
pub enum ErrorCode {
    /// Body does not match the schema, or the CBOR is not deterministic.
    #[n(1)]
    Malformed = 1,
    /// Envelope version is not supported.
    #[n(2)]
    UnsupportedVersion = 2,
    /// Message type is reserved or unknown.
    #[n(3)]
    UnknownType = 3,
    /// An enum value is unknown.
    #[n(4)]
    UnknownValue = 4,
    /// The receiver is not master.
    #[n(5)]
    NotMaster = 5,
    /// The epoch is lower than the receiver's accepted epoch `E_acc`.
    #[n(6)]
    StaleEpoch = 6,
    /// The sender is not the current grandmaster, or its epoch does not
    /// match.
    #[n(7)]
    WrongMaster = 7,
    /// The receiver cannot take the request now.
    #[n(8)]
    Busy = 8,
    /// The value changed during a chunked read.
    #[n(9)]
    SnapshotChanged = 9,
    /// Chunk offset or length is wrong.
    #[n(10)]
    BadChunk = 10,
    /// A value is larger than the receiver can hold.
    #[n(11)]
    TooLarge = 11,
    /// The device ID is not in the registry.
    #[n(12)]
    UnknownDevice = 12,
    /// The endpoint ID is not declared, or has no active host.
    #[n(13)]
    UnknownEndpoint = 13,
    /// The flow ID is not in the device table.
    #[n(14)]
    UnknownFlow = 14,
    /// No staged transaction has this ID.
    #[n(15)]
    UnknownTxn = 15,
    /// The transaction ID is not higher than the last one (ROUTE-13).
    #[n(16)]
    StaleTxn = 16,
    /// The generation of a flow half is wrong.
    #[n(17)]
    BadGeneration = 17,
    /// A channel, endpoint or map reference is wrong.
    #[n(18)]
    BadReference = 18,
    /// The change needs a capability the device lacks.
    #[n(19)]
    Capability = 19,
    /// The change exceeds a declared limit.
    #[n(20)]
    Limit = 20,
    /// Two hosts declare the endpoint with a different kind or channel
    /// count.
    #[n(21)]
    EndpointMismatch = 21,
    /// The device is already adopted.
    #[n(22)]
    Adopted = 22,
    /// The message is not valid in the receiver's current state.
    #[n(23)]
    BadState = 23,
    /// AEAD decryption or a key check failed.
    #[n(24)]
    AdoptFailed = 24,
    /// The request is allowed only from the same host.
    #[n(25)]
    NotLocal = 25,
    /// A device that the master needed did not respond.
    #[n(26)]
    Timeout = 26,
    /// Any other failure.
    #[n(27)]
    Internal = 27,
    /// The route policy refuses a route ([ROUTE-79]).
    #[n(28)]
    Denied = 28,
}

impl ErrorCode {
    /// Returns the code number of the table in 04 section 8.
    pub const fn code(self) -> u16 {
        self as u16
    }

    /// Returns the error code with this number, or `None` if the table in 04
    /// section 8 does not list it (0 is reserved).
    pub const fn from_code(code: u16) -> Option<Self> {
        Some(match code {
            1 => Self::Malformed,
            2 => Self::UnsupportedVersion,
            3 => Self::UnknownType,
            4 => Self::UnknownValue,
            5 => Self::NotMaster,
            6 => Self::StaleEpoch,
            7 => Self::WrongMaster,
            8 => Self::Busy,
            9 => Self::SnapshotChanged,
            10 => Self::BadChunk,
            11 => Self::TooLarge,
            12 => Self::UnknownDevice,
            13 => Self::UnknownEndpoint,
            14 => Self::UnknownFlow,
            15 => Self::UnknownTxn,
            16 => Self::StaleTxn,
            17 => Self::BadGeneration,
            18 => Self::BadReference,
            19 => Self::Capability,
            20 => Self::Limit,
            21 => Self::EndpointMismatch,
            22 => Self::Adopted,
            23 => Self::BadState,
            24 => Self::AdoptFailed,
            25 => Self::NotLocal,
            26 => Self::Timeout,
            27 => Self::Internal,
            28 => Self::Denied,
            _ => return None,
        })
    }
}

/// Key 0 of an Error body, as it is on the wire: a code of the table in 04
/// section 8, or a code that the table does not list ([CTL-48]).
///
/// It keeps the raw value, so a decode and re-encode of an Error body gives
/// the same bytes. A requester acts on [`ErrorBodyCode::effective`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ErrorBodyCode {
    /// A code of the table in 04 section 8.
    Listed(ErrorCode),
    /// A code that 04 section 8 does not list, for example from a responder
    /// of a later version. Never a listed code.
    Unlisted(u16),
}

impl ErrorBodyCode {
    /// Reads a raw code. A code that the table lists is always
    /// [`ErrorBodyCode::Listed`].
    pub const fn from_code(code: u16) -> Self {
        match ErrorCode::from_code(code) {
            Some(listed) => Self::Listed(listed),
            None => Self::Unlisted(code),
        }
    }

    /// The raw code number.
    pub const fn code(self) -> u16 {
        match self {
            Self::Listed(listed) => listed.code(),
            Self::Unlisted(code) => code,
        }
    }

    /// The code that the requester acts on: a listed code as it is, and
    /// `INTERNAL` for an unlisted code ([CTL-48]).
    pub const fn effective(self) -> ErrorCode {
        match self {
            Self::Listed(listed) => listed,
            Self::Unlisted(_) => ErrorCode::Internal,
        }
    }
}

impl From<ErrorCode> for ErrorBodyCode {
    fn from(code: ErrorCode) -> Self {
        Self::Listed(code)
    }
}

impl<C> Encode<C> for ErrorBodyCode {
    fn encode<W: minicbor::encode::Write>(
        &self,
        e: &mut minicbor::Encoder<W>,
        _: &mut C,
    ) -> Result<(), minicbor::encode::Error<W::Error>> {
        e.u16(self.code())?;
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for ErrorBodyCode {
    fn decode(d: &mut minicbor::Decoder<'b>, _: &mut C) -> Result<Self, minicbor::decode::Error> {
        d.u16().map(Self::from_code)
    }
}

/// The body of an Error response. CDDL `error` (04 sections 5.4 and 8).
///
/// The control layer encodes it. The routing state machines give it as the
/// reason they refuse a command or a client request, so the control layer
/// sends what routing decided with no conversion.
#[derive(Clone, Debug, PartialEq, Eq, Encode, Decode)]
#[cbor(map)]
pub struct ErrorBody {
    /// Key 0: the error code ([CTL-28]). Any `u16` decodes; a code outside
    /// the table of 04 section 8 is kept as it is and acts as `INTERNAL`
    /// ([CTL-48]).
    #[n(0)]
    pub code: ErrorBodyCode,
    /// Key 1: detail for logs only, 0 to 128 bytes of UTF-8. Implementations
    /// must not make decisions from it ([CTL-28]).
    #[cbor(n(1), decode_with = "crate::cbor::some_text::<128>")]
    pub detail: Option<String>,
    /// Key 2: the device that caused the error, from the master to a client
    /// ([CTL-38]).
    #[n(2)]
    pub device: Option<DeviceId>,
    /// Key 3: with `NOT_MASTER`, the control address of the current master
    /// ([CTL-30]).
    #[n(3)]
    pub master: Option<SocketAddrV4>,
    /// Key 4: with `STALE_EPOCH`, the receiver's accepted epoch `E_acc`
    /// ([CTL-29]).
    #[n(4)]
    pub accepted_epoch: Option<Epoch>,
}

impl ErrorBody {
    /// The master's reply when it fails a client request because of
    /// `device`: key 0 is the device's error code (or `TIMEOUT`), key 2 the
    /// device ([CTL-38]).
    pub const fn caused_by(code: ErrorCode, device: DeviceId) -> Self {
        Self {
            code: ErrorBodyCode::Listed(code),
            detail: None,
            device: Some(device),
            master: None,
            accepted_epoch: None,
        }
    }

    /// `NOT_MASTER`, with the current master's control address in key 3
    /// when the sender knows it ([CTL-30]).
    pub const fn not_master(master: Option<SocketAddrV4>) -> Self {
        Self {
            code: ErrorBodyCode::Listed(ErrorCode::NotMaster),
            detail: None,
            device: None,
            master,
            accepted_epoch: None,
        }
    }

    /// `STALE_EPOCH`, with the receiver's accepted epoch `E_acc` in key 4
    /// ([CTL-29]).
    pub const fn stale_epoch(accepted_epoch: Epoch) -> Self {
        Self {
            code: ErrorBodyCode::Listed(ErrorCode::StaleEpoch),
            detail: None,
            device: None,
            master: None,
            accepted_epoch: Some(accepted_epoch),
        }
    }
}

impl From<ErrorCode> for ErrorBody {
    /// An Error body with only key 0.
    fn from(code: ErrorCode) -> Self {
        Self {
            code: ErrorBodyCode::Listed(code),
            detail: None,
            device: None,
            master: None,
            accepted_epoch: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cbor::{self, CborError};

    #[test]
    fn codes_match_the_table() {
        for code in 0..=29 {
            let error = ErrorCode::from_code(code);
            assert_eq!(
                error.map(ErrorCode::code),
                (1..=28).contains(&code).then_some(code)
            );
            if let Some(error) = error {
                assert_eq!(cbor::decode(&cbor::encode(&error)), Ok(error));
            }
        }
        assert_eq!(cbor::encode(&ErrorCode::Internal), [0x18, 0x1b]);
        assert_eq!(
            cbor::decode::<ErrorCode>(&[0x18, 0x1d]),
            Err(CborError::UnknownValue)
        );
    }

    /// CTL-48: an Error body with a code that 04 section 8 does not list
    /// decodes, acts as INTERNAL and re-encodes unchanged.
    #[test]
    fn unlisted_code_is_kept_and_reads_as_internal() {
        let bytes = [0xa1, 0x00, 0x18, 0x63];
        let body: ErrorBody = cbor::decode(&bytes).unwrap();
        assert_eq!(body.code, ErrorBodyCode::Unlisted(99));
        assert_eq!(body.code.effective(), ErrorCode::Internal);
        assert_eq!(cbor::encode(&body), bytes);
        assert_eq!(
            ErrorBodyCode::from_code(27),
            ErrorBodyCode::Listed(ErrorCode::Internal)
        );
    }
}
