//! The stored records of a device.
//!
//! Each [`Record`] has one [`StoreKey`] and a fixed byte layout. Small
//! records are plain big-endian bytes; the table is its deterministic CBOR
//! `device-table` ([ROUTE-73]). Writers:
//!
//! | Record | Written by |
//! | --- | --- |
//! | [`DeviceId`] | tunnel-device, once ([DISC-08]) |
//! | [`Membership`], [`SystemKey`] | tunnel-device: system creation, adoption ([PROF-22], [DISC-23]) |
//! | [`StoredClock`] | the PTP driver, for each `Output::Store` of the clock state machine, before later outputs take effect |
//! | [`AcceptedEpoch`] | the control driver ([ROUTE-09]) and the PTP driver (on `Authority::Start` and `NewEpoch`, before the first established Announce, [ROUTE-11]), both through [`raise_accepted_epoch`] |
//! | [`DeviceTable`] | the control driver, within 1 s of a commit ([ROUTE-30]) and after a `PtpEvent::Stored` that changes the role |
//! | [`LastMaster`] | the control driver ([DISC-13]) |
//! | [`MasterList`] | the operator, through tunnel-device ([DISC-12]) |

use std::net::{Ipv4Addr, SocketAddrV4};

use tunnel_ptp::StoredClock;
use tunnel_types::cbor;
use tunnel_types::{
    ClockRole, DeviceId, DeviceTable, Epoch, SampleRate, SystemId, SystemKey, wipe,
};

use crate::store::{Store, StoreError, StoreKey};

/// A typed value of one [`StoreKey`].
pub trait Record: Sized {
    /// The key.
    const KEY: StoreKey;

    /// The stored bytes.
    fn to_bytes(&self) -> Vec<u8>;

    /// The record of stored bytes, or `None` when they are not one.
    fn from_bytes(bytes: &[u8]) -> Option<Self>;
}

/// Loads a record. `None` when there is none. The stored bytes are wiped
/// after the decode: one of the records is the system key ([PROF-27]).
///
/// # Errors
///
/// [`StoreError::Corrupt`] when the value fails its check or does not
/// decode; the caller then acts as if there were none ([PROF-24]).
/// [`StoreError::Io`].
pub fn load<R: Record>(store: &dyn Store) -> Result<Option<R>, StoreError> {
    let Some(mut bytes) = store.load(R::KEY)? else {
        return Ok(None);
    };
    let record = R::from_bytes(&bytes);
    wipe(&mut bytes);
    record.map(Some).ok_or(StoreError::Corrupt(R::KEY))
}

/// Saves a record atomically ([PROF-20]), and wipes its bytes after the
/// write ([PROF-27]).
///
/// # Errors
///
/// [`StoreError::Io`].
pub fn save<R: Record>(store: &dyn Store, record: &R) -> Result<(), StoreError> {
    let mut bytes = record.to_bytes();
    let result = store.save(R::KEY, &bytes);
    wipe(&mut bytes);
    result
}

/// Raises the stored `E_acc` to `epoch`; never lowers it ([ROUTE-08]). The
/// control driver and the PTP driver both call it, from their threads.
///
/// # Errors
///
/// [`StoreError::Io`].
pub fn raise_accepted_epoch(store: &dyn Store, epoch: Epoch) -> Result<(), StoreError> {
    store.update(StoreKey::AcceptedEpoch, &mut |old| {
        let old = old.and_then(AcceptedEpoch::from_bytes);
        old.is_none_or(|AcceptedEpoch(old)| old < epoch)
            .then(|| AcceptedEpoch(epoch).to_bytes())
    })
}

/// Erases the system state at release ([DISC-35], [PROF-27]): system ID,
/// system key, sample rate, PTP domain, `E_s`, `E_acc`, clock role, table
/// (with the system config) and last master address. Keeps the device ID
/// and the configured master addresses.
///
/// # Errors
///
/// The first [`StoreError::Io`]; the erase goes on with the other keys.
pub fn wipe_membership(store: &dyn Store) -> Result<(), StoreError> {
    let keys = [
        StoreKey::SystemKey,
        StoreKey::Membership,
        StoreKey::Clock,
        StoreKey::AcceptedEpoch,
        StoreKey::Table,
        StoreKey::LastMaster,
    ];
    keys.into_iter()
        .map(|key| store.erase(key))
        .fold(Ok(()), Result::and)
}

/// System membership without the key ([DISC-23], [PROF-22]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Membership {
    /// The system ID.
    pub system: SystemId,
    /// The system sample rate.
    pub sample_rate: SampleRate,
    /// The PTP domainNumber, 0 to 127.
    pub ptp_domain: u8,
}

/// `E_acc` ([ROUTE-08]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AcceptedEpoch(pub Epoch);

/// The control address of the last accepted master ([DISC-13]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct LastMaster(pub SocketAddrV4);

/// Up to 4 configured master control addresses ([DISC-12]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct MasterList(pub Vec<SocketAddrV4>);

impl MasterList {
    /// The most addresses a device stores ([DISC-12]).
    pub const MAX: usize = 4;
}

fn address_bytes(address: SocketAddrV4) -> [u8; 6] {
    let [a, b, c, d] = address.ip().octets();
    let [high, low] = address.port().to_be_bytes();
    [a, b, c, d, high, low]
}

fn address_from(bytes: &[u8]) -> Option<SocketAddrV4> {
    let [a, b, c, d, high, low] = <[u8; 6]>::try_from(bytes).ok()?;
    Some(SocketAddrV4::new(
        Ipv4Addr::new(a, b, c, d),
        u16::from_be_bytes([high, low]),
    ))
}

impl Record for DeviceId {
    const KEY: StoreKey = StoreKey::DeviceId;

    fn to_bytes(&self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        Self::try_from(bytes).ok()
    }
}

impl Record for SystemKey {
    const KEY: StoreKey = StoreKey::SystemKey;

    fn to_bytes(&self) -> Vec<u8> {
        self.as_bytes().to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        <[u8; 32]>::try_from(bytes).ok().map(Self::from_bytes)
    }
}

impl Record for Membership {
    const KEY: StoreKey = StoreKey::Membership;

    /// System ID (16), rate in Hz (4), domain (1).
    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = self.system.0.to_vec();
        bytes.extend_from_slice(&self.sample_rate.hz().to_be_bytes());
        bytes.push(self.ptp_domain);
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let (system, rest) = bytes.split_first_chunk::<16>()?;
        let (rate, rest) = rest.split_first_chunk::<4>()?;
        let [ptp_domain] = <[u8; 1]>::try_from(rest).ok()?;
        Some(Self {
            system: SystemId(*system),
            sample_rate: SampleRate::from_hz(u32::from_be_bytes(*rate))?,
            ptp_domain,
        })
    }
}

impl Record for StoredClock {
    const KEY: StoreKey = StoreKey::Clock;

    /// priority1 (1), priority2 (1), `E_s` (4).
    fn to_bytes(&self) -> Vec<u8> {
        let mut bytes = vec![self.role.priority1, self.role.priority2];
        bytes.extend_from_slice(&self.epoch.0.to_be_bytes());
        bytes
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let [priority1, priority2, e0, e1, e2, e3] = <[u8; 6]>::try_from(bytes).ok()?;
        Some(Self {
            role: ClockRole {
                priority1,
                priority2,
            },
            epoch: Epoch(u32::from_be_bytes([e0, e1, e2, e3])),
        })
    }
}

impl Record for AcceptedEpoch {
    const KEY: StoreKey = StoreKey::AcceptedEpoch;

    fn to_bytes(&self) -> Vec<u8> {
        self.0.0.to_be_bytes().to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        <[u8; 4]>::try_from(bytes)
            .ok()
            .map(|bytes| Self(Epoch(u32::from_be_bytes(bytes))))
    }
}

impl Record for DeviceTable {
    const KEY: StoreKey = StoreKey::Table;

    /// The deterministic CBOR `device-table`. Restore it with
    /// `tunnel_routing::table::restore_table`, which also applies the boot
    /// rules of [ROUTE-32] and [PROF-24].
    fn to_bytes(&self) -> Vec<u8> {
        cbor::encode(self)
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        cbor::decode(bytes).ok()
    }
}

impl Record for LastMaster {
    const KEY: StoreKey = StoreKey::LastMaster;

    fn to_bytes(&self) -> Vec<u8> {
        address_bytes(self.0).to_vec()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        address_from(bytes).map(Self)
    }
}

impl Record for MasterList {
    const KEY: StoreKey = StoreKey::MasterList;

    fn to_bytes(&self) -> Vec<u8> {
        self.0.iter().copied().flat_map(address_bytes).collect()
    }

    fn from_bytes(bytes: &[u8]) -> Option<Self> {
        let chunks = bytes.chunks(6);
        if !bytes.len().is_multiple_of(6) || chunks.len() > Self::MAX {
            return None;
        }
        chunks.map(address_from).collect::<Option<_>>().map(Self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::MemoryStore;

    /// Each record reads back as written; the release wipe keeps only the
    /// device ID and the configured masters ([DISC-35]).
    #[test]
    fn records_round_trip_and_wipe() {
        let store = MemoryStore::new();
        let master = SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 5141);
        let membership = Membership {
            system: SystemId([3; 16]),
            sample_rate: SampleRate::Hz96000,
            ptp_domain: 84,
        };
        let clock = StoredClock {
            role: ClockRole {
                priority1: 128,
                priority2: 7,
            },
            epoch: Epoch(9),
        };
        save(&store, &DeviceId([2, 0, 0, 0xff, 0xfe, 0, 0, 1])).unwrap();
        save(&store, &membership).unwrap();
        save(&store, &clock).unwrap();
        save(&store, &LastMaster(master)).unwrap();
        save(&store, &MasterList(vec![master; 2])).unwrap();
        assert_eq!(load::<Membership>(&store).unwrap(), Some(membership));
        assert_eq!(load::<StoredClock>(&store).unwrap(), Some(clock));
        assert_eq!(
            load::<MasterList>(&store).unwrap(),
            Some(MasterList(vec![master; 2]))
        );

        raise_accepted_epoch(&store, Epoch(4)).unwrap();
        raise_accepted_epoch(&store, Epoch(2)).unwrap();
        assert_eq!(
            load::<AcceptedEpoch>(&store).unwrap(),
            Some(AcceptedEpoch(Epoch(4)))
        );

        wipe_membership(&store).unwrap();
        assert_eq!(store.keys(), [StoreKey::DeviceId, StoreKey::MasterList]);
    }

    /// Bytes that are not the record read as corrupt ([PROF-24]).
    #[test]
    fn bad_bytes_are_corrupt() {
        let store = MemoryStore::new();
        store.save(StoreKey::Membership, &[0; 21]).unwrap();
        assert!(matches!(
            load::<Membership>(&store),
            Err(StoreError::Corrupt(StoreKey::Membership))
        ));
    }
}
