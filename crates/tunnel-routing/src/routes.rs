//! The master's route set (05 section 8.1).

use alloc::collections::BTreeMap;

use tunnel_types::{
    ChannelRef, DeviceId, EndpointDecl, EndpointId, EndpointKind, Route, RouteOp, RouteOpKind,
    RoutePolicy,
};

use crate::build::PlanError;

/// Checks routes against the endpoints that have an active host: step 1
/// of [ROUTE-35], route by route. `endpoints` holds each such endpoint as
/// its active host declares it.
///
/// A route range is valid exactly when its first and its last route are,
/// so the master checks those two routes of each route-op.
///
/// # Errors
///
/// - [`PlanError::UnknownEndpoint`] when the source or the sink endpoint
///   is not in `endpoints`; both are checked before the next rule.
/// - [`PlanError::BadReference`] when the source is not a source endpoint,
///   the sink is not a sink endpoint, or a channel index is not below the
///   channel count.
pub fn check_routes(
    routes: impl IntoIterator<Item = Route>,
    endpoints: &BTreeMap<EndpointId, EndpointDecl>,
) -> Result<(), PlanError> {
    for route in routes {
        let decl = |endpoint: EndpointId| {
            endpoints
                .get(&endpoint)
                .ok_or(PlanError::UnknownEndpoint(endpoint))
        };
        let (source, sink) = (decl(route.source.endpoint)?, decl(route.sink.endpoint)?);
        let fits = |channel: &ChannelRef, decl: &EndpointDecl, kind: EndpointKind| {
            decl.kind == kind && channel.channel < decl.channel_count
        };
        if !fits(&route.source, source, EndpointKind::Source)
            || !fits(&route.sink, sink, EndpointKind::Sink)
        {
            return Err(PlanError::BadReference);
        }
    }
    Ok(())
}

/// The routes of a system, keyed by sink channel.
///
/// Implements [ROUTE-34]: a sink channel has at most one route, and a
/// source channel can have many. Iteration is in sink channel order, the
/// order of Query kind routes ([ROUTE-69]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RouteSet(BTreeMap<ChannelRef, ChannelRef>);

impl RouteSet {
    /// Returns an empty route set.
    pub const fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Adds a route and replaces any route to the same sink. Returns the
    /// source of the replaced route.
    pub fn insert(&mut self, route: Route) -> Option<ChannelRef> {
        self.0.insert(route.sink, route.source)
    }

    /// Returns the source routed to `sink`.
    pub fn source_of(&self, sink: &ChannelRef) -> Option<ChannelRef> {
        self.0.get(sink).copied()
    }

    /// Returns true when a route goes to `sink`.
    pub fn routes_sink(&self, sink: &ChannelRef) -> bool {
        self.0.contains_key(sink)
    }

    /// Applies one route operation, as step 2 of [ROUTE-35] says. `add`
    /// sets the route to sink channel `sink-first + i` to source channel
    /// `source-first + i`. `remove` deletes the route to sink channel
    /// `sink-first + i` only when its source is `source-first + i`.
    ///
    /// The caller checks the ranges first (step 1). An index past 65 535
    /// ends the operation.
    pub fn apply(&mut self, op: &RouteOp) {
        let range = &op.range;
        for i in 0..range.count.get() {
            let (Some(source), Some(sink)) = (
                range.source_first.checked_add(i),
                range.sink_first.checked_add(i),
            ) else {
                return;
            };
            let source = ChannelRef {
                endpoint: range.source,
                channel: source,
            };
            let sink = ChannelRef {
                endpoint: range.sink,
                channel: sink,
            };
            match op.kind {
                RouteOpKind::Add => {
                    self.0.insert(sink, source);
                }
                RouteOpKind::Remove => {
                    if self.0.get(&sink) == Some(&source) {
                        self.0.remove(&sink);
                    }
                }
            }
        }
    }

    /// Keeps only the routes for which `keep` returns true.
    pub fn retain(&mut self, mut keep: impl FnMut(&Route) -> bool) {
        self.0.retain(|sink, source| {
            keep(&Route {
                source: *source,
                sink: *sink,
            })
        });
    }

    /// Removes the routes that `policy` refuses, with `hosts` as the active
    /// host of each endpoint: [ROUTE-80]. A route whose sink has no host is
    /// refused by a policy with rules.
    pub fn retain_allowed(&mut self, policy: &RoutePolicy, hosts: &BTreeMap<EndpointId, DeviceId>) {
        if policy.is_open() {
            return;
        }
        self.retain(|route| {
            hosts.get(&route.sink.endpoint).is_some_and(|host| {
                policy.allows(route.source.endpoint, route.sink.endpoint, *host)
            })
        });
    }

    /// Returns the routes in sink channel order.
    pub fn iter(&self) -> impl Iterator<Item = Route> + '_ {
        self.0.iter().map(|(sink, source)| Route {
            source: *source,
            sink: *sink,
        })
    }

    /// Returns the number of routes.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns true when the set has no routes.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl FromIterator<Route> for RouteSet {
    /// Collects routes. A later route to the same sink replaces an earlier
    /// one.
    fn from_iter<I: IntoIterator<Item = Route>>(routes: I) -> Self {
        let mut set = Self::new();
        for route in routes {
            set.insert(route);
        }
        set
    }
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU16;

    use tunnel_types::{EndpointId, RouteRange};

    use super::*;

    const SRC: EndpointId = EndpointId([1; 16]);
    const SNK: EndpointId = EndpointId([2; 16]);

    fn op(kind: RouteOpKind, source_first: u16, sink_first: u16, count: u16) -> RouteOp {
        RouteOp {
            kind,
            range: RouteRange {
                source: SRC,
                source_first,
                sink: SNK,
                sink_first,
                count: NonZeroU16::new(count).unwrap(),
            },
        }
    }

    fn sink(channel: u16) -> ChannelRef {
        ChannelRef {
            endpoint: SNK,
            channel,
        }
    }

    fn source(channel: u16) -> ChannelRef {
        ChannelRef {
            endpoint: SRC,
            channel,
        }
    }

    /// [ROUTE-35] step 2: add replaces, remove deletes only a matching source.
    #[test]
    fn add_replaces_and_remove_needs_the_same_source() {
        let mut set = RouteSet::new();
        set.apply(&op(RouteOpKind::Add, 0, 0, 4));
        assert_eq!(set.len(), 4);
        set.apply(&op(RouteOpKind::Add, 10, 2, 1));
        assert_eq!(set.source_of(&sink(2)), Some(source(10)));

        set.apply(&op(RouteOpKind::Remove, 0, 0, 4));
        assert_eq!(
            set.iter().collect::<alloc::vec::Vec<_>>(),
            [Route {
                source: source(10),
                sink: sink(2),
            }]
        );
    }
}
