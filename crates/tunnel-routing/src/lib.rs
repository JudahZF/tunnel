//! Tunnel v0 routing: flow building, the latency budget, the staged commit
//! and the authority state machines of 05-authority-and-routing.md and
//! 08-network.md sections 3 and 6 to 10.
//!
//! The crate is sans-IO. It has no sockets, clocks, threads or random
//! source. Each state machine takes events with the current time ([`Now`])
//! and gives actions. Each machine with a timer has a `next_deadline` query.
//! Message encoding, chunked reads, retries and the duplicate cache are in
//! `tunnel-control`; this crate works on decoded values. The bodies that it
//! takes or gives as they are come from `tunnel_types`: it takes
//! `Grandmaster`, `Stage`, `Registration` and `Status`, and gives
//! `ErrorBody`, `TxnReply` and `ResolveReply`.
//!
//! # Parts
//!
//! - Master planning, pure functions:
//!   - [`RouteSet`] and [`check_routes`]: routes and route checks
//!     ([ROUTE-34], [ROUTE-35]).
//!   - [`build()`]: the flow building algorithm ([ROUTE-36], [ROUTE-37]),
//!     with protected routes ([ROUTE-88]).
//!   - [`AssignedFlow`]: flow halves ([ROUTE-38]).
//!   - [`diff()`]: the diff, flow IDs and multicast groups ([ROUTE-42] to
//!     [ROUTE-45]).
//!   - [`check_limits`]: device limits ([ROUTE-46]).
//!   - [`plan_tables`]: all of the above for the `flow-building` vector set.
//!   - [`pairing::pair`]: pairing and conflict rules of the rebuild
//!     ([ROUTE-25] to [ROUTE-27]).
//!   - [`preflight`]: preflight runs: the test flow plan and checks PF-1 to
//!     PF-8 (08 section 10).
//! - [`budget`]: the latency budget model with egress convergence and the
//!   master check (08 sections 6, 7 and 9).
//! - Device side:
//!   - [`table`]: the stage order, stage validation and table restore
//!     ([ROUTE-47], [ROUTE-52], [ROUTE-30] to [ROUTE-32]).
//!   - [`device::DeviceRouting`]: the device staging state machine with the
//!     swap at T, multicast joins and leaves, and the accepted-epoch rules
//!     ([ROUTE-08] to [ROUTE-10], [ROUTE-13], [ROUTE-51] to [ROUTE-54]).
//!   - [`status::StatusAssembler`]: Status bodies ([ROUTE-62], [ROUTE-63]).
//! - Master side: [`master::Master`]: registry, the client queue (with
//!   adoption and release), rebuild, reconcile, transactions, liveness,
//!   epoch rules, relocation, queries and preflight runs.
//!
//! Requirement IDs in the docs cite the spec.

#![no_std]

extern crate alloc;

pub mod budget;
mod build;
pub mod device;
mod diff;
pub mod master;
pub mod pairing;
pub mod preflight;
mod routes;
pub mod status;
pub mod table;
mod time;

pub use build::{
    AssignedFlow, Delivery, DeviceProfile, FlowKind, PlanError, PlannedFlow, PlannedReceiver,
    Protection, Topology, build, lan, packet_time, subnet,
};
pub use diff::{
    Allocator, Changes, CurrentFlow, FlowDiff, FlowTables, check_limits, diff, plan_tables,
};
pub use routes::{RouteSet, check_routes};
pub use table::DeviceChanges;
pub use time::Now;
