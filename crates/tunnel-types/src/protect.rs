//! Protected flows (03-redundancy.md section 9, 05-authority-and-routing.md
//! section 8.8; `cddl/common.cddl` and `cddl/control.cddl`).
//!
//! A protected group joins a main and a backup source endpoint on two
//! senders. Every RX half of a group carries a [`ProtectRef`]; the groups
//! themselves are system state in every device table ([`ProtectGroups`]).

use alloc::collections::BTreeSet;
use alloc::vec::Vec;
use core::num::NonZeroU16;

use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::constants::MAX_PROTECT_GROUPS;
use crate::id::EndpointId;

/// A protected group ID, 1 to 65535, chosen by the client that sets the
/// groups ([ROUTE-85]). CDDL `protect-group-id`. 0 breaks the schema.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct GroupId(pub NonZeroU16);

impl GroupId {
    /// Returns the group ID `id`, or `None` for 0.
    pub const fn new(id: u16) -> Option<Self> {
        match NonZeroU16::new(id) {
            Some(id) => Some(Self(id)),
            None => None,
        }
    }

    /// Returns the number.
    pub const fn get(self) -> u16 {
        self.0.get()
    }
}

impl core::fmt::Display for GroupId {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl<C> Encode<C> for GroupId {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.u16(self.get())?;
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for GroupId {
    fn decode(d: &mut Decoder<'b>, _: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        Self::new(d.u16()?)
            .ok_or_else(|| decode::Error::message("group ID 0 is out of range").at(position))
    }
}

/// Main or backup. CDDL `protect-role`: the role of an RX half, and the
/// side that a receiver plays for a group.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Encode, Decode)]
#[cbor(index_only)]
pub enum Side {
    /// The main flow: from the group's main source endpoint.
    #[n(0)]
    Main,
    /// The backup flow: from the group's backup source endpoint.
    #[n(1)]
    Backup,
}

/// The group and role of a protected RX half. CDDL `protect-ref` in
/// `flow-rx` key 10: `[group, 0, arm]` or `[group, 1]` ([ROUTE-88]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ProtectRef {
    /// A main RX half, with the group's arm count ([ROUTE-89]).
    Main {
        /// The group.
        group: GroupId,
        /// The arm count. A change puts every main RX half of the group,
        /// so each receiver disarms it at T (03 AB-30).
        arm: u16,
    },
    /// A backup RX half.
    Backup {
        /// The group.
        group: GroupId,
    },
}

impl ProtectRef {
    /// Returns the group.
    pub const fn group(self) -> GroupId {
        match self {
            Self::Main { group, .. } | Self::Backup { group } => group,
        }
    }

    /// Returns the role.
    pub const fn side(self) -> Side {
        match self {
            Self::Main { .. } => Side::Main,
            Self::Backup { .. } => Side::Backup,
        }
    }
}

impl<C> Encode<C> for ProtectRef {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        _: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        match *self {
            Self::Main { group, arm } => e.array(3)?.u16(group.get())?.u8(0)?.u16(arm)?,
            Self::Backup { group } => e.array(2)?.u16(group.get())?.u8(1)?,
        };
        Ok(())
    }
}

impl<'b, C> Decode<'b, C> for ProtectRef {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let len = d.array()?;
        let group = GroupId::decode(d, ctx)?;
        match (len, d.u8()?) {
            (Some(3), 0) => Ok(Self::Main {
                group,
                arm: d.u16()?,
            }),
            (Some(2), 1) => Ok(Self::Backup { group }),
            _ => Err(decode::Error::message("protect-ref has a bad form").at(position)),
        }
    }
}

/// One protected group. CDDL `protect-group` ([ROUTE-85]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ProtectGroup {
    /// Key 0: the group ID.
    #[n(0)]
    pub id: GroupId,
    /// Key 1: the main source endpoint.
    #[n(1)]
    pub main: EndpointId,
    /// Key 2: the backup source endpoint.
    #[n(2)]
    pub backup: EndpointId,
}

/// The protected groups of a system: `[* protect-group]` ([ROUTE-85]).
///
/// Groups are in ascending group ID order, one per ID, and no endpoint is in
/// two groups or twice in one group. [`Self::new`] and decoding check
/// these rules, so every value has one encoding; a list that breaks one
/// decodes as `MALFORMED`. The 64-group limit is not a schema rule: the
/// master replies `TOO_LARGE` ([`Self::within_limits`]).
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct ProtectGroups(Vec<ProtectGroup>);

impl ProtectGroups {
    /// No groups.
    pub const fn none() -> Self {
        Self(Vec::new())
    }

    /// Returns the groups when they follow the rules of [ROUTE-85], else
    /// `None`.
    pub fn new(groups: Vec<ProtectGroup>) -> Option<Self> {
        let ascending = groups.windows(2).all(|pair| pair[0].id < pair[1].id);
        let mut endpoints = BTreeSet::new();
        let distinct = groups
            .iter()
            .all(|group| endpoints.insert(group.main) && endpoints.insert(group.backup));
        (ascending && distinct).then_some(Self(groups))
    }

    /// Returns true when there is no group. A device table omits key 7
    /// then.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Returns true when there are at most [`MAX_PROTECT_GROUPS`] groups.
    pub fn within_limits(&self) -> bool {
        self.0.len() <= MAX_PROTECT_GROUPS
    }

    /// Returns the groups in group ID order.
    pub fn iter(&self) -> core::slice::Iter<'_, ProtectGroup> {
        self.0.iter()
    }

    /// Returns the group with this ID.
    pub fn get(&self, id: GroupId) -> Option<&ProtectGroup> {
        self.0
            .binary_search_by_key(&id, |group| group.id)
            .ok()
            .and_then(|at| self.0.get(at))
    }

    /// Returns the group whose main endpoint is `endpoint`.
    pub fn with_main(&self, endpoint: EndpointId) -> Option<&ProtectGroup> {
        self.0.iter().find(|group| group.main == endpoint)
    }

    /// Returns the group that names `endpoint` as main or backup.
    pub fn with_endpoint(&self, endpoint: EndpointId) -> Option<&ProtectGroup> {
        self.0
            .iter()
            .find(|group| group.main == endpoint || group.backup == endpoint)
    }
}

impl<'a> IntoIterator for &'a ProtectGroups {
    type Item = &'a ProtectGroup;
    type IntoIter = core::slice::Iter<'a, ProtectGroup>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<C> Encode<C> for ProtectGroups {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        self.0.encode(e, ctx)
    }
}

impl<'b, C> Decode<'b, C> for ProtectGroups {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let groups: Vec<ProtectGroup> = Decode::decode(d, ctx)?;
        Self::new(groups).ok_or_else(|| {
            decode::Error::message("protected groups break the order or reuse an endpoint")
                .at(position)
        })
    }
}

/// Decodes `device-table` key 7: `[+ protect-group]`. An empty list there
/// breaks the schema; a table with no group omits the key.
pub(crate) fn some_groups<C>(
    d: &mut Decoder<'_>,
    ctx: &mut C,
) -> Result<ProtectGroups, decode::Error> {
    let position = d.position();
    let groups = ProtectGroups::decode(d, ctx)?;
    if groups.is_empty() {
        Err(decode::Error::message("array must have at least one element").at(position))
    } else {
        Ok(groups)
    }
}

/// The state of one protected group on a receiver, for Status key 7
/// ([AB-34]). CDDL `protect-state`: `[group, side, armed, split]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
pub struct ProtectState {
    /// The group.
    #[n(0)]
    pub group: GroupId,
    /// The side that the receiver plays, or must play from its next group
    /// slot after an accepted `ProtectSwitch`.
    #[n(1)]
    pub side: Side,
    /// The group is armed: a missing main slot makes a cut (AB-27, AB-30).
    #[n(2)]
    pub armed: bool,
    /// The split-mix alarm (AB-33).
    #[n(3)]
    pub split: bool,
}

/// One protected group and the side that the master holds for it. CDDL
/// `protect-record` (`query-result-protection`, [ROUTE-69], [ROUTE-91]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Encode, Decode)]
#[cbor(map)]
pub struct ProtectRecord {
    /// Key 0: the group.
    #[n(0)]
    pub group: ProtectGroup,
    /// Key 1: the master's side.
    #[n(1)]
    pub side: Side,
}

/// Encodes `? key => true`: skip the key when false.
#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "minicbor skip_if signature"
)]
pub(crate) const fn is_false(value: &bool) -> bool {
    !*value
}

/// Decodes the value of `? key => true`: the key is present only when true,
/// so `false` breaks the schema.
pub(crate) fn only_true<C>(d: &mut Decoder<'_>, _: &mut C) -> Result<bool, decode::Error> {
    let position = d.position();
    if d.bool()? {
        Ok(true)
    } else {
        Err(decode::Error::message("key is present only when true").at(position))
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;
    use crate::cbor::{self, CborError};

    fn group(id: u16, main: u8, backup: u8) -> ProtectGroup {
        ProtectGroup {
            id: GroupId::new(id).unwrap(),
            main: EndpointId([main; 16]),
            backup: EndpointId([backup; 16]),
        }
    }

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    /// `protect-ref` has two forms, and only these decode.
    #[test]
    fn protect_ref_forms() {
        let main = ProtectRef::Main {
            group: GroupId::new(7).unwrap(),
            arm: 300,
        };
        assert_eq!(cbor::encode(&main), bytes("83 07 00 19012c"));
        assert_eq!(
            cbor::decode::<ProtectRef>(&bytes("83 07 00 19012c")),
            Ok(main)
        );
        let backup = ProtectRef::Backup {
            group: GroupId::new(7).unwrap(),
        };
        assert_eq!(cbor::encode(&backup), bytes("82 07 01"));
        assert_eq!(cbor::decode::<ProtectRef>(&bytes("82 07 01")), Ok(backup));
        for bad in ["83 07 01 00", "82 07 00", "82 00 01", "83 07 02 00"] {
            assert_eq!(
                cbor::decode::<ProtectRef>(&bytes(bad)),
                Err(CborError::Malformed),
                "{bad}"
            );
        }
    }

    /// [ROUTE-85]: ascending IDs, one per ID, no endpoint used twice.
    #[test]
    fn group_list_rules() {
        assert!(ProtectGroups::new(vec![group(1, 1, 2), group(2, 3, 4)]).is_some());
        assert!(ProtectGroups::new(vec![group(2, 1, 2), group(1, 3, 4)]).is_none());
        assert!(ProtectGroups::new(vec![group(1, 1, 2), group(1, 3, 4)]).is_none());
        assert!(ProtectGroups::new(vec![group(1, 1, 2), group(2, 2, 4)]).is_none());
        assert!(ProtectGroups::new(vec![group(1, 1, 1)]).is_none());
        let unordered = cbor::encode(&vec![group(2, 1, 2), group(1, 3, 4)]);
        assert_eq!(
            cbor::decode::<ProtectGroups>(&unordered),
            Err(CborError::Malformed)
        );
        assert_eq!(cbor::decode::<GroupId>(&[0x00]), Err(CborError::Malformed));
    }
}
