# 05 Authority and routing

This document defines the master role, the epoch, election, handover, master loss, rebuild, flow building for every essence (audio, DMX and video), the route policy, link admission, protected groups (section 8.8, **proposed, not in force**), the staged commit, endpoint relocation, persistence, Status telemetry and client requests. Message layouts are in [04-control-protocol.md](04-control-protocol.md) and [cddl/control.cddl](cddl/control.cddl). PTP details (BMCA, Announce, the Tunnel TLV, listen before claim, lock, and the clock state machine that decides when a device takes the master role) are in [02-timing.md](02-timing.md). Terms are as defined in [README.md](README.md).

## 1. Roles

| Role | Does | Does not |
| --- | --- | --- |
| Master | Is PTP grandmaster. Holds the registry and the full routing table. Builds flows, assigns flow IDs and multicast groups, sets latencies. Runs transactions. Adopts and releases devices. Names the backup. | Carry media or product messages. |
| Backup master | Follows the master's PTP. Takes over on master loss. | Accept master requests while the master is alive. |
| Device | Hosts endpoints. Stores its table. Obeys master commands of the current epoch. Sends Status. | Change its flows by itself. |
| Client | Sends requests to the master. Reads state and telemetry. | Send master commands to devices. |

**[ROUTE-01]** A system MUST have at most one master when its network is connected. The master MUST hold all three parts of the role: PTP grandmaster, routing owner and registry.

**[ROUTE-02]** Only a device whose capabilities declare master-capable (`capabilities` key 1) MAY become master or backup master.

**[ROUTE-03]** The master MUST process client requests that change state (RouteRequest, SetActive, SetRoles, SetSystemConfig, SetRoutePolicy, AdoptRequest, ReleaseRequest, RunPreflight) one at a time, in arrival order. It MUST queue at least 16 such requests. When the queue is full, it MUST reply `BUSY`.

> **Proposed amendment (protected flows, not in force).** SetProtection is a request that changes state, so it is in this queue. ProtectReport and ProtectSelect are not: the master processes them at once, also while a transaction is in progress (ROUTE-90, ROUTE-92).

**[ROUTE-04]** A device MUST change its committed table only by a Commit from the current master (section 9), by Release ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)), or by restore after a power cycle (section 7). Exception: the clock state machine also changes priority1 in the clock role ([02-timing.md](02-timing.md) TIME-18). This does not change the table version.

## 2. Clock roles

The PTP priority fields encode the role. BMCA ([02-timing.md](02-timing.md)) then elects the master.

| Device | priority1 | clockClass | clockAccuracy | priority2 |
| --- | --- | --- | --- | --- |
| Master | 1 | 248 | 0x22 hardware class, 0x27 host class | Stored value |
| Backup master | 2 | 248 | as above | Stored value |
| Other master-capable device | 128 | 248 | as above | Stored value |
| Not master-capable | 255 | 255 (slave-only) | 0xFE | Stored value (never announced) |

**[ROUTE-05]** A device MUST announce the priority1 of its role, and its stored priority2 (default 128). The master sets priority1 and priority2 on other devices only with a transaction change `[5, clock-role]` (section 9).

**[ROUTE-06]** A device that is not master-capable MUST use priority1 = 255. The master MUST reject a request that makes it master or backup with `CAPABILITY`.

**[ROUTE-07]** At most one device MUST have priority1 = 2. The master MUST set the old backup to priority1 = 128 in the same transaction that names a new one.

With no master and no backup, BMCA prefers hardware class (lower clockAccuracy), then lower priority2, then lower device ID.

## 3. Epoch

`E` is the master's current epoch (E_m in [02-timing.md](02-timing.md)). `E_s` is the stored epoch of 02: the highest epoch that the device saw in a valid Tunnel Announce or used as master (TIME-24).

**[ROUTE-08]** Each device MUST store its accepted epoch, `E_acc`, in persistent memory: the highest epoch of a master that it accepted (ROUTE-09) or that it used as master. It starts at 0 after adoption. `E_acc ≤ E_s` always, because a device accepts only a master whose Announce it validated.

**[ROUTE-09]** A device MUST track the current grandmaster G, as BMCA selects it over valid Tunnel Announce messages of its system ([02-timing.md](02-timing.md)). Let `e` be the epoch in G's last valid Announce.

| Condition | Device action |
| --- | --- |
| No G: for example, the device is listening, claiming or master, or its parent's Announce records expired. | Accept no master. |
| G is claiming (established = 0). | Follow G's time (02). Accept no master. |
| G is established and `e > E_acc`. | Set `E_acc = e`. Write it to persistent memory before it responds to any master command with epoch `e`. Accept G as master. |
| G is established and `e = E_acc`. | Accept G as master. |
| G is established and `e < E_acc`. | Follow G's time (02). Do not accept G as master: reply `STALE_EPOCH` to its commands (CTL-29). Send Register to G (DISC-14, DISC-29). The envelope epoch carries `E_acc` (CTL-10), so G moves to a higher epoch (ROUTE-12), and the device then accepts it. |

The last case happens only when the device selected G while it had no parent (02 TIME-22, check 8): for example after a restart, or after its master was lost while a master with a lower epoch remained.

**[ROUTE-10]** When the accepted master or its epoch changes, a device MUST discard any staged transaction (section 9.2) and leave multicast groups joined only for staged RX halves. If it now accepts a master, it MUST send Register to it ([06-discovery-and-adoption.md](06-discovery-and-adoption.md), "Registration").

**[ROUTE-11]** The clock state machine chooses the epoch when a device takes the master role: 1 at system creation (02 section 7.4, row 2), else `E_s + 1` (row 15, never above 2^32 − 1, 02 TIME-52). The device MUST store the epoch as `E_s` and as `E_acc` before it sends the first Announce with established = 1.

**[ROUTE-12]** While master, a device MUST react to epochs from other sources as follows:

| Source | Condition | Action |
| --- | --- | --- |
| Envelope epoch of a Register or Status, or Error `STALE_EPOCH` key 4, from a device | `e > E` | Set `E = max(e, E_s) + 1`. Store it as `E_s` and `E_acc`. Restart the rebuild (section 6). |
| Valid Tunnel Announce from another device | As [02-timing.md](02-timing.md) section 7.4, rows 16 to 19 | Step down (section 4) when BMCA selects it (row 16), or when it is established with a higher epoch (row 17). Move to `E_s + 1`, store it, and restart the rebuild when it is established with the same epoch and BMCA still recommends its own clock (row 18), or when it is claiming with a higher epoch (row 19). |

An Announce with `e < E` is ignored (02 TIME-22, check 8). A master never takes an epoch above 2^32 − 1 (02 TIME-52): when `max(e, E_s) + 1` would be above it, the master does not raise its epoch.

When the master moves to a new epoch, it MUST stop a transaction in STAGING with no Commit, and reply `BUSY` to its client. Devices discard the staged changes when they accept the new epoch (ROUTE-10). It MUST drop its pending Stage, Commit and Cancel requests of the old epoch: transaction IDs restart at 1 (ROUTE-13), so a late answer to an old request could carry a reused transaction ID. A transaction for which it sent a Commit is committed (ROUTE-50): devices in COMMIT_WAIT still swap at T, and the rebuild reads every table, so it sees the devices that did and did not swap.

**[ROUTE-13]** The master MUST allocate transaction IDs from 1 in each epoch, and increase them by 1 for each transaction. A device MUST reply `STALE_TXN` to a Stage whose transaction ID is not higher than the last one it staged in this epoch (the last transaction whose first chunk, offset 0, it accepted), or, when the epoch of its committed table version equals this epoch, not higher than the transaction of that version. The committed table version is persistent (ROUTE-30), so the rule holds after a restart.

## 4. Election

**[ROUTE-14]** The clock state machine of [02-timing.md](02-timing.md) section 7.4 decides when a device takes and gives up the master role. "Start authority" (02 rows 2 and 15) means ROUTE-15. "Stop authority" (02 rows 16 and 17) means ROUTE-16. A device has authority only in the master state. In the claiming state it sends Announce but no control commands (02 TIME-27).

**[ROUTE-15]** To start authority, a device MUST do these steps in order:

1. Store its epoch (ROUTE-11).
2. Set its mDNS TXT key `m=1` ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)).
3. Start a rebuild (section 6).

**[ROUTE-16]** To stop authority, a device MUST stop the master role at once: abort any rebuild and any transaction in progress (it sends no Commit after this point), set TXT `m=0`, and act as a device (ROUTE-09, ROUTE-10). The clock state machine sets priority1 (02).

When several master-capable devices claim at once, BMCA leaves one claimer, and the others follow it (02 row 14). Only the claimer that completes T_settle takes a new epoch (02 row 15).

## 5. Backup, handover and master loss

### 5.1 Name the backup

A client sends SetRoles with key 1.

**[ROUTE-17]** The master MUST check that the named device is registered (else `UNKNOWN_DEVICE`), is not the master itself and is online (else `BAD_STATE`), and is master-capable (else `CAPABILITY`). It MUST then run one transaction with these clock-role changes: the new backup `[2, p2]`, the old backup (if any) `[128, p2]`. A null value clears the backup: the old backup gets `[128, p2]`.

### 5.2 Handover

A client sends SetRoles with key 0 = target device.

**[ROUTE-18]** The master MUST check that the target is registered (else `UNKNOWN_DEVICE`), is master-capable (else `CAPABILITY`), is not the master itself, is online, and that its last Status reports clock state `locked` ([02-timing.md](02-timing.md) section 7.1) (else `BAD_STATE`).

**[ROUTE-19]** The master MUST run one transaction with these clock-role changes:

| Device | New clock role |
| --- | --- |
| Target | `[1, p2]` |
| Old master (local change) | `[2, p2]`: it becomes the backup |
| Old backup, if any and not the target | `[128, p2]` |

At T, the target's own data set is the best, because priority1 = 1 beats the old master's 2. The target claims (02 row 13), the old master follows it (02 row 16), and after T_settle the target enters the master state with epoch `E_s + 1` (02 row 15) and starts authority (ROUTE-15). The timescale is continuous because the target was locked. Audio has no dropout.

**[ROUTE-72]** One SetRoles request is one transaction. The master MUST apply its keys in this order: key 2 (priority2 per device; `UNKNOWN_DEVICE` for a device that is not registered), then key 1 (ROUTE-17), then key 0 (ROUTE-18, ROUTE-19). A handover makes the old master the backup, so key 0 replaces a backup that key 1 names in the same request: that device gets `[128, p2]`, as the old backup of ROUTE-19.

**[ROUTE-20]** After it commits a handover, the old master MUST NOT start a new transaction. It MUST reply TxnReply to the SetRoles client, then reply `NOT_MASTER` (key 3 = target's control address) to every master request.

**[ROUTE-74]** A committed handover can fail to happen: every Commit to the target is lost, or the target restarts or loses its link before T. If the Commit to the target fails, or the old master still has authority T_settle + 2 × T_announce_rx (2.5 s) after T, the old master MUST take its role back. It runs one transaction that sets its own priority1 to 1 and the target's priority1 back to 128. If the target cannot be reached, it runs the transaction without the target. It then accepts master requests again.

### 5.3 Master loss with a backup

The backup is a locked follower with priority1 = 2. When the master's Announce messages stop for T_announce_rx (750 ms, 02), the backup claims and wins BMCA. After T_settle (1000 ms) it enters the master state, starts authority (ROUTE-15) and rebuilds. Followers ride holdover through the gap, so audio has no dropout. Flows to and from the lost master stop. The rebuild keeps their halves pending and removes them later (ROUTE-23).

**[ROUTE-21]** After it becomes master, the old backup has priority1 = 1. The system then has no backup until a client names one.

### 5.4 Master loss with no backup

Every master-capable follower has priority1 = 128. After T_announce_rx they claim. BMCA selects the best by clockAccuracy (hardware class first), then priority2, then device ID, and the others follow it. After T_settle the winner enters the master state, starts authority (ROUTE-15) and rebuilds. A short dropout is allowed, under 1 s (README, Constants).

### 5.5 Split and rejoin

While a network is split, each part can elect a master with its own epoch. When the parts rejoin:

1. The master with the higher epoch survives. The other steps down, whatever BMCA says (02 row 17). With equal epochs, the BMCA winner survives (02 row 16 for the other) and moves to a new epoch (02 row 18).
2. Devices of the other part follow the survivor and accept its epoch, because it is at least their `E_acc`. A device whose `E_acc` is higher registers, and the survivor moves above it (ROUTE-09, ROUTE-12).
3. The survivor reads the table of each device that joins it, and treats it as the truth for that device (ROUTE-28, section 6).

## 6. Rebuild

A rebuild makes the master's full table from the devices' committed tables. The master does not copy a table from the old master or the backup.

**[ROUTE-22]** A rebuild MUST run these steps:

1. **Collect.** For a rebuild window of 2 s, accept Register from devices. For each registered device, read its endpoint list (ReadEndpoints) and its table (ReadTable). Reads to different devices MAY run in parallel.
2. **Pair.** Pair flow halves (ROUTE-25). A half whose other side would be on a device that has not registered is pending (ROUTE-23). Other halves that do not pair are orphans.
3. **Resolve conflicts** (rules below).
4. **Derive routes.** For each paired RX half `r` on device D, with TX half `t`: for each `[pos, sink]` in `r.map`, add route `t.channels[pos] → sink`. Then remove each route that the kept route policy refuses (ROUTE-26, ROUTE-79).
5. **Build.** Run flow building (section 8) on the route set. The paired, kept flows are the current flows for the diff.
6. **Commit.** Run one transaction with the diff, plus every orphan removal and every clock-role, system-config and route-policy correction. Pending halves and pending destinations stay unchanged (ROUTE-23). If the diff is empty, do not run a transaction.

> **Proposed amendment (protected flows, not in force).** Step 4: the master MUST NOT derive routes from an RX half with `flow-rx` key 10 role backup. A backup route follows from its main route and the groups (ROUTE-87). It derives routes from main RX halves as from normal RX halves.

**[ROUTE-23]** The master MUST keep pending halves and pending destinations (ROUTE-25), and MUST treat their flow IDs and multicast groups as in use. When the device on the other side registers, the reconcile (ROUTE-28) pairs them, and their routes return. A put of a TX half that has pending destinations MUST keep them, after the planned destinations, in their old order. The master MUST remove the pending halves and pending destinations that remain 60 s after the rebuild window ends, in one transaction: a remove for a pending half, and a TX put without them for a TX half with pending destinations. In the same way, 60 s after a reconcile that makes a half or a destination pending (ROUTE-28 step 1), the master MUST remove those that are still pending. When a client request routes a sink channel that the map of a pending RX half uses, the master MUST remove that sink's entries from the pending half in the same transaction (a put with the same generation).

So a device that boots more slowly than the master keeps its flows.

**[ROUTE-24]** During the rebuild window and until the rebuild transaction ends, the master MUST reply `BUSY` to requests that change state (ROUTE-03). It MUST answer Query, Status, Register and ResolveEndpoint.

> **Proposed amendment (protected flows, not in force).** The master MUST also answer ProtectReport and ProtectSelect during the rebuild, for each group in a table that it has read. For any other group it replies `BUSY`.

**[ROUTE-25]** Pairing rule. An RX half `r` on device D pairs with the TX half `t` on device S when all of these are true:

- `S = r.sender` (`flow-rx` key 6), and S is registered.
- `t.flow-id = r.flow-id`, `t.generation = r.generation`, `t.essence = r.essence` (`flow-tx` key 6, `flow-rx` key 9; absent means audio), `t.flow-period = r.flow-period`, and `len(t.channels) = r.channel-count`.
- Either `t` has a unicast destination equal to D's path A socket address for the flow's essence E, `[D.A address, port(D, E)]` (section 8.2), or `t`'s destination is the multicast group `r` joins on path A.

A TX unicast destination that no RX half pairs with is an orphan destination. A TX half with no paired RX half is an orphan. Exceptions (ROUTE-23): an RX half whose sender S has not registered is pending. A unicast destination whose address is not the path A socket address of a registered device for the flow's essence is pending, not orphan, also in a TX half that pairs with other RX halves. A TX half with no paired RX half is pending when it has a pending destination, or when it is multicast.

**[ROUTE-26]** Conflict rules. The master MUST apply them in this order:

| Conflict | Keep | Others |
| --- | --- | --- |
| Two TX halves with the same flow ID on different senders | The one whose sender has the lowest device ID | Treat as orphans, with their RX halves. |
| Two kept multicast flows, or pending multicast TX halves, with the same group address | The one with the lowest (sender device ID, flow ID) | Treat as orphans. |
| An endpoint active on more than one device | The device with the lowest device ID | Set standby (`[4, endpoint, false]`). Treat flow halves that reference the endpoint on those devices as orphans. |
| Two devices with priority1 = 2 | The one with the lowest device ID | Set `[128, p2]`. |
| A device other than the master with priority1 = 1 | none | Set `[128, p2]`. |
| System configs or route policies that differ | The system config and the route policy of one table: the table with the highest table version `(epoch, txn)`. With equal versions, the table of the lowest device ID. | Write the kept config to every device whose config differs (`[6, system-config]`), and the kept policy to every device whose policy differs (`[7, route-policy / null]`). |

> **Proposed amendment (protected flows, not in force).** Add a row after the last row: protected group lists (`device-table` key 7) that differ. Keep the list of the same table as the system config and the route policy. Write it to every device whose list differs (`[8, list]`).

Byte strings compare as unsigned big-endian numbers. Orphan halves are removed in the rebuild transaction. Routes that orphans carried are lost; the flow builder makes new flows only from routes derived in step 4. Pending halves are not orphans.

**[ROUTE-27]** After a rebuild, the master MUST set its next flow ID to one more than the highest flow ID in any table it read (skip 0). It MUST treat the multicast groups of kept flows and pending halves as allocated.

**[ROUTE-28]** Per-device reconcile. The master MUST reconcile a device when it registers after the rebuild window, when the table version in its Register or Status differs from the master's record (ROUTE-66), or when the master marked it unsynced (ROUTE-48). The master reads the device's endpoints and table, then:

1. If the master has no copy of the device's table, or the version of the table it read is higher than the master's record (compare epoch, then txn), the device's table is the truth. The master replaces its copy and runs steps 2 to 6 of ROUTE-22 over all copies. Pending halves on other devices then pair.
2. Otherwise the master's copy is the truth: the device missed or lost a commit. The master runs one transaction that makes the device's flow halves, active endpoints, system config and route policy equal to its copy. It takes the device's clock role from the table it read. If they are already equal, it only records the device's table version.

The master MUST NOT run a reconcile while a transaction is in progress; it runs it after. After a reconcile, the master MUST raise its next flow ID above the highest flow ID in the table it read, if it is not above it already (ROUTE-27).

**[ROUTE-29]** When a device is lost (section 11), the master MUST keep its table copy and its routes. It MUST NOT change flows because a device is lost. Client requests MAY change flows that involve a lost device (ROUTE-48). A new master cannot read a lost device: its rebuild keeps the halves that refer to it pending, and removes them if the device does not register in time (ROUTE-23).

## 7. Persistence and restore

**[ROUTE-30]** A device MUST store these items in persistent memory:

| Item | Written when |
| --- | --- |
| System ID, system key, sample rate, PTP domainNumber | Adoption or system creation. Wiped by Release. |
| `E_acc` | Before the first response to a master command of a new epoch (ROUTE-09), and when it takes the master role (ROUTE-11). |
| `E_s` ([02-timing.md](02-timing.md)) | When it increases (TIME-24), and when it takes the master role. |
| Clock role (priority1, priority2) | Commit, and each change by the clock state machine (02 TIME-18). At boot, a stored priority1 of 1 becomes 128 (02 TIME-19). |
| Committed table (`device-table`), with the system config and the route policy | Within 1 s after each Commit is applied. |
| Last master control address | When it accepts a master. |
| Configured master addresses | By the operator ([06-discovery-and-adoption.md](06-discovery-and-adoption.md)). |
| Device ID, if generated | Once. |

> **Proposed amendment (protected flows, not in force).** The committed table row also holds the protected groups (`device-table` key 7). The side, arm state and split-mix alarm of a group are not stored ([09](09-device-profiles.md) PROF-21).

**[ROUTE-31]** A device MUST write the table so that a power cut leaves either the old table or the new one, not a mix.

**[ROUTE-73]** A device MUST encode its `device-table` with the TX halves (key 1) and the RX halves (key 2) in ascending flow ID order, and the active endpoints (key 3) in ascending endpoint ID order (bytes, unsigned). So one table has one encoding: a chunked read (CTL-44) and the flow-building vectors depend on it.

**[ROUTE-32]** After a power cycle, an adopted device MUST:

1. Load the stored items.
2. Restore its committed table into its media engine. It sends and receives these flows as soon as its clock is valid ([02-timing.md](02-timing.md), TIME-37).
3. Enter the listening state ([02-timing.md](02-timing.md) section 7.4, row 4).
4. Accept a master (ROUTE-09) and send Register with its table version.

The master then reconciles the device if its table version differs from the master's record (ROUTE-28).

**[ROUTE-33]** The master MUST record each device's table version as `(E, txn)` of the last transaction that the device acknowledged with CommitAck.

## 8. Routes and flow building

### 8.1 Routes

**[ROUTE-34]** A route connects one source channel to one sink channel of the same essence: a mono audio signal, a DMX universe or a video stream. A sink channel MUST have at most one route. A source channel MAY have many routes. Tunnel never converts between essences or between video formats.

> **Proposed amendment (protected flows, not in force).** Exception: a protected sink has a main route and an implied backup route (ROUTE-87).

**[ROUTE-35]** The master MUST process RouteRequest as follows:

1. Check every route-op. Both endpoints MUST have an active host that still declares them (`UNKNOWN_ENDPOINT`, ROUTE-56, ROUTE-57). The source MUST be a source endpoint and the sink a sink endpoint, and `first + count` MUST NOT exceed either channel count (`BAD_REFERENCE`). Both endpoints MUST have the same essence (`endpoint-decl` key 5, absent means audio) (`BAD_REFERENCE`). For video, each source stream `source-first + i` and its sink stream `sink-first + i` MUST have equal `video-format` values (`endpoint-decl` key 6; equal as [cddl/common.cddl](cddl/common.cddl) says) (`BAD_REFERENCE`). The active host of each endpoint MUST list the essence in capabilities key 8 (absent means audio only) (`CAPABILITY`, key 2 = that device). For video, the frame period of the format plus 2 ms MUST NOT exceed the video latency (`system-config` key 10), because a sender spreads the packets of a frame over one frame period ([02-timing.md](02-timing.md) TIME-63) (`LIMIT`). The route policy MUST allow each add op (`DENIED`, ROUTE-79). On any error, reply with it and change nothing.
2. Copy the route set. Apply the ops in list order. For `i` in `0 .. count - 1`:
   - add: set the route to sink channel `sink-first + i` to source channel `source-first + i`. This replaces any route to that sink.
   - remove: delete the route to sink channel `sink-first + i` if its source is `source-first + i`. Otherwise do nothing.
3. Build flows from the new route set (8.2) and diff them with the current flows (8.5).
4. If the diff is empty, reply TxnReply `{0: 0, 1: 0}`. Otherwise run a transaction (section 9) and reply as in section 9.1.

A RouteRequest is one transaction. A client that needs an atomic change MUST put it in one RouteRequest.

### 8.2 Flow building

Flow building is deterministic: the same routes and registry give the same flows on every master.

Definitions:

- `host(e)`: the active host device of endpoint `e`.
- `class(d)`: the latency class in device `d`'s capabilities.
- `slowest(a, b)`: `host` if either is `host`, else `hardware`.
- `master`: the device that is master.
- `ab(d)`: `d` supports A/B (capabilities key 6) and registered a path B interface.
- `essence(e)`: the essence of endpoint `e` (`endpoint-decl` key 5; absent means audio).
- `subnet(s, r)`: true when the path A interfaces of `s` and `r` have the same prefix length and the same network address.
- `port(d, E)`: device `d`'s video port (`device-addresses` key 5) when `E` is video, else its media port (key 3).
- `lan(s, r, E)`: true when `subnet(s, r)`, `port(r, E)` equals `port(s, E)`, and, if both have path B, their path B interfaces have the same prefix length and the same network address.
- `tick(cfg)`: the system's DMX tick: 2208 samples at 96 kHz, 1104 at 48 kHz (README, Constants).
- Channel order: compare `channel-ref` by endpoint ID (bytes, unsigned), then channel index. Device order: device ID (bytes, unsigned). Class order: `hardware` before `host`. `false` before `true`. Essence order: audio, DMX, video (the `essence` values). Channel lists compare element by element, and a shorter list that is a prefix sorts first.

**[ROUTE-36]** The master MUST build flows with this algorithm, or one that gives the same result:

```
build(routes, registry, cfg):
    need = {}                                   # (S, C, AB, E) -> { R -> sorted set of channel-ref }
    for (src -> snk) in routes:
        S  = host(src.endpoint)
        R  = host(snk.endpoint)
        E  = essence(src.endpoint)              # equal to essence(snk.endpoint), ROUTE-35
        C  = host if class(master) = host or not subnet(S, R)
             else slowest(class(S), class(R))
        AB = ab(S) and ab(R) and E != video     # video is never A/B
        need[(S, C, AB, E)][R].insert(src)

    planned = []
    for (S, C, AB, E) in sorted(need.keys):
        groups = group receivers R of need[(S, C, AB, E)] by identical channel set X
        for (X, Rs) in groups sorted by X:      # Rs sorted by device ID
            if E = audio:
                N = packet_time(C, {S} + Rs, cfg)   # error CAPABILITY, key 2 = S
                L = cfg.latency[C]
                M = floor(1456 / (3 * N))        # frame rule limit
            if E = dmx:
                N = tick(cfg)
                L = cfg.latency[host]            # every DMX flow, whatever C (ROUTE-40)
                M = 2                            # floor(1456 / 512) universes
            if E = video:
                N = 0                            # the stream format sets the timing
                L = cfg.latency_video            # system-config key 10
                M = 1                            # one stream per flow
            mc = [R in Rs where lan(S, R, E)]
            uc = [R in Rs where not lan(S, R, E)]
            if len(mc) >= 2:
                for slice in split(X, M):
                    planned.add(multicast, S, slice, mc, N, C, AB, L, E)
            else:
                uc = sorted(uc + mc)
            for batch in split(uc, caps(S).max_unicast_destinations):
                for slice in split(X, M):
                    planned.add(unicast, S, slice, batch, N, C, AB, L, E)
    return planned                               # in the order added
```

`split(list, k)` returns consecutive slices of at most `k` items, in order. If `uc` is not empty and `caps(S).max_unicast_destinations` is 0, the build fails with `CAPABILITY`, key 2 = S. A receiver whose sink channels draw from the same source channel twice gets one flow position with two map entries.

For a route set with audio routes only, `E` is audio in every key, so the keys sort by `(S, C, AB)` alone. `N` is the flow period (`flow-period` in [cddl/common.cddl](cddl/common.cddl)): the packet time, the DMX tick or 0.

A route whose source and sink are hosted by the same device gives a unicast flow from the device to itself. The master treats it like any other flow.

The class rule makes every flow host class under a host-class master ([02-timing.md](02-timing.md) TIME-33), and between devices in different subnets ([08-network.md](08-network.md) NET-02). A change of master is followed by a rebuild, so a new master of another class classes every flow again.

**[ROUTE-37]** Audio flows only. `packet_time(C, D, cfg)` MUST return the first packet time `N` in the preference list for `C` such that every device in `D` lists `N` in capabilities key 3 and `2 × N ≤ cfg.latency[C]`:

| Class | Preference list |
| --- | --- |
| hardware | 3, 6, 12, 24 |
| host | 12, 24, 6, 3 |

> **Proposed amendment (protected flows, not in force).** For the flows of a protected group, the packet time is `Ng` over both senders and every receiver of the group (ROUTE-88).

### 8.3 Flow halves

**[ROUTE-38]** For each planned flow, the master MUST make one TX half on S and one RX half on each receiver R:

| Field | TX half (`flow-tx`) | RX half (`flow-rx`) |
| --- | --- | --- |
| Flow ID, generation | Section 8.5. | Same as TX. |
| Flow period | key 2 = N | key 2 = N |
| Essence | key 6 = E. Omitted for audio. | key 9 = E. Omitted for audio. |
| Channels | key 3 = the slice, in order | key 3 = length of the slice |
| Map | | key 4 = `[pos, sink]` for each route from `slice[pos]` to a sink on R, sorted by pos, then sink |
| Destinations | Unicast: one `destination` per receiver in the batch, in device order: path A `[R.A address, port(R, E)]`, and path B `[R.B address, port(R, E)]` if AB. Multicast: one `destination`: `[group, port(S, E)]` on path A, and the same on path B if AB. | |
| Path B | key 5 = AB (false for video) | key 8 = group, multicast and AB only |
| Latency | | key 5 = L |
| Sender | | key 6 = S |
| Group | | key 7 = group, multicast only |

An audio half has no essence key, so it has one encoding ([cddl/common.cddl](cddl/common.cddl): absent means audio).

> **Proposed amendment (protected flows, not in force).** Protected flows also get `flow-tx` key 7 and `flow-rx` key 10 (ROUTE-88).

**[ROUTE-39]** A multicast flow MUST use the same group address on path A and path B.

### 8.4 Latency

**[ROUTE-40]** The declared latency of an audio flow MUST be the system's latency for the flow's class: `system-config` key 0 (hardware) or key 1 (host). The declared latency of a DMX flow MUST be the host-class latency, `system-config` key 1, whatever its class. The declared latency of a video flow MUST be `system-config` key 10, whatever its class. The class of a DMX or video flow still follows ROUTE-36 and is reported in Query flows. At system creation, the master MUST set keys 0 and 1 to the README defaults for the system rate: hardware 16 samples at 96 kHz or 8 at 48 kHz; host 144 samples at 96 kHz or 72 at 48 kHz. Key 10 is absent at system creation, which means the README default: 3200 samples at 96 kHz or 1600 at 48 kHz (33.3 ms).

All audio flows of one class share one latency, so all receivers of that class stay in phase across senders. All DMX flows share key 1. One tick is a burst of DMX packets, which can arrive later than the hardware-class latency allows. A DMX512 packet takes about 22.7 ms on the cable, so the host-class latency (default 1.5 ms) costs nothing. All video flows share key 10, so all receivers of a stream present each frame at the same time.

**[ROUTE-84]** An endpoint MAY declare an added latency (`endpoint-decl` key 7, in microseconds): processing time that it adds outside Tunnel, for example video encode or decode. The master MUST NOT use it to set or change a declared latency. It MUST report it to clients unchanged in Query kind endpoints (`endpoint-record` key 0). Clients use it for lip sync: a client adds the added latencies of the endpoints on a signal path to the declared latencies of its flows, and compares the audio path with the video path. It removes the difference outside Tunnel, for example with a delay in the audio sink. Tunnel does not apply this delay.

**[ROUTE-41]** The master MUST change latencies only through SetSystemConfig. It MAY show clients a suggested latency from arrival margins (section 11). It checks hardware-class flows against the latency budget, and reports when the system latency does not cover them ([08-network.md](08-network.md) NET-21, NET-22).

### 8.5 Diff, IDs and groups

The current flows are the master's paired flows (section 6), each with its TX half and RX halves.

**[ROUTE-42]** The master MUST match planned flows to current flows in two passes. It takes planned flows in build order. Each current flow matches at most one planned flow.

| Pass | A current flow F matches planned flow P when | Result |
| --- | --- | --- |
| 1 | Same sender, kind (unicast or multicast), AB, essence, flow period and channel list. If several match, take the one with the most receivers in common with P, then the lowest flow ID. | P keeps F's flow ID, generation and group. |
| 2 | Same sender, kind, AB, essence and flow period, and the same receiver set. Lowest flow ID first. | P keeps F's flow ID and group. Generation = F's + 1 (mod 2^16). |

For video, both passes also need the same `video-format` for the source stream of F and of P. So a flow ID keeps one format for its life ([01-wire-format.md](01-wire-format.md)).

> **Proposed amendment (protected flows, not in force).** Both passes also need the same P (ROUTE-88): the same group and role, or `none` for both.

A planned flow with no match is new: new flow ID, generation 0, and a new group if multicast. A current flow with no match is removed.

**[ROUTE-43]** The diff MUST hold these changes:

| Case | Changes |
| --- | --- |
| New flow | Put TX on S. Put RX on each receiver. |
| Removed flow | Remove TX on S. Remove RX on each receiver. |
| Matched flow | Put TX if the channel list, destinations or AB flag changed. The TX half keeps its pending destinations (ROUTE-23). Put RX on each receiver whose RX half is missing or differs. Remove RX on each old receiver that is not in P. |

**[ROUTE-44]** The master MUST allocate a new flow ID as the next value of its counter. It MUST skip 0 and IDs in use, and wrap from 2^32 − 1 to 1.

**[ROUTE-45]** The master MUST allocate a new multicast group as the lowest address in the configured range (`system-config` key 2) that no current or planned flow and no pending half uses, and whose low 23 bits differ from those of every group in use (WIRE-18). It MUST NOT use the first or the last address of the range. If no address is free, it MUST reply `LIMIT`.

**[ROUTE-46]** After the diff, the master MUST check each affected device: TX halves ≤ capabilities key 4, RX halves ≤ key 5. Halves of every essence count. If a check fails, it MUST reply `LIMIT` with that device in key 2, and change nothing.

### 8.6 Route policy

The route policy is optional admission control for routes. It says which sinks may receive each source endpoint. A system manager (for example Qubit System Manager) writes it as a client with SetRoutePolicy (ROUTE-82). The master checks routes against it. Tunnel defines the check. The system manager decides the content.

The route policy is not security. Every holder of the system key has full trust ([06-discovery-and-adoption.md](06-discovery-and-adoption.md) section 10, note 2). A device can join any multicast group of the system, and a holder of the key can send any client request or forge a master command. The policy stops routes that an honest client asks for and the system manager did not allow. Enforcement that resists attack needs a key for each device. That is out of scope for v0.

**[ROUTE-75]** A system has no route policy or one route policy (`route-policy` in [cddl/control.cddl](cddl/control.cddl)). With no route policy, the master MUST allow every route. This is the v0 behaviour, so a system that never sets a policy works as before. With a route policy, the master MUST allow only the routes that the policy allows (ROUTE-76).

**[ROUTE-76]** A route policy is a list of rules. Each rule has a source endpoint ID (`policy-rule` key 0) and grants: sink endpoint IDs (key 1), device IDs (key 2), or both. A route from source channel `src` to sink channel `snk` is allowed when the policy has a rule for `src.endpoint`, and that rule grants `snk.endpoint` (key 1) or `host(snk.endpoint)` (key 2). The policy refuses every other route. So the default is deny: a source with no rule has no allowed sink, and an empty list refuses every route.

The policy is per endpoint, not per channel: a grant allows every channel of the source to every channel of the sink. A rule MAY name endpoints and devices that are not declared or registered, so a system manager can write the policy before a device joins. A device grant follows the host: when a sink endpoint moves to another device (ROUTE-58), its device grants change. An endpoint grant follows the endpoint to every host.

**[ROUTE-77]** The rules MUST be in ascending source endpoint ID order, with no two rules for one source. The IDs of each grant list MUST be in ascending order with no duplicates. A rule MUST have key 1, key 2 or both. A policy that breaks one of these rules breaks the schema (`MALFORMED`, [04-control-protocol.md](04-control-protocol.md) CTL-20 step 10). So each policy has one encoding, and two policies are equal when their encodings are equal. Byte strings compare as unsigned big-endian numbers.

**[ROUTE-78]** A route policy MUST have at most 256 rules and at most 1024 grants in total (every ID in key 1 and key 2 of every rule). The master MUST reply `TOO_LARGE` to a SetRoutePolicy whose policy has more. The encoding of a policy at these limits is at most 24 323 bytes. A device MUST be able to store a committed table with such a policy, in addition to the table of CTL-47.

**[ROUTE-79]** When the system has a route policy, the master MUST check these requests against it, after their other checks:

| Request | Check | On failure |
| --- | --- | --- |
| RouteRequest (ROUTE-35 step 1) | Each route of each add op, with the current active host of its sink. A remove op is never refused. | Reply `DENIED`. Change nothing. |
| SetActive (ROUTE-58) | When the endpoint is a sink: each route to it, with the target device as its host. A move of a source endpoint changes no check, because rules use the source endpoint ID. | Reply `DENIED`. Change nothing. |

**[ROUTE-80]** After each transaction, the route policy MUST allow every route of the master's route set. The checks of ROUTE-79 keep this true for RouteRequest and SetActive. In these cases the master MUST remove the routes that the policy refuses, in the same transaction:

- SetRoutePolicy: ROUTE-82.
- The rebuild and the reconcile: step 4 of ROUTE-22, with the policy that ROUTE-26 keeps. So a policy and routes from different parts of a split network agree after the rejoin.
- A release: an endpoint that moves to another host ([06-discovery-and-adoption.md](06-discovery-and-adoption.md) DISC-34 step 1) can lose its device grants.

**[ROUTE-81]** The route policy is system state, like the system config. The master MUST write it to the table of every device: `device-table` key 6, with the change `[7, route-policy / null]` (null: no route policy). An absent key 6 means no route policy. A sender MUST omit key 6 when there is no policy, so each table has one encoding. A device stores the policy with its committed table (ROUTE-30) and changes it at T (ROUTE-53). A device does not check routes against the policy, and stage validation has no check for it (ROUTE-52). A new master takes the policy from the device tables in its rebuild (ROUTE-26). So the policy stays through a power cycle, a handover and the loss of the master, as the system config does.

The route policy is not a key of `system-config`. SetSystemConfig replaces the whole `system-config` (ROUTE-67), so a client that does not know the policy would remove it. Every device also reads `system-config` in its media and PTP code, but only the master uses the policy.

### 8.7 Link admission

**[ROUTE-83]** After the flow-limit check (ROUTE-46), the master MUST check the link load of each affected device. It uses its copy of the device's table after the transaction: every TX and RX half, of every essence, also pending halves and preflight test flows. For each interface of the device (path A, and path B if the device has one), it sums the rate of every copy that the device sends or receives on that interface. The sum MUST NOT exceed 90 % of the interface's link rate (capabilities key 9; 1000 Mbit/s when key 9, or its path B entry, is absent). An interface whose sum the transaction does not raise passes, so a transaction that only removes or keeps load (for example a route removal on a device whose link rate went down) is never refused. If a check fails, the master MUST reply `LIMIT` with that device in key 2, and change nothing. A transaction that the master starts by itself (a rebuild, a reconcile, or the route removal of ROUTE-57) has no client to refuse: the master MUST skip this check for it and commit, as NET-21 does for latency. A rebuild can raise the load, for example when a new master of another class changes the packet time of flows. Telemetry and preflight PF-7 then show the overload.

Copies per half:

| Half | Path A | Path B |
| --- | --- | --- |
| TX, multicast | 1 | 1 if key 5 is true |
| TX, unicast | 1 per destination | 1 per destination if key 5 is true |
| RX | 1 | 1 if the flow is A/B: the RX half has key 8, or its paired TX half has key 5 true |

A flow from a device to itself counts both its TX half and its RX half on that device.

Rate of one copy, in bit/s. `rate` is the system sample rate. Audio and DMX packets carry 86 bytes of overhead: the 16-byte media header and the 70 on-wire bytes of [08-network.md](08-network.md) section 6.1.

| Essence | Rate of one copy |
| --- | --- |
| audio | (86 + 3 × N × C) × 8 × rate / N. N = packet time, C = channels in the flow. |
| DMX | (86 + 512 × U) × 8 × rate / tick. U = universes in the flow, tick = the DMX tick. |
| video | `video-format` key 4 × 1000, for the format of the flow's stream: the source stream that the TX half names. For an RX half that has no paired TX half, the format of a sink stream in its map, or 0 bit/s if the map is empty. |

Examples at 96 kHz: an audio flow of 128 channels at N = 3 is 1238 bytes on the wire at 32 000 packets/s: 316.9 Mbit/s per copy. 256 channels at N = 3 need two flows: 633.9 Mbit/s. A DMX flow of 2 universes is 1110 bytes per tick: 0.39 Mbit/s, so 64 universes (32 flows) are 12.4 Mbit/s. A 1080p60 JPEG XS stream at about 2 bits per pixel declares about 265 Mbit/s.

Admission covers device interfaces only. A sum is exact at a device port or on a direct cable. The master cannot see switch links: preflight checks the network ([08-network.md](08-network.md) section 10).

### 8.8 Protected groups (proposed)

> **Proposed, not in force.** This section is part of the protected flows proposal ([plans/2026-11-05-tunnel-protected-flows-proposal.html](../plans/2026-11-05-tunnel-protected-flows-proposal.html)). It waits for acceptance. Every rule here is marked *Proposed*.

A protected group joins two source endpoints on two senders. Each receiver plays the main, and cuts to the backup with no gap when a main slot is missing ([03-redundancy.md](03-redundancy.md) section 9). The receiver cuts by itself. The master then makes every receiver of the group follow it. The protected groups are system state, like the route policy. A client writes them with SetProtection.

**[ROUTE-85]** *Proposed.* A system has 0 to 64 protected groups (`protect-group` in [cddl/control.cddl](cddl/control.cddl)). Each group has a group ID (1 to 65535, chosen by the client), a main source endpoint and a backup source endpoint. The groups MUST be in ascending group ID order. No two groups have one ID, and no endpoint is in two groups or twice in one group. A list that breaks one of these rules breaks the schema (`MALFORMED`, [04-control-protocol.md](04-control-protocol.md) CTL-20 step 10). The master MUST reply `TOO_LARGE` to a SetProtection with more than 64 groups. The master MUST write the groups to the table of every device: `device-table` key 7, with the change `[8, [* protect-group]]`. A sender MUST omit key 7 when there is no group, so each table has one encoding. A device stores the groups with its committed table (ROUTE-30) and changes them at T (ROUTE-53). A new master takes them from the device tables in its rebuild (ROUTE-26). So the groups stay through a power cycle, a handover and the loss of the master, as the route policy does.

**[ROUTE-86]** *Proposed.* SetProtection replaces every protected group. The master MUST check each group of the new list, in list order. At the first failure it MUST reply with the error and change nothing.

| Check | Error |
| --- | --- |
| Both endpoints have an active host that still declares them (ROUTE-56, ROUTE-57). | `UNKNOWN_ENDPOINT` |
| Both endpoints are audio source endpoints with the same channel count. | `BAD_REFERENCE` |
| The two endpoints have different active hosts. | `BAD_REFERENCE` |
| Neither host is master-capable (capabilities key 1 is false). So neither sender can become the master. | `CAPABILITY`, key 2 = that host |
| Both hosts declare protected send (capabilities key 13). | `CAPABILITY`, key 2 = that host |
| For each current route from the main endpoint, the host of the sink declares protected receive (key 12). | `CAPABILITY`, key 2 = that host |

If the new list equals the current one, the master MUST reply TxnReply `{0: 0, 1: 0}`. Otherwise it MUST build flows with the new groups (8.2, ROUTE-88), diff them with the current flows (8.5), and run one transaction with `[8, list]` on every device and the flow diff. If flow building or a limit check fails, it replies with that error and changes nothing.

**[ROUTE-87]** *Proposed.* A route from a channel of the main endpoint of a group G is a **protected route**, and its sink is a protected sink of G. The master MUST build it as two routes: the main route, and a backup route to the same sink from the same channel index of G's backup endpoint. This is the only exception to ROUTE-34: a protected sink has a main route and a backup route. The route set and Query routes hold the main route only. A route from the backup endpoint is a normal route. The master MUST reply `CAPABILITY` (key 2 = the device) and change nothing for:

- a RouteRequest add op that routes the main endpoint of a group to a sink whose host does not declare key 12;
- a SetActive that moves a sink endpoint with a protected route to a device that does not declare key 12;
- a SetActive that moves the main or backup endpoint of a group to a device that fails a check of ROUTE-86 (`BAD_REFERENCE` when the target hosts the other endpoint of the group).

**[ROUTE-88]** *Proposed.* Flow building for protected routes. It adds to ROUTE-36 to ROUTE-38. For each group G that has protected routes, let `Sm` and `Sb` be the active hosts of its main and backup endpoints, and `Rg` the hosts of its protected sinks. Then:

```
Cg = host  if class(master) = host,
           or not subnet(Sm, R) or not subnet(Sb, R) for some R in Rg
     else the slowest class of Sm, Sb and every R in Rg
Ng = packet_time(Cg, {Sm, Sb} + Rg, cfg)       # error CAPABILITY, key 2 = Sm
Lg = cfg.latency[Cg]
```

In `build`, each need key gets a fifth element P after E: `none` for a normal route, else (G, role). A protected route `src -> snk` of G adds two needs. Main: key `(Sm, Cg, ab(Sm) and ab(R), audio, (G, main))`, channel `src`. Backup: key `(Sb, Cg, ab(Sb) and ab(R), audio, (G, backup))`, channel `[backup endpoint, src.channel]`. Both use `R = host(snk.endpoint)` and add the sink to the map of R. For a key with P other than `none`, `N = Ng` and `L = Lg`. Keys sort by P after E: `none` first, then by group ID, main before backup. The halves of a flow with P other than `none` get `flow-tx` key 7 = true, and `flow-rx` key 10 = `[G, 0, arm count of G]` (main, ROUTE-89) or `[G, 1]` (backup).

So every flow of a group, to every receiver, has one packet time and one declared latency, and a receiver compares its main and backup slots one to one (03 AB-23). A protected flow carries one group and one role, so the sender withhold (03 AB-25) never stops the audio of a normal route.

**[ROUTE-89]** *Proposed.* The master MUST keep an arm count (0 to 65535, wrapping) for each group. It MUST add 1 to it in a transaction that changes the host cycle size of a host-class main sender of the group ([09-device-profiles.md](09-device-profiles.md) section 4.6: the smallest packet time of the device's committed audio flows, else 12). It compares its table copies of the sender before and after the transaction. The new count is in key 10 of every main RX half of the group, so the transaction puts them, and each receiver disarms the group at T (03 AB-30). After a rebuild, the master takes each group's count from the main RX halves of the group: the highest count if they differ, and 0 if the group has no main RX half.

A cycle change restarts the audio app of the main sender, and its slots are missing for a short time. This happens also when the protected flows themselves do not change, so the receivers cannot see the change in their own halves.

**[ROUTE-90]** *Proposed.* When the master accepts a ProtectReport for group G and its side for G (ROUTE-91) is main, it MUST set its side for G to backup. It MUST then send ProtectSwitch(G, backup) at once to every device that hosts a protected sink of G and to the hosts of both endpoints of G. When its side for G is already backup, it MUST send ProtectSwitch(G, backup) to the reporting device only. It replies Ack to the report in both cases. With no control datagram lost, every receiver of G MUST cut to the backup within 100 ms after the cut of the first receiver. ProtectSwitch is not a transaction. The master MUST NOT stage it, give it a commit time (ROUTE-49), or hold it behind the client queue (ROUTE-03) or a transaction in progress (ROUTE-48). It changes no table. The master applies it to its own device locally (CTL-37). The master replies `BAD_REFERENCE` to a report for a group that is not in its list, and `BUSY` while it has not read a table that holds the list (ROUTE-24).

**[ROUTE-91]** *Proposed.* The master MUST keep a side (main or backup) for each group, in volatile memory only. It MUST start each group on side main: when it takes the role, and when a SetProtection adds the group. It MUST use Status key 7 to repair receivers that missed a command. For each group G in the Status of a device D, when the master sent no ProtectSwitch for G to D in the last 2 s:

| Master side | D reports | Action |
| --- | --- | --- |
| main | backup | Act as on a ProtectReport for G from D (ROUTE-90). |
| backup | main | Send ProtectSwitch(G, backup) to D. |

So the receivers of a group come to one side. Once any receiver has cut, that side is the backup until an operator command. A new master learns the side in the same way. A receiver that misses every transmission of a return command (ProtectSelect side main) reports backup, so the repair moves the whole group back to the backup. The backup is the safe side.

**[ROUTE-92]** *Proposed.* ProtectSelect is an operator command for one group G. The master MUST check that G is in its list (`BAD_REFERENCE`). It MUST then set its side for G to the requested side, send ProtectSwitch(G, side) to the same devices as ROUTE-90, and reply Ack. Side main returns the group to the main (03 AB-29). Side backup switches it to the backup by hand. Like ProtectReport, it is not a transaction and is not in the client queue.

**[ROUTE-93]** *Proposed.* A switch MUST NOT change routes, flows or tables. The master MUST NOT remove or change a route of a group because of a switch. A client removes the main routes later with a normal RouteRequest. For example, it routes each protected sink from the backup endpoint: that replaces the protected route, and the sink plays the backup sender as a normal route from T.

Informative: a SetProtection that removes a group, or a RouteRequest that replaces its protected routes, does not look at the side. A sink that plays the backup changes to its new route at T. A client that removes a group while it plays the backup routes the sinks from the backup endpoint first.

## 9. Staged commit

A transaction changes several devices at one media time T.

**[ROUTE-47]** For each affected device, the master MUST encode the device's changes as one `stage-changes` value in this order: `[4]` endpoint active changes in endpoint ID order, `[1]` removes then `[3]` removes, `[0]` puts then `[2]` puts, each group in flow ID order, then `[5]` clock role, then `[6]` system config, then `[7]` route policy. Each group holds at most one change per endpoint ID or flow ID. A device applies the changes in list order to a copy of its committed table, then validates the result (9.3).

> **Proposed amendment (protected flows, not in force).** After `[7]` route policy comes `[8]` protected groups.

### 9.1 Master states

**[ROUTE-48]** The master MUST run this state machine, one transaction at a time. It stages and commits its own changes locally, in the same steps, without datagrams (CTL-37).

| State | Event | Action | Next |
| --- | --- | --- | --- |
| IDLE | A client request, a rebuild or a reconcile needs changes. | Take the next txn ID. Send Stage chunks to each affected device that is not lost (CTL-45). Start the stage timer (2 s). | STAGING |
| STAGING | Final StageAck (next offset = total) from a device. | Mark the device staged. If all are staged: compute T, send Commit(txn, T) to every staged device, update the full table, reply TxnReply `{txn, T}` to the client. | COMMITTING if all staged, else STAGING |
| STAGING | Error from a device, a Stage request fails, or the stage timer expires. | Send Cancel(txn) to every device that got a Stage chunk. | CANCELLING |
| COMMITTING | CommitAck from a device. | Record the device's table version `(E, txn)`. | IDLE when every device has answered or failed |
| COMMITTING | Error from a device (`UNKNOWN_TXN` or any other). | Mark the device unsynced. Reconcile it when it next registers or sends Status (ROUTE-28). | IDLE when every device has answered or failed |
| COMMITTING | Commit request fails (long deadline). | Mark the device unsynced. Reconcile it when it next registers or sends Status (ROUTE-28). | IDLE when every device has answered or failed |
| CANCELLING | Each Cancel gets Ack, Error, or fails. | | IDLE when all are done. Reply Error to the client (CTL-38). |

The master MUST NOT send Stage to a device that is marked lost (ROUTE-65). It updates its copy of that device's table as if the device committed, marks the device unsynced, and reconciles it when it registers (ROUTE-28). The transaction proceeds with the other devices. If no device needs a Stage, the master computes T at once.

A transaction that the master starts by itself (a rebuild, a reconcile, a cleanup or endpoint maintenance) has no client. When it ends in CANCELLING, the master marks each device that sent an Error or did not answer as unsynced. The reconcile of such a device (ROUTE-28) pairs all table copies again (ROUTE-22 steps 2 to 6).

> **Proposed amendment (protected flows, not in force).** ProtectSwitch is not part of this state machine (ROUTE-90). The master sends it in every state, and it does not start or end a transaction.

**[ROUTE-49]** The master MUST compute `T = ceil24(now + lead)`. `now` is its media time when it sends the first Commit. `lead` is 150 ms if every device that gets a Commit (by datagram, or locally on the master's own device) is hardware class, else 250 ms, in samples at the system rate (14 400 or 24 000 samples at 96 kHz, 7 200 or 12 000 at 48 kHz). Lost devices get no Commit, so they do not count. `ceil24` rounds up to a multiple of 24. So the Commit transmissions at 0, 50 and 100 ms (04 section 5.2) all come before T, and one or two lost Commit datagrams do not make the commit late.

> **Proposed amendment (protected flows, not in force).** ProtectSwitch has no commit time: a receiver cuts at its next group slot ([03](03-redundancy.md) AB-31).

**[ROUTE-50]** Once the master has sent one Commit for a transaction, the transaction is committed. The master MUST NOT cancel it.

### 9.2 Device states

**[ROUTE-51]** A device MUST run this state machine for staged transactions.

| State | Event | Action | Next |
| --- | --- | --- | --- |
| any but COMMIT_WAIT | Stage, offset 0, txn `t` | If `t` is stale (ROUTE-13): `STALE_TXN`. Else discard any staged txn, record `t` as the last txn staged in this epoch (ROUTE-13), start the expiry timer (5 s), store the chunk, reply StageAck. | RECEIVING |
| RECEIVING | Stage, same `t`, next offset | Store the chunk. If not the last: reply StageAck. If the last: decode and validate (9.3). On success, join new multicast groups and reply StageAck(total). On failure, discard and reply Error. | RECEIVING, STAGED or IDLE |
| any but COMMIT_WAIT | Stage, offset not 0, and not the next offset of the receiving txn `t` | Reply `BAD_CHUNK` (CTL-46). | same |
| STAGED | Commit(`t`, T) | Stop the expiry timer. Install the new RX maps with activation time T ([01-wire-format.md](01-wire-format.md) section 7.1). If now < T, wait for T. At T, or at once if now ≥ T, swap (9.4) and reply CommitAck(`t`, late = now ≥ T on receipt). | COMMIT_WAIT, then IDLE |
| IDLE, RECEIVING | Commit(`t`, T) | Reply `UNKNOWN_TXN`. | same |
| STAGED, COMMIT_WAIT | Commit(`t'`, T) with `t'` ≠ the staged txn | Reply `UNKNOWN_TXN`. | same |
| COMMIT_WAIT | Stage, any offset | Reply `BUSY`. | COMMIT_WAIT |
| any but COMMIT_WAIT | Cancel(`t`) | If `t` is the staged or receiving txn: discard it and leave groups joined for it. Reply Ack in all cases. | IDLE if discarded |
| COMMIT_WAIT | Cancel, any txn | Reply Ack. The transaction is committed (ROUTE-50), so the device still swaps at T. | COMMIT_WAIT |
| RECEIVING, STAGED | Expiry timer (5 s after the first chunk) | Discard. Leave groups joined for it. | IDLE |
| RECEIVING, STAGED | Accepted master or epoch changes (ROUTE-10) | Discard. Leave groups joined for it. | IDLE |
| COMMIT_WAIT | Accepted master or epoch changes | None. The device MUST still swap at T. | COMMIT_WAIT |

A device holds at most one staged transaction. Commit is a long request, so the master's retries wait in the duplicate cache until the device replies at T (CTL-32). A Commit whose T is not a multiple of 24 never reaches this table: it fails CTL-20 step 10 (`MALFORMED`), and the staged transaction stays.

### 9.3 Device validation

**[ROUTE-52]** A device MUST validate the result table with the checks below, in table order, and reply with the first error found:

| Check | Error |
| --- | --- |
| A remove names a flow ID that is not in the table. | `UNKNOWN_FLOW` |
| `[4, e, true]` names an endpoint that the device does not declare. (`[4, e, false]` is valid for any endpoint ID. It removes `e` from the device's active endpoints if it is there.) | `UNKNOWN_ENDPOINT` |
| A half's essence is not in capabilities key 8 (absent means audio only). A flow period does not fit the essence: for audio, a packet time that is not in capabilities key 3; for DMX, a value other than the system's DMX tick; for video, a value other than 0. A path B flag, path B destination address or path B group is set but the flow is video, or the device lacks A/B or a path B interface. | `CAPABILITY` |
| A TX channel or RX sink names an endpoint that is not active on the device after the transaction, has the wrong kind, has an essence other than the half's essence, or has an index ≥ its channel count. A map position ≥ the RX channel count. A sink channel mapped twice in the table. | `BAD_REFERENCE` |
| A flow has more channels than its essence allows: ⌊1456 / (3 × N)⌋ for audio, 2 universes for DMX, 1 stream for video. A TX half has more unicast destinations than capabilities key 7, or a multicast TX half has more than one destination. TX halves > key 4, or RX halves > key 5. An audio RX half needs more buffer than the device has: L + 2 × N samples per channel, or, for a put that replaces an RX half of the committed table, max(L_old, L_new) + 2 × max(N_old, N_new) (TIME-45). A device MUST accept at least the values of PROF-05. A DMX RX half needs more buffer than the device has: per universe, the last presented data and up to 2 ticks not yet presented (02 section 9). A video RX half needs more buffer than the device has (02 section 9, PROF-56). | `LIMIT` |
| A put for a flow ID that the working copy holds when the put applies has a generation other than the old one or old + 1 (mod 2^16), or keeps the old generation while the TX channel list or RX channel count changes. Changes apply in list order, so a remove and then a put of one flow ID make a new flow, with any generation. | `BAD_GENERATION` |
| A clock role other than `[1, x]`, `[2, x]` or `[128, x]` on a master-capable device, or with a priority1 other than 255 on another device (any priority2 is valid, 02 TIME-17). | `CAPABILITY` |
| The result table does not fit in the device's memory. | `TOO_LARGE` |

> **Proposed amendment (protected flows, not in force).** The check "a sink channel mapped twice in the table" (`BAD_REFERENCE`) does not apply to a sink that is mapped once in a main RX half and once in a backup RX half of the same group. Add these checks:
>
> | Check | Error |
> | --- | --- |
> | An RX half has `flow-rx` key 10 and the device does not declare capabilities key 12. A TX half has `flow-tx` key 7 and the device does not declare key 13. A protected half is not audio ([03](03-redundancy.md) AB-24). | `CAPABILITY` |
> | The RX halves of one group on the device have different packet times or declared latencies. A sink is in a main RX half of a group and in no backup RX half of it, or the reverse. A sink is in RX halves of two groups. | `BAD_REFERENCE` |

### 9.4 Swap at T

**[ROUTE-53]** At T, a device MUST apply the whole transaction at once:

- TX: packets with media timestamp ≥ T use the new table. New flows start, removed flows stop, changed flows use the new channel list and generation. Packets with timestamp < T use the old table. A DMX packet's timestamp is its tick start, so a DMX change applies to the first tick at or after T. A video frame uses the new table when its frame start (02 §2.5) is at or after T, else the old table, and every packet of the frame uses the same table. So a video change applies at the first frame start at or after T.
- RX: packets with timestamp ≥ T use the new table. Packets with timestamp < T use the old one. For video, the frame start of the packet's frame takes the place of the timestamp (02 §2.5). The device installs the new RX maps when it accepts the Commit, with activation time T, and selects the map of each packet by its timestamp ([01-wire-format.md](01-wire-format.md) section 7.1). So a packet with a timestamp ≥ T that arrives before instant(T) is not dropped.
- Endpoint active flags, the clock role, the system config and the route policy change at T.

> **Proposed amendment (protected flows, not in force).** The protected groups also change at T.

No packet and no video frame may use a mix of old and new.

**[ROUTE-54]** A device MUST join new multicast groups when it validates the stage, so that the join is done before T (WIRE-21). It MUST leave a group as WIRE-21 says: T plus the old flow's declared latency after the commit that removes the last flow that uses it, and at once when a staged change that added it is cancelled or expires.

## 10. Endpoints and relocation

**[ROUTE-55]** The master MUST read a device's endpoint list (ReadEndpoints) after a Register when it has no record of the device or the config version differs from its record.

**[ROUTE-56]** The active host of an endpoint is the device whose committed table (the master's copy) lists the endpoint as active (`device-table` key 3). When no table lists an endpoint as active and a registered device declares it, the master MUST make that device the active host with a transaction (`[4, e, true]`). If more than one device declares it, the master MUST pick the lowest device ID. The master MAY put several such changes in one transaction.

**[ROUTE-57]** When the active host of an endpoint stops declaring it, lowers its channel count, changes its essence or a stream format, or stops listing its essence in capabilities key 8, the master MUST remove the routes that no longer fit ROUTE-35 step 1, in a transaction. It MUST NOT move the endpoint to another host by itself. So an endpoint that its host withdraws stays active on that host, and ROUTE-56 does not apply to it. RouteRequest and ResolveEndpoint that name it get `UNKNOWN_ENDPOINT` until the host declares it again or a client moves it (ROUTE-58).

**[ROUTE-58]** SetActive moves an endpoint to another host. The master MUST check that the target device declares the endpoint (`UNKNOWN_ENDPOINT`), is registered and online (`BAD_STATE`), declares the same kind, essence, channel count and stream formats (`endpoint-decl` key 6) as the active host (`ENDPOINT_MISMATCH`; this check applies only when the active host still declares the endpoint), and lists the endpoint's essence in capabilities key 8 (`CAPABILITY`). The route policy MUST allow each route to the endpoint on the target (`DENIED`, ROUTE-79). It MUST then run one transaction with `[4, e, false]` on the old host (also when the old host no longer declares `e`), `[4, e, true]` on the target, and the flow diff built with `host(e) = target`. Routes stay bound to the endpoint ID. The old host MAY be lost: its changes then wait for its reconcile (ROUTE-48).

**[ROUTE-59]** The master MUST NOT relocate an endpoint when its host is lost. A client decides (for example, a product's active and standby logic).

**[ROUTE-60]** The master MUST host one internal audio source endpoint for the network preflight ([08-network.md](08-network.md) section 10), with 161 channels and the label `tunnel-preflight`. It makes a new endpoint ID for it each time it takes the role. Its own device treats it as declared. The master makes it active on its own device (`[4, e, true]`) in the transaction that starts the test flows, and sets it standby (`[4, e, false]`) in the transaction that removes them, so test flows pass ROUTE-52. Query endpoints omits it. A RouteRequest, SetActive or ResolveEndpoint that names it gets `UNKNOWN_ENDPOINT`. Its test flows carry no routes: their RX halves have an empty map (`flow-rx` key 4 = []). The master leaves its running test flows out of the current flows of section 8.5, so diffs do not change them. Test flows of an earlier master carry no routes, so a rebuild removes them.

## 11. Status and telemetry

**[ROUTE-61]** After its Register is acknowledged, a device MUST send Status to the master every 1 s.

**[ROUTE-62]** Status (`status` in control.cddl) MUST carry the device's config version, table version, clock state and offset ([02-timing.md](02-timing.md) TIME-30), RX statistics, and the link state of each path (AB-15). It SHOULD carry the device counters (key 6: WIRE-29, AB-11) and the optional per-flow values (`rx-more`: copies per path, AB-11; the DSCP of the last accepted packet, 08 PF-6). Each `rx-stats` entry has:

> **Proposed amendment (protected flows, not in force).** A receiver with protected RX halves MUST also report each group in Status key 7 ([03](03-redundancy.md) AB-34).

| Field | Meaning |
| --- | --- |
| received | Slots accepted: a copy passed every drop rule ([01-wire-format.md](01-wire-format.md) WIRE-28). |
| late | Copies that arrived after their deadline, on either path, also when the slot was accepted (02 TIME-46). |
| lost | Slots for which no copy arrived, on time or late, by L samples after the presentation time (02 TIME-47). |
| duplicate | Copies that arrived in time for a slot that was already accepted ([03-redundancy.md](03-redundancy.md) AB-09). |
| margin | Minimum arrival margin in µs (02 TIME-44) over the copies since this flow's last report, late copies included. Null if no copy arrived. |

Counters are cumulative since the RX half was created. A put that replaces the RX half keeps them.

For a DMX flow, a slot is one DMX tick. For a video flow, the counters count frames in place of slots, as 02 section 9 defines; duplicate is always 0, because video is never A/B.

**[ROUTE-63]** If the RX statistics of every RX half do not fit in one datagram, the device MUST include as many entries as fit, in flow ID order, starting after the last flow reported in the previous Status, and wrap.

**[ROUTE-64]** The master MUST reply StatusAck with key 0 = false when it has no registration for the device or the config version differs from its record. The device MUST then send Register.

**[ROUTE-65]** The master MUST mark a device lost when it gets no Status for 3 s. It MUST mark it online at the next Status or Register.

**[ROUTE-66]** When the table version in a Status differs from the master's record, or the device is marked unsynced, and no transaction with that device is in progress, the master MUST reconcile the device (ROUTE-28).

## 12. Client requests and queries

**[ROUTE-67]** SetSystemConfig replaces the system config ([08-network.md](08-network.md) section 3). The master MUST reject latencies below 6 samples (hardware) or 24 samples (host), a multicast range whose base address is not inside 239.0.0.0/8, a DMX or video DSCP (key 8 or 9) equal to the PTP DSCP (key 3), and a video latency (key 10) below 1 sample or above 100 ms (9600 samples at 96 kHz, 4800 at 48 kHz; the largest value that every video receiver accepts, [09-device-profiles.md](09-device-profiles.md) PROF-56), with `BAD_REFERENCE`. It MUST reject a video latency that is smaller than the frame period plus 2 ms of a format that a current video route uses (ROUTE-35), with `LIMIT`. A DMX or video DSCP equal to the media DSCP (key 4) is valid; preflight reports a warning that the hardware-class audio target is not covered ([08-network.md](08-network.md)). A prefix length outside 8 to 30 breaks the schema of `system-config` key 2, so it gets `MALFORMED` (CTL-20 step 10) before this check. It MUST run one transaction with `[6, config]` on every device and the flow diff for the new latencies. SetSystemConfig does not change the route policy (ROUTE-81).

**[ROUTE-82]** SetRoutePolicy replaces the route policy (section 8.6). Key 0 is the new policy, or null for no policy. The master MUST process it as follows:

1. If the policy is above the limits of ROUTE-78, reply `TOO_LARGE` and change nothing.
2. If the new policy equals the current one (ROUTE-77), or both are null, reply TxnReply `{0: 0, 1: 0}`.
3. Copy the route set. Remove each route that the new policy refuses, with the current active hosts (ROUTE-76). Build flows from the result (8.2) and diff them with the current flows (8.5).
4. Run one transaction with `[7, route-policy / null]` on every device and the flow diff, and reply as in section 9.1. If flow building or a limit check fails, reply with that error and change nothing: the old policy and the old routes stay.

So a refused route stops at the same T at which the new policy takes effect, and no client can add a refused route between the two. The master does not reply `DENIED` to SetRoutePolicy. So a system manager withdraws a grant and its routes with one request.

**[ROUTE-68]** ResolveEndpoint returns the active host of the endpoint and its product channel addresses: path A `[A address, product port]`, and path B `[B address, product port]` if the host has path B. If the endpoint has no active host, or its active host no longer declares it (ROUTE-57), the master MUST reply `UNKNOWN_ENDPOINT`.

**[ROUTE-69]** Query is a chunked read (CTL-40 to CTL-44). The master MUST return the encoded value for the kind:

| Kind | Encoded value | Content |
| --- | --- | --- |
| system | `query-result-system` | System ID, rate, epoch, master, backup, system config, PTP domain. |
| devices | `query-result-devices` | Every adopted device in the registry, and devices being adopted, in device order. |
| endpoints | `query-result-endpoints` | Every declared endpoint, in endpoint ID order. |
| routes | `query-result-routes` | Every route, in sink channel order. |
| flows | `query-result-flows` | Every flow, in (sender, flow ID) order. |
| telemetry | `query-result-telemetry` | The last Status of each device, in device order. |
| preflight | `query-result-preflight` | The current or last preflight run, and the current results of PF-2 and PF-4 ([08-network.md](08-network.md) section 10). |
| route-policy | `query-result-route-policy` | The route policy, or null when the system has none (section 8.6). |

> **Proposed amendment (protected flows, not in force).** Add the kind protection: `query-result-protection`. Every protected group, with the side that the master holds for it (ROUTE-91), in group order.

**[ROUTE-70]** If the query has a device filter (key 3), the master MUST return only records for that device: devices and telemetry for the device, and flows where it is the sender or a receiver. The filter does not apply to the other kinds.

**[ROUTE-71]** RunPreflight starts a preflight run ([08-network.md](08-network.md) section 10) on the listed devices, or on every online device. The master MUST reply `BUSY` while a run is in progress, and Ack when the run starts. It runs the test-flow transactions of the run like client requests (ROUTE-03). Clients read the results with Query kind preflight.

## 13. Timers and constants

| Name | Value |
| --- | --- |
| Listen before claim (T_listen) | 1000 ms ([02-timing.md](02-timing.md)) |
| Claim settle time (T_settle) | 1000 ms ([02-timing.md](02-timing.md)) |
| Rebuild window | 2 s |
| Pending halves and destinations kept | 60 s after the rebuild window, or after the reconcile that made them pending |
| Stage timer (master) | 2 s from the first Stage chunk |
| Staged expiry (device) | 5 s from the first Stage chunk |
| Commit lead | 150 ms if every device that gets the Commit is hardware class, else 250 ms |
| Commit time alignment | Multiple of 24 samples |
| Status interval | 1 s |
| Device lost | 3 s with no Status |
| Table persistence | Within 1 s after a Commit is applied |
| Client request queue | At least 16 |
| Link load limit | 90 % of the declared link rate per interface (section 8.7) |
| Route policy limits | 256 rules, 1024 grants (ROUTE-78) |
| Protected groups (proposed) | At most 64 per system (ROUTE-85) |
| Switch spread (proposed) | Every receiver of a group cuts within 100 ms after the first, with no datagram lost (ROUTE-90) |
| Status repair hold-off (proposed) | 2 s after the last ProtectSwitch to the device (ROUTE-91) |
