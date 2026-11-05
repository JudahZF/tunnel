# 03 A/B redundancy

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026. Part of the [Tunnel v0 specification](README.md). Terms, identifiers and constants are defined in README.md.

A/B redundancy sends each media packet over two independent networks, path A and path B. A receiver keeps the first valid copy that arrives in time. If one path fails, audio and DMX continue on the other with no gap. A/B applies to audio and DMX flows. Video flows are never A/B in v0 (section 8).

A/B is part of the v0 specification and is optional to build. Each device declares whether it supports A/B. Path A always exists. A device without A/B support uses path A only.

Section 9 (protected flows: a main flow and a backup flow from two senders) is **proposed, not in force**. It waits for acceptance of the [protected flows proposal](../plans/2026-11-05-tunnel-protected-flows-proposal.html).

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

## 9. Protected flows (proposed)

> **Proposed, not in force.** This section is part of the protected flows proposal ([plans/2026-11-05-tunnel-protected-flows-proposal.html](../plans/2026-11-05-tunnel-protected-flows-proposal.html)). It waits for acceptance. Every rule here is marked *Proposed*. A draft 0.1 implementation does not implement it.

A/B (sections 1 to 8) merges two copies of the packets of one sender. Protected flows join two senders. A receiver plays a main flow. At the first main slot that is missing at its play time, it cuts to a backup flow from the other sender, and it stays there. The use is redundant Lambda servers: two engines that render the same show. [05-authority-and-routing.md](05-authority-and-routing.md) section 8.8 says how the master builds protected flows and runs the switch command.

### 9.1 Model

- A **protected group** names a main source endpoint and a backup source endpoint. They are audio endpoints with the same channel count, on two different sending devices ([05](05-authority-and-routing.md) ROUTE-85, ROUTE-86). The group ID is 1 to 65535.
- A sink channel with a route from the main endpoint is a **protected sink** of the group. It has a main route, and an implied backup route from the same channel index of the backup endpoint (05 ROUTE-87).
- The master carries the main routes in **main flows** from the main sender, and the backup routes in **backup flows** from the backup sender. Each of these flows carries routes of one group and one role only. Every RX half of a group has `flow-rx` key 10 with the group and the role. Every TX half of a main or backup flow has `flow-tx` key 7 = true. These are the **protected flows**.
- Each protected flow first merges its own path A and path B copies, as section 4 says. A protected flow can be A/B or not, independent of the other flow of its group.
- A receiver keeps two values per group: its **side** (main or backup) and whether the group is **armed**. They are not in the committed table, so a switch is not a commit, and [05](05-authority-and-routing.md) ROUTE-04 does not apply to them.

**[AB-23]** *Proposed.* These definitions apply to one group G on one receiver R. Every RX half of G on R has the same packet time N and declared latency L (05 ROUTE-88, ROUTE-52). So, for each media time t that is a multiple of N, the slots with timestamp t of these halves have one deadline ([02-timing.md](02-timing.md) TIME-43). They form the **group slot** t. Its **main slot** is valid when every main RX half of G on R has accepted a copy for its slot t (AB-09) by that deadline. Its **backup slot** is valid when every backup RX half of G on R has done so. A slot that is not valid is missing.

### 9.2 Capability

[09-device-profiles.md](09-device-profiles.md) section 2.3 says when a device declares protected receive (capabilities key 12) and protected send (key 13).

**[AB-24]** *Proposed.* A device that does not declare key 12 MUST reject a Stage that gives an RX half `flow-rx` key 10. A device that does not declare key 13 MUST reject a Stage that sets `flow-tx` key 7. The error is `CAPABILITY`. A device MUST also reject, with `CAPABILITY`, a protected half whose essence is not audio.

A device of draft 0.1 ignores these unknown keys (README, Conventions). So only the master check (05 ROUTE-86, ROUTE-87) keeps protected flows away from devices that do not declare the capability.

### 9.3 Sender withhold

**[AB-25]** *Proposed.* The app of a device that declares key 13 can mark media times as not rendered: on a host-class device, whole cycles ([09-device-profiles.md](09-device-profiles.md) PROF-38 step 4); on a hardware-class device, a range of samples. For each TX half with `flow-tx` key 7 = true, the device MUST NOT send a packet that holds a sample with a marked media time, on either path. It MUST still send the other packets of that flow, and every packet of its other TX halves. This is an exception to [02-timing.md](02-timing.md) TIME-37 and TIME-39. Receivers count a withheld slot as lost (TIME-47).

So an app that did not render a cycle (a missed deadline, a fault, no loaded show) makes the slot missing at every receiver, and receivers do not play valid silence from it.

### 9.4 Receiver: play, switch and stay

**[AB-26]** *Proposed.* On side main, R MUST present each protected sink of G from its main RX half. On side backup, it MUST present it from its backup RX half. A missing sample on the side that R plays is zero (TIME-48). Sinks that are not protected do not change.

**[AB-27]** *Proposed.* While G is on side main and armed, R MUST check each group slot at its deadline. If the main slot is missing and the backup slot is valid, R MUST present the backup slot and every later group slot from the backup halves: G is now on side backup. R MUST then send ProtectReport for G to the master at once ([04-control-protocol.md](04-control-protocol.md) section 7). If the main slot and the backup slot are both missing, R MUST NOT switch: it presents zeros (TIME-48) and checks the next group slot.

**[AB-28]** *Proposed.* A cut is hard. Every protected sink of G on R changes side at the same media time: the first sample of one group slot. Sample t − 1 comes from the old side and sample t from the new side. R MUST NOT insert zeros, fade or cross-fade at a cut. So when the new side's slot is valid, a cut loses 0 samples. The two sides can carry different audio (for example, two engines whose reverb modulation is not in phase), so a cut can click.

**[AB-29]** *Proposed.* On side backup, R MUST stay on the backup, also when the main is valid again. It MUST return to the main only on a ProtectSwitch with side main (AB-31), which the master sends on an operator command ([05](05-authority-and-routing.md) ROUTE-92).

### 9.5 Arming

Slots that are missing because of a transaction of the master (for example a change of the host cycle size of the main sender, which restarts its audio app) must never cause a switch.

**[AB-30]** *Proposed.* R MUST disarm G at T of each commit that puts or removes a main RX half of G on R. This includes the commit that creates the first halves of G on R, and the put that the master makes when it raises the arm count (05 ROUTE-89). R MUST arm G again at the first of these two events:

1. R has presented a group slot at or after T whose main slot is valid.
2. Media time reaches T + 1 s (T plus the system rate, in samples).

While G is disarmed, AB-27 does not apply: a missing main slot gives zeros, not a switch. When G is armed again, AB-27 applies. So, if no valid main slot came by T + 1 s, R switches at the first group slot after that whose backup slot is valid.

R MUST also disarm every group, and arm it again as above, after these events, with T replaced by the first media time that R presents after the event:

- restore after a power cycle ([05](05-authority-and-routing.md) ROUTE-32). R starts every group on side main;
- a step of its own clock (TIME-36).

A disarm does not change the side. A group on side backup stays there (AB-29).

### 9.6 The switch command at a device

**[AB-31]** *Proposed.* When R accepts a ProtectSwitch for G (05 ROUTE-90), it MUST reply Ack. If the side in the command differs from its side, R MUST cut to that side (AB-28) at the first group slot whose deadline is after it accepts the command. It does not check that the slot is valid. A command with side main also arms G. A command with side backup clears the split-mix alarm (AB-33). A command for a group that has no RX half on R gets Ack and has no effect.

**[AB-32]** *Proposed.* When a device that sends a protected flow of G accepts a ProtectSwitch for G, it MUST reply Ack and give the group and the side to its app. It changes nothing in Tunnel. The app decides what to do, for example a backup engine that now accepts edits.

### 9.7 Split mix and status

**[AB-33]** *Proposed.* When R cuts G to the backup by itself (AB-27, also after an arm at T + 1 s), it MUST start a 1 s timer. If the timer expires before R accepts a ProtectSwitch for G with side backup, R MUST raise the **split-mix** alarm for G. Other receivers of G can still play the main. R stays on side backup. It clears the alarm when it accepts a ProtectSwitch for G. It SHOULD show the alarm to the operator on the device.

**[AB-34]** *Proposed.* In each Status, R MUST report each group that has RX halves on it: the group ID, its side, whether it is armed, and the split-mix alarm (`status` key 7, `protect-state`). The side is the side that R plays, or the side that it must play from its next group slot after an accepted ProtectSwitch.

### 9.8 Known limits (informative)

- The master decides. A receiver that cannot reach the master still cuts by itself (AB-27), but the other receivers stay on the main until the master sends ProtectSwitch. AB-33 shows this case.
- When the main sender and the backup sender both lose their link to the master, the master cannot tell them about a switch. Each app keeps its role. This is a known limit of v0 protected flows.
- Every protected sink of G on one receiver cuts at one sample (AB-28). Two receivers cut at the slot after each one gets the command, so they can cut at different samples.
