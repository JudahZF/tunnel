//! The route policy (05-authority-and-routing.md section 8.6; `route-policy`
//! in `cddl/control.cddl`).
//!
//! The master checks routes against it ([ROUTE-79]); devices only store it
//! with their table ([ROUTE-81]).

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use minicbor::data::Type;
use minicbor::decode::{self, Decoder};
use minicbor::encode::{self, Encoder, Write};
use minicbor::{Decode, Encode};

use crate::constants::{MAX_POLICY_GRANTS, MAX_POLICY_RULES};
use crate::id::{DeviceId, EndpointId};

/// One grant of a policy rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum SinkGrant {
    /// `policy-rule` key 1: this sink endpoint, on every host.
    Endpoint(EndpointId),
    /// `policy-rule` key 2: every sink endpoint while this device is its
    /// active host.
    Device(DeviceId),
}

/// The grants of one rule. A rule of [`PolicyRules`] always has at least
/// one grant.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct RuleGrants {
    /// Key 1: sink endpoints.
    pub endpoints: BTreeSet<EndpointId>,
    /// Key 2: devices.
    pub devices: BTreeSet<DeviceId>,
}

/// The rules of a route policy, one per source endpoint. CDDL
/// `route-policy`: `[* policy-rule]`.
///
/// The ordered collections give the one encoding of [ROUTE-77]: rules in
/// source order, and each grant list in ascending order with no duplicates.
/// Rules come only from [`PolicyRules::grant`] and decoding, so no rule is
/// empty. Decoding rejects every other form as `MALFORMED`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct PolicyRules(BTreeMap<EndpointId, RuleGrants>);

impl PolicyRules {
    /// Returns a policy with no rules: it refuses every route.
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Adds `grant` to the rule of `source`, and makes the rule if it is
    /// new.
    pub fn grant(&mut self, source: EndpointId, grant: SinkGrant) {
        let grants = self.0.entry(source).or_default();
        match grant {
            SinkGrant::Endpoint(sink) => grants.endpoints.insert(sink),
            SinkGrant::Device(device) => grants.devices.insert(device),
        };
    }

    /// Returns the rules in source endpoint order.
    pub fn rules(&self) -> impl ExactSizeIterator<Item = (&EndpointId, &RuleGrants)> {
        self.0.iter()
    }

    /// Returns true when a route from `source` to `sink`, whose active host
    /// is `sink_host`, is allowed ([ROUTE-76]). A source with no rule has
    /// no allowed sink.
    pub fn allows(&self, source: EndpointId, sink: EndpointId, sink_host: DeviceId) -> bool {
        self.0.get(&source).is_some_and(|grants| {
            grants.endpoints.contains(&sink) || grants.devices.contains(&sink_host)
        })
    }

    /// Returns true when the policy has at most [`MAX_POLICY_RULES`] rules
    /// and [`MAX_POLICY_GRANTS`] grants ([ROUTE-78]).
    pub fn within_limits(&self) -> bool {
        let grants: usize = self
            .0
            .values()
            .map(|g| g.endpoints.len() + g.devices.len())
            .sum();
        self.0.len() <= MAX_POLICY_RULES && grants <= MAX_POLICY_GRANTS
    }
}

impl FromIterator<(EndpointId, SinkGrant)> for PolicyRules {
    fn from_iter<I: IntoIterator<Item = (EndpointId, SinkGrant)>>(grants: I) -> Self {
        let mut rules = Self::new();
        for (source, grant) in grants {
            rules.grant(source, grant);
        }
        rules
    }
}

impl<C> Encode<C> for PolicyRules {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        e.array(self.0.len() as u64)?;
        for (source, grants) in &self.0 {
            let endpoints = !grants.endpoints.is_empty();
            let devices = !grants.devices.is_empty();
            e.map(1 + u64::from(endpoints) + u64::from(devices))?
                .u8(0)?
                .encode_with(source, ctx)?;
            if endpoints {
                e.u8(1)?.encode_with(&grants.endpoints, ctx)?;
            }
            if devices {
                e.u8(2)?.encode_with(&grants.devices, ctx)?;
            }
        }
        Ok(())
    }
}

/// `policy-rule` as it is on the wire, before the checks of [ROUTE-77].
#[derive(Decode)]
#[cbor(map)]
struct WireRule {
    #[n(0)]
    source: EndpointId,
    #[cbor(n(1), decode_with = "crate::cbor::some_non_empty")]
    endpoints: Option<Vec<EndpointId>>,
    #[cbor(n(2), decode_with = "crate::cbor::some_non_empty")]
    devices: Option<Vec<DeviceId>>,
}

/// Returns the items as a set when they are in strictly ascending order.
fn ascending<T: Ord>(items: Option<Vec<T>>) -> Option<BTreeSet<T>> {
    let items = items.unwrap_or_default();
    items
        .windows(2)
        .all(|pair| pair[0] < pair[1])
        .then(|| items.into_iter().collect())
}

impl<'b, C> Decode<'b, C> for PolicyRules {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        let position = d.position();
        let not_canonical = || {
            decode::Error::message("route policy breaks the order rules of ROUTE-77").at(position)
        };
        let wire: Vec<WireRule> = Decode::decode(d, ctx)?;
        let mut rules = BTreeMap::new();
        for rule in wire {
            if rule.endpoints.is_none() && rule.devices.is_none() {
                return Err(not_canonical());
            }
            if rules
                .last_key_value()
                .is_some_and(|(last, _)| *last >= rule.source)
            {
                return Err(not_canonical());
            }
            let grants = RuleGrants {
                endpoints: ascending(rule.endpoints).ok_or_else(not_canonical)?,
                devices: ascending(rule.devices).ok_or_else(not_canonical)?,
            };
            rules.insert(rule.source, grants);
        }
        Ok(Self(rules))
    }
}

/// The route policy of a system. CDDL `route-policy / null`
/// (`set-route-policy` key 0, change `[7, ...]`, `query-result-route-policy`);
/// `device-table` key 6, absent for [`RoutePolicy::Open`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub enum RoutePolicy {
    /// No route policy: every route is allowed, as in a system that never
    /// set one ([ROUTE-75]). Encoded as null.
    #[default]
    Open,
    /// A policy: only the routes that its rules grant are allowed.
    Rules(PolicyRules),
}

impl RoutePolicy {
    /// Returns true for [`RoutePolicy::Open`]. A table omits key 6 then
    /// ([ROUTE-81]).
    pub const fn is_open(&self) -> bool {
        matches!(self, Self::Open)
    }

    /// Returns true when the policy allows a route from `source` to
    /// `sink`, whose active host is `sink_host` ([ROUTE-75], [ROUTE-76]).
    pub fn allows(&self, source: EndpointId, sink: EndpointId, sink_host: DeviceId) -> bool {
        match self {
            Self::Open => true,
            Self::Rules(rules) => rules.allows(source, sink, sink_host),
        }
    }
}

impl<C> Encode<C> for RoutePolicy {
    fn encode<W: Write>(
        &self,
        e: &mut Encoder<W>,
        ctx: &mut C,
    ) -> Result<(), encode::Error<W::Error>> {
        match self {
            Self::Open => e.null()?.ok(),
            Self::Rules(rules) => rules.encode(e, ctx),
        }
    }
}

impl<'b, C> Decode<'b, C> for RoutePolicy {
    fn decode(d: &mut Decoder<'b>, ctx: &mut C) -> Result<Self, decode::Error> {
        if d.datatype()? == Type::Null {
            d.null()?;
            Ok(Self::Open)
        } else {
            PolicyRules::decode(d, ctx).map(Self::Rules)
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::format;
    use alloc::string::String;

    use super::*;
    use crate::cbor::{self, CborError};

    const SOURCE: EndpointId = EndpointId([0x11; 16]);
    const OTHER_SOURCE: EndpointId = EndpointId([0x33; 16]);
    const SINK: EndpointId = EndpointId([0x22; 16]);
    const DEVICE: DeviceId = DeviceId([2; 8]);

    fn bytes(hex: &str) -> Vec<u8> {
        hex::decode(hex.replace(' ', "")).unwrap()
    }

    fn id(byte: u8, len: usize) -> String {
        format!("{byte:02x}").repeat(len)
    }

    /// [ROUTE-77]: one encoding per policy, whatever order the grants come
    /// in; null is no policy.
    #[test]
    fn policy_bytes() {
        let rules: PolicyRules = [
            (OTHER_SOURCE, SinkGrant::Device(DEVICE)),
            (SOURCE, SinkGrant::Device(DEVICE)),
            (SOURCE, SinkGrant::Endpoint(SINK)),
            (SOURCE, SinkGrant::Device(DEVICE)),
        ]
        .into_iter()
        .collect();
        let policy = RoutePolicy::Rules(rules);
        let expected = bytes(&format!(
            "82 a3 00 50 {} 01 81 50 {} 02 81 48 {} a2 00 50 {} 02 81 48 {}",
            id(0x11, 16),
            id(0x22, 16),
            id(0x02, 8),
            id(0x33, 16),
            id(0x02, 8),
        ));
        assert_eq!(cbor::encode(&policy), expected);
        assert_eq!(cbor::decode(&expected), Ok(policy));
        assert_eq!(cbor::encode(&RoutePolicy::Open), [0xf6]);
        assert_eq!(cbor::decode(&[0xf6]), Ok(RoutePolicy::Open));
        let empty = RoutePolicy::Rules(PolicyRules::new());
        assert_eq!(cbor::decode(&[0x80]), Ok(empty));
    }

    /// [ROUTE-77]: every other form breaks the schema.
    #[test]
    fn non_canonical_policies_are_malformed() {
        let (a, b, c) = (id(0x11, 16), id(0x22, 16), id(0x33, 16));
        for hex in [
            // Rules out of source order, and two rules for one source.
            format!("82 a1 00 50 {c} 01 81 50 {b}  a1 00 50 {a} 01 81 50 {b}"),
            format!("82 a1 00 50 {a} 01 81 50 {b}  a1 00 50 {a} 01 81 50 {c}"),
            // Sinks out of order, a duplicate sink, an empty list, no grant.
            format!("81 a2 00 50 {a} 01 82 50 {c} 50 {b}"),
            format!("81 a2 00 50 {a} 01 82 50 {b} 50 {b}"),
            format!("81 a2 00 50 {a} 01 80"),
            format!("81 a1 00 50 {a}"),
        ] {
            assert_eq!(
                cbor::decode::<RoutePolicy>(&bytes(&hex)),
                Err(CborError::Malformed),
                "{hex}"
            );
        }
    }

    /// [ROUTE-75], [ROUTE-76]: no policy allows everything; a policy denies
    /// by default and grants by sink endpoint or by the sink's host.
    #[test]
    fn allows_only_granted_routes() {
        let host = DeviceId([9; 8]);
        assert!(RoutePolicy::Open.allows(SOURCE, SINK, host));
        let mut rules = PolicyRules::new();
        assert!(!rules.allows(SOURCE, SINK, host));
        rules.grant(SOURCE, SinkGrant::Endpoint(SINK));
        rules.grant(OTHER_SOURCE, SinkGrant::Device(DEVICE));
        assert!(rules.allows(SOURCE, SINK, host));
        assert!(!rules.allows(SOURCE, EndpointId([0x44; 16]), DEVICE));
        assert!(rules.allows(OTHER_SOURCE, EndpointId([0x44; 16]), DEVICE));
        assert!(!rules.allows(OTHER_SOURCE, SINK, host));
    }

    /// [ROUTE-78]: the limits, and the largest encoding that the spec gives
    /// for them.
    #[test]
    fn limits_and_largest_encoding() {
        let endpoint = |n: u64| {
            let mut id = [0; 16];
            id[..8].copy_from_slice(&n.to_be_bytes());
            EndpointId(id)
        };
        // 256 rules with both keys: one device and three sink endpoints
        // each, 1024 grants in total.
        let mut rules = PolicyRules::new();
        for rule in 0..MAX_POLICY_RULES as u64 {
            rules.grant(endpoint(rule), SinkGrant::Device(DeviceId([1; 8])));
            for grant in 0..3 {
                rules.grant(endpoint(rule), SinkGrant::Endpoint(endpoint(1000 + grant)));
            }
        }
        assert!(rules.within_limits());
        assert!(cbor::encode(&rules).len() <= 24_323);
        rules.grant(endpoint(u64::MAX), SinkGrant::Endpoint(SINK));
        assert!(!rules.within_limits());
    }
}
