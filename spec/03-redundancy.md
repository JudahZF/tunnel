# 03 A/B redundancy

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026. Part of the [Tunnel v0 specification](README.md). Terms, identifiers and constants are defined in README.md.

A/B redundancy sends each media packet over two independent networks, path A and path B. A receiver keeps the first valid copy that arrives in time. If one path fails, audio and DMX continue on the other with no gap. A/B applies to audio and DMX flows. Video flows are never A/B in v0 (section 8).

A/B is part of the v0 specification and is optional to build. Each device declares whether it supports A/B. Path A always exists. A device without A/B support uses path A only.

Related documents:

- [01-wire-format.md](01-wire-format.md): the path bit in the media header and the receiver drop rules.
- [02-timing.md](02-timing.md): deadlines, late and lost packets, and the clock state machine.
- [05-authority-and-routing.md](05-authority-and-routing.md): flow building, staged commit and telemetry.
- [08-network.md](08-network.md): network rules for two independent paths and the latency budget.

## 1. Model

- A path is one network: its own switches, links and IPv4 subnets. Path A and path B share no switch and no link ([08-network.md](08-network.md), section 4).
- An A/B device has one interface on each path, with an IPv4 address on each.
- A flow has one flow ID on both paths. The two copies of a packet differ only in the path bit of the media header and in their IPv4 and UDP headers.
- The receiver merges the copies by (flow ID, media timestamp). The path bit is not part of the merge key.

## 2. Capability gating

**[AB-01]** A device declares A/B support in capabilities key 6 ([cddl/common.cddl](cddl/common.cddl)). A device that declares A/B support MUST have an interface on each path, and MUST register its path B addresses with the master ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)).

**[AB-02]** The master MUST build a flow as an A/B flow only if it is an audio or DMX flow and the sender and every receiver of the flow support A/B. In an A/B flow, the master MUST set `flow-tx` key 5 (send on path B) to true, MUST give every destination a path B address (`destination` key 1), and, for a multicast flow, MUST set `flow-rx` key 8 (path B group) on every receiver. In any other flow it MUST set key 5 to false and MUST NOT set `destination` key 1 or `flow-rx` key 8.

So a receiver without A/B support never shares a flow with path B copies. The master can still give A/B receivers their own A/B flow ([05-authority-and-routing.md](05-authority-and-routing.md), flow building).

**[AB-03]** A device that does not support A/B MUST reject a Stage that sets `flow-tx` key 5 to true, gives a destination a path B address, or gives one of its RX flows a `flow-rx` key 8.

## 3. Sending

**[AB-04]** For each packet of a flow, the sender MUST send one copy on path A to the path A address of each destination. If `flow-tx` key 5 is true, it MUST also send one copy on path B to the path B address of each destination, from its path B interface.

**[AB-05]** The two copies MUST be identical from byte 0 of the media header to the end of the payload, except the path bit: 0 on path A, 1 on path B ([01-wire-format.md](01-wire-format.md), section 2).

**[AB-06]** A sender MUST send the second copy of a packet no later than one packet time after the first copy. A hardware-class sender MUST send both copies within 5 µs of each other.

**[AB-07]** If the link of one path is down, the sender MUST keep sending on the other path. It MUST NOT stop, pause or change the flow because one path is down.

## 4. Receiving and merging

A slot is one packet period of a flow, identified by (flow ID, media timestamp) (README, Terminology). A slot is **accepted** when the receiver accepts a copy for it.

**[AB-08]** A receiver of an A/B flow MUST receive on both interfaces. For a multicast flow it MUST join the path A group on its path A interface and the path B group on its path B interface ([01-wire-format.md](01-wire-format.md), section 5.2). A unicast RX half does not say whether its flow is A/B, so an A/B device MUST receive media on its path B interface at all times, for every RX flow.

**[AB-09]** For every copy that passes steps 1 to 8 of the drop rules ([01-wire-format.md](01-wire-format.md), section 7.2), the receiver MUST do the first of these that applies:

| Order | Condition | Action | Counter |
| ---: | --- | --- | --- |
| 1 | The copy is late ([02-timing.md](02-timing.md), section 9.3). | Drop the copy. | late |
| 2 | The slot is already accepted. | Drop the copy. | duplicate |
| 3 | Otherwise. | Accept the copy. The slot is now accepted. | received |

So the first valid copy that arrives before the deadline wins, whichever path it came on. These are steps 9 and 10 of the drop rules.

**[AB-10]** The merge MUST NOT depend on the path bit or on the interface that a copy arrives on. A receiver MUST treat a single-path flow the same way: a second copy of an accepted slot (for example, a frame that the network duplicated) is a duplicate.

The per-flow counters then mean:

| Counter | Meaning |
| --- | --- |
| received | Slots accepted. One per slot, whichever path won. |
| duplicate | Copies that arrived in time for a slot that was already accepted. With both paths healthy, duplicate is about equal to received. |
| late | Copies that arrived after their deadline, on either path, whether or not the slot was accepted. Late copies on a healthy flow show that one path is too slow to cover a failure of the other. |
| lost | Slots for which no copy arrived at all ([02-timing.md](02-timing.md), section 9.4). |
| minimum arrival margin | Over every copy that passes steps 1 to 8, so it shows the slower path. The slower path must meet the deadline alone if the faster path fails. |

**[AB-11]** A receiver SHOULD also count, per path, the copies that pass steps 1 to 8 of the drop rules, so that the master can see which path is failing (`rx-more` keys 0 and 1 in Status). The path of a copy is the path of the interface that it arrived on, not its path bit. A receiver reports both counts for every RX flow; the path B count of a flow that is not A/B stays 0. A receiver SHOULD count, per device, the datagrams that pass steps 1 to 3 of the drop rules and whose path bit does not match the path of the interface they arrived on (path mismatch, `status` key 6). A non-zero path mismatch count shows that path A and path B are joined somewhere. The receiver still merges these packets normally.

## 5. Skew

Path skew is the difference between the arrival times of the two copies of a packet. It comes from different hop counts, different queueing, and the sender's own skew (AB-06).

**[AB-12]** A receiver MUST NOT apply a skew limit of its own. Every copy that arrives before its deadline is usable.

**[AB-13]** Each path alone must meet the deadline. The system's hardware-class latency SHOULD be at least the latency budget of the slower path, including the sender skew allowed by AB-06. The master checks path B with that skew, and reports the budget when the system latency does not cover it ([08-network.md](08-network.md), section 9). This is the skew limit: the skew that a flow tolerates is L minus the latency of the faster path.

If the paths have the same hop count, the budgets are equal and the skew needs no extra latency. For a host-class flow, sender skew of one packet time is inside the default declared latency.

## 6. Path failure and recovery

| Event | Sender | Receiver | PTP (section 7) | What the master sees |
| --- | --- | --- | --- | --- |
| Path B fails | Keeps sending on A. Path B copies are lost in the network. | Accepts the path A copies. No gap. | Followers whose parent port is A: no change. Followers whose parent port is B: switch to A after T_sync_rx. | duplicate falls to 0 on A/B flows. Path B counts stop. |
| Path A fails | Keeps sending on B. | Accepts the path B copies. No gap. | Followers whose parent port is A: switch to B after T_sync_rx. | As above, for path A. Control and product traffic stop, because they use path A only ([04-control-protocol.md](04-control-protocol.md) CTL-05, [07-product-channel.md](07-product-channel.md) PROD-01). The master marks the devices that it cannot reach lost after 3 s and changes no flows because of it ([05-authority-and-routing.md](05-authority-and-routing.md), section 11). They register again when path A recovers. |
| Path recovers | No change. | Accepts the first copy again, from either path. | No switch back (non-revertive). | duplicate returns to about received. |
| Both paths fail | No change. | Presents zeros (DMX: holds the last data, [02-timing.md](02-timing.md) section 9.5). Counts lost slots. | Holdover ([02-timing.md](02-timing.md), section 10). | Status stops arriving. |

**[AB-14]** A receiver MUST NOT need any command or state change to continue on one path, or to use a path again when it recovers. Merging by slot handles both.

**[AB-15]** A device MUST report the link state of each path in Status (`status` key 5, [05-authority-and-routing.md](05-authority-and-routing.md), telemetry).

## 7. Timing on two paths

**[AB-16]** An A/B device MUST run one PTP clock with two ports: port 1 on path A, port 2 on path B. Both ports use the device ID as clockIdentity. This is an ordinary clock with two ports. It is not a boundary clock: a follower never sends Announce or Sync on either port.

**[AB-17]** In the claiming and master states, an A/B device MUST send Announce, Sync and Follow_Up on both ports, and MUST answer Delay_Req on both ports. Its Tunnel Announce TLV MUST carry two control addresses: path A first, then path B ([02-timing.md](02-timing.md), section 6).

**[AB-18]** A following A/B device MUST use valid Tunnel Announce messages from both ports as BMCA input. The same master seen on both ports is one candidate. T_announce_rx for a master expires only when no valid Announce from it arrives on either port.

**[AB-19]** A following A/B device MUST select one parent port. At selection it MUST choose path A if the selected master is qualified on path A, else path B. It MUST send Delay_Req on both ports, so that it always has a path delay for each. It MUST change to the other port when T_sync_rx expires on the parent port and the other port receives Sync from the same master. It MUST NOT change back while the current parent port works (non-revertive). A change of parent port is not a step: the device slews to the new offset ([02-timing.md](02-timing.md), section 8). It clears the offset filter window (02 section 7.2), but it does not change the clock state: a locked device stays locked, and row 8 of 02 section 7.4 does not apply. A follower that applies [02-timing.md](02-timing.md) TIME-54 stays locked on the Sync estimate only for the time that rule allows.

**[AB-20]** A device enters holdover ([02-timing.md](02-timing.md), section 7.4, row 12) only when neither port receives Sync from the parent.

If the master has only path A, A/B followers take time from path A only, and PTP has no path redundancy. The master SHOULD have both paths in a system that uses A/B flows.

## 8. Essences

**[AB-21]** A/B works for DMX flows unchanged. A DMX sender sends one packet per flow per tick, so (flow ID, media timestamp) names one slot, and sections 2 to 6 apply as written. One reading is needed: in AB-06, "one packet time" is 24 samples for a DMX flow, not one tick, so that the second copy still meets the deadline (AB-13). A late copy of a DMX packet is still counted late (AB-09); [02-timing.md](02-timing.md) section 9.5 says whether its data is presented.

**[AB-22]** A video flow is never an A/B flow in v0. The master MUST set `flow-tx` key 5 to false for every video flow, and MUST NOT give it a path B destination address or a `flow-rx` key 8. A device MUST reject a Stage that breaks this. A video receiver reports a path B count of 0 (AB-11). For a video flow, the path A count (`rx-more` key 0) counts the packets that pass steps 1 to 6 of [01-wire-format.md](01-wire-format.md) WIRE-37. Video redundancy over two paths (SMPTE ST 2022-7) is deferred.
