//! Status bodies on the device side (05 section 11).

use alloc::vec::Vec;

use tunnel_types::cbor;
use tunnel_types::{FlowId, RxStats, Status};

/// Status sending interval ([ROUTE-61]).
pub const STATUS_INTERVAL: core::time::Duration = core::time::Duration::from_secs(1);

/// Builds Status bodies and remembers where the RX statistics stopped.
///
/// Implements [ROUTE-62] (the fields come from the caller: config version,
/// table version, clock state, offset, links and counters) and [ROUTE-63]
/// (the RX statistics that do not fit in one datagram rotate in flow ID
/// order).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StatusAssembler {
    last: Option<FlowId>,
}

/// Returns the size of a CBOR array head for `items` items.
fn array_head_len(items: usize) -> usize {
    match items {
        0..24 => 1,
        24..256 => 2,
        256..65_536 => 3,
        _ => 5,
    }
}

impl StatusAssembler {
    /// Returns a new assembler.
    pub const fn new() -> Self {
        Self { last: None }
    }

    /// Returns `base` with key 4 set from `stats`, so that the encoded
    /// body is at most `max_len` bytes.
    ///
    /// When every entry fits, key 4 holds all of them in flow ID order.
    /// Otherwise it holds as many as fit, in flow ID order, starting after
    /// the last flow of the previous Status and wrapping ([ROUTE-63]). The
    /// media engine resets the margin of the reported flows (key 4 margin
    /// is the minimum since the flow's last report, [ROUTE-62]).
    pub fn assemble(&mut self, mut base: Status, stats: &[RxStats], max_len: usize) -> Status {
        let mut sorted: Vec<RxStats> = stats.to_vec();
        sorted.sort_unstable_by_key(|s| s.flow);
        base.rx_stats = Vec::new();
        // The empty array is one byte; the head grows with the entries.
        let fixed = cbor::encode(&base).len() - 1;
        let sizes: Vec<usize> = sorted.iter().map(|s| cbor::encode(s).len()).collect();
        let fits = |count: usize, bytes: usize| fixed + array_head_len(count) + bytes <= max_len;

        if fits(sorted.len(), sizes.iter().sum()) {
            self.last = sorted.last().map(|s| s.flow);
            base.rx_stats = sorted;
            return base;
        }
        let start = self
            .last
            .and_then(|last| sorted.iter().position(|s| s.flow > last))
            .unwrap_or(0);
        let order = (start..sorted.len()).chain(0..start);
        let mut bytes = 0;
        for i in order {
            if !fits(base.rx_stats.len() + 1, bytes + sizes[i]) {
                break;
            }
            bytes += sizes[i];
            base.rx_stats.push(sorted[i]);
        }
        if let Some(last) = base.rx_stats.last() {
            self.last = Some(last.flow);
        }
        base
    }
}

#[cfg(test)]
mod tests {
    use tunnel_types::{ClockState, LinkState, TableVersion};

    use super::*;

    fn stats(flow: u32) -> RxStats {
        RxStats {
            flow: FlowId::new(flow).unwrap(),
            received: 1_000,
            late: 0,
            lost: 0,
            duplicate: 0,
            margin_us: Some(40),
            more: None,
        }
    }

    fn base() -> Status {
        Status {
            config_version: 7,
            table_version: TableVersion::default(),
            clock_state: ClockState::Locked,
            offset_ns: -12,
            rx_stats: Vec::new(),
            links: LinkState { a: true, b: None },
            counters: None,
            protection: Vec::new(),
        }
    }

    fn flows(status: &Status) -> Vec<u32> {
        status.rx_stats.iter().map(|s| s.flow.get()).collect()
    }

    /// [ROUTE-63]: entries that do not fit rotate in flow ID order, start
    /// after the last reported flow, and wrap.
    #[test]
    fn rx_stats_rotate() {
        let all: Vec<RxStats> = [5, 1, 4, 2, 3].into_iter().map(stats).collect();
        let one = cbor::encode(&stats(1)).len();
        let empty = cbor::encode(&base()).len();
        let max = empty + 2 * one;

        let mut assembler = StatusAssembler::new();
        let status = assembler.assemble(base(), &all, max);
        assert_eq!(flows(&status), [1, 2]);
        assert!(cbor::encode(&status).len() <= max);
        assert_eq!(flows(&assembler.assemble(base(), &all, max)), [3, 4]);
        assert_eq!(flows(&assembler.assemble(base(), &all, max)), [5, 1]);

        let everything = assembler.assemble(base(), &all, 1_400);
        assert_eq!(flows(&everything), [1, 2, 3, 4, 5]);
    }
}
