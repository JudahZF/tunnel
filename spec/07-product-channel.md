# 07 Product channel

Status: **draft 0.1**, 2 October 2026. DMX, video and 256-channel changes 19 October 2026.

This document defines the product channel. It carries reliable, ordered messages from one endpoint to another. Products such as Lambda, Entangle, Coherence and Observer use it, so they do not build their own messaging. Tunnel carries the bytes. The product owns what they mean.

Show control, for example Photon cue triggers, also uses the product channel. It is not a media essence: a DMX flow carries DMX slot data only. A product can send product messages between endpoints of any essence. Photon gets a namespace (section 10.1) when it defines its first message.

Terms, conventions, identifiers and constants are in [README.md](README.md). The CDDL is in [cddl/product.cddl](cddl/product.cddl). It uses types from [cddl/common.cddl](cddl/common.cddl).

## 1. Summary

| Property | Value |
| --- | --- |
| Transport | UDP/IPv4 on the product channel UDP port (README, Constants). DSCP: the system's control and product DSCP, default 0 ([PROD-02]). |
| Addressing | Endpoint ID to endpoint ID. Datagrams go directly between the devices that host the endpoints. They never pass through the master. |
| Message | 0 to 65 536 bytes. Tunnel does not read the contents. |
| Order | In order per lane (section 2). |
| Reliability | Acknowledged and retransmitted. Within a session, each message is delivered once, in order, with no gaps. The sender gets a failure report for each message that it cannot deliver. |
| Authentication | A 16-byte HMAC tag with the system key, in the same style as control datagrams (04-control-protocol.md). |
| Encryption | None. |
| Out of scope | Bulk transfers such as firmware and show files. Permission checks (deferred in v0). |

## 2. Terms

These terms are used only by the product channel, by [10-conformance.md](10-conformance.md) and by the test vectors. **Namespace** and **Lane** are defined in README.md. Order and reliability apply per lane. In this document, "sender" and "receiver" mean the lane sender and the lane receiver.

| Term | Meaning |
| --- | --- |
| **Lane number** | A 16-bit number that the product picks. It separates independent ordered sequences in one namespace between the same two endpoints. |
| **Lane key** | The tuple (source endpoint ID, destination endpoint ID, namespace, lane number). |
| **Lane sender** | The device that hosts the source endpoint of a lane as active. |
| **Lane receiver** | The device that hosts the destination endpoint of a lane as active. |
| **Session** | One run of a lane at the sender. A random, non-zero 64-bit session ID identifies it. Message sequence numbers start at 0 in each session. |
| **Message sequence number** | A 64-bit number that the sender gives to each message in a session: 0, 1, 2 and so on. It never wraps. Sequence 2^64 − 1 is never used, so `next` (section 5.2) always fits in 64 bits. |
| **Fragment** | One part of a message. One data datagram carries one fragment. |
| **In flight** | A message is in flight from its first transmission until an ack shows that the receiver delivered it. |
| **Location** | The device ID and the product socket address of the device that hosts an endpoint as active. |

## 3. Transport

**[PROD-01]** A device MUST send and receive product datagrams on one UDP socket that is bound to the product channel port on its path A interface. It MUST send every product datagram from that socket. Like control traffic, product traffic uses path A only.

**[PROD-02]** A device MUST mark product datagrams with the system's DSCP for control and product traffic (`system-config` key 5 in [cddl/control.cddl](cddl/control.cddl); default 0).

**[PROD-03]** A product datagram MUST NOT be larger than 1 400 bytes of UDP payload. The largest datagram that this document permits is 1 162 bytes (section 5.5), so product datagrams never need IP fragmentation.

**[PROD-04]** A receiver MUST send each ack and error to the source IPv4 address and source port of the datagram that caused it.

**[PROD-05]** A device MUST NOT send or accept product datagrams while it is unadopted. When a device is released, it MUST delete all lane state and its location cache, and report the `released` failure for every message that is queued or in flight.

**[PROD-06]** A device MUST send product messages only from endpoints that it hosts as active. It MUST accept data datagrams only for endpoints that it hosts as active.

**[PROD-07]** If the destination endpoint is active on the same device as the source endpoint, the device MAY deliver the message without the network. Local delivery MUST keep the order and failure rules of this document.

## 4. Datagram layout

A product datagram is a CBOR envelope followed by a 16-byte tag:

```text
+-----------------------------------+-----------------+
| envelope: one CBOR map            | tag: 16 bytes   |
| (deterministic encoding)          |                 |
+-----------------------------------+-----------------+
tag = first 16 bytes of HMAC-SHA256(key = system key, message = envelope bytes)
```

Every product datagram has a tag, because the product channel exists only in an adopted system. So there is no length field: the envelope is all bytes of the UDP payload except the last 16.

**[PROD-08]** A device MUST encode the envelope with the deterministic encoding rules of RFC 8949 section 4.2.1. It MUST compute the tag over the exact envelope bytes that it sends.

### 4.1 Envelope

**[PROD-09]** The envelope MUST be a CBOR map with these keys. Every key is required.

| Key | Field | Type | Value |
| --- | --- | --- | --- |
| 0 | version | uint | 0 |
| 1 | system ID | `system-id` | The system ID of the system that the sender belongs to. |
| 2 | sender | `device-id` | The device ID of the device that sends this datagram. |
| 3 | source endpoint | `endpoint-id` | The source endpoint of the lane. |
| 4 | destination endpoint | `endpoint-id` | The destination endpoint of the lane. |
| 5 | namespace | `uint .size 2` | Section 10. |
| 6 | lane number | `uint .size 2` | Chosen by the product. |
| 7 | message type | uint | 0 = data, 1 = ack, 2 = error. |
| 8 | body | map | Data body, ack body or error body (section 5). |

Keys 3 to 6 always hold the lane key of the lane that the datagram belongs to. Acks and errors travel from the receiver to the sender, but they carry the lane key unchanged. The source endpoint is always the endpoint that sends the data.

### 4.2 Receive processing

**[PROD-10]** A device MUST process each datagram that arrives on the product channel port in this order. It MUST stop at the first step that fails.

| Step | Check | If the check fails |
| --- | --- | --- |
| 1 | The UDP payload is at least 17 bytes long. | Drop. |
| 2 | The tag equals the first 16 bytes of HMAC-SHA256(system key, envelope bytes as received). Compare in constant time. | Drop. |
| 3 | The envelope is well-formed CBOR, is a map, and has every required key with the type in section 4.1. Unknown keys are ignored. | Drop. |
| 4 | The version is 0. | Drop. |
| 5 | The system ID equals the device's system ID. | Drop. |
| 6 | The message type is 0, 1 or 2. | Send error `malformed`. |
| 7 | If the type is ack or error: pass the datagram to the sender side (section 7). The sender side ignores an ack or error body that breaks section 5.2 or 5.3. | — |
| 8 | If the type is data: the destination endpoint is active on this device. | Send error `not-here`. |
| 9 | A product handler exists for the destination endpoint and the namespace (section 10). | Send error `no-handler`. |
| 10 | The data body is a map with every key of section 5.1 with its CBOR type, and the session is not 0. The value ranges of keys 3 to 5 are not checked here: [PROD-33] step 5 checks them. | Send error `malformed`. |
| 11 | Pass the datagram to the receiver side (section 8). | — |

The range checks of a data body come after the lane checks of [PROD-33] steps 1 to 4. So an old or out-of-window datagram with a bad length gets an ack, not `malformed`.

**[PROD-11]** A device MUST NOT send any datagram in response to a datagram that fails steps 1 to 5. It MUST NOT send any datagram in response to an ack or an error. It SHOULD count dropped datagrams per step for diagnostics.

**[PROD-12]** A device MUST verify the tag over the envelope bytes as received. It MUST NOT re-encode the envelope to check the tag. It MAY accept an envelope that is not deterministically encoded.

## 5. Messages

### 5.1 Data

A data datagram carries one fragment of one message.

**[PROD-13]** The data body MUST be a map with these keys. Every key is required.

| Key | Field | Type | Value |
| --- | --- | --- | --- |
| 0 | session | `uint .size 8` | The session ID. Not 0. |
| 1 | sequence | `uint .size 8` | The message sequence number of this message. |
| 2 | base | `uint .size 8` | The sequence number of the oldest message that the sender has in flight when it sends this datagram. If nothing else is in flight, base equals the sequence of this message. |
| 3 | length | uint, 0 to 65 536 | The length of the whole message in bytes. |
| 4 | fragment index | uint, 0 to 63 | The index of this fragment in the message. |
| 5 | fragment | bstr, 0 to 1 024 bytes | The fragment bytes. |

### 5.2 Ack

**[PROD-14]** The ack body MUST be a map with these keys.

| Key | Field | Type | Value |
| --- | --- | --- | --- |
| 0 | session | `uint .size 8` | The session ID from the data. |
| 1 | next | `uint .size 8` | The lowest message sequence number that the receiver has not yet delivered to the product. All lower messages in the session are delivered. |
| 2 | partial (optional) | array of 1 to 8 `[sequence, received]` | One entry for each message at or above `next` that has at least one fragment received. `received` is a `uint .size 8` bit map: bit *i* (value 2^*i*) is set when fragment *i* is held. Entries are in ascending sequence order. Absent when there are no entries. |

### 5.3 Error

**[PROD-15]** The error body MUST be a map with these keys.

| Key | Field | Type | Value |
| --- | --- | --- | --- |
| 0 | session | `uint .size 8` | The session ID from the datagram that caused the error, or 0 if the datagram has no readable session (for example a broken data body). |
| 1 | sequence | `uint .size 8` | The sequence from the datagram that caused the error, or 0 if the datagram has no readable sequence. |
| 2 | code | uint | An error code from the table below. |

| Code | Name | Receiver sends it when | Sender action (section 7) | Kind |
| --- | --- | --- | --- | --- |
| 1 | `not-here` | The destination endpoint is not active on this device. | Invalidate the location and resolve again. | Recoverable |
| 2 | `no-handler` | No product handler exists for the destination endpoint and namespace. | Fail the lane with `no-handler`. | Final |
| 3 | `malformed` | The message type is unknown, or a data body breaks section 5.1 or 5.4. | Fail the lane with `malformed`. | Final |
| 4 | `no-resources` | The receiver cannot make lane state or a message buffer. | Treat as no progress. Keep retransmitting. | Recoverable |

**[PROD-16]** A sender MUST treat an error with an unknown code as `malformed`.

### 5.4 Fragmentation

**[PROD-17]** The sender MUST split each message into fragments as follows:

- The fragment size F is 1 024 bytes.
- The fragment count is max(1, ⌈length / 1 024⌉). The largest count is 64.
- Fragment *i* carries message bytes [*i* × 1 024, min(length, (*i* + 1) × 1 024)).
- A message of length 0 has one fragment, index 0, with no bytes.

| Message length | Fragments | Size of the last fragment |
| --- | --- | --- |
| 0 | 1 | 0 |
| 1 | 1 | 1 |
| 1 024 | 1 | 1 024 |
| 1 025 | 2 | 1 |
| 65 536 | 64 | 1 024 |

**[PROD-18]** A receiver MUST treat a data body as malformed if the length is above 65 536, the fragment index is not below the fragment count, or the fragment size is not the size that this section gives for that index. It MUST also treat a data body as malformed if its length differs from the length in an earlier fragment of the same message in the same session.

### 5.5 Datagram sizes

These are the largest encodings, with every integer at its largest permitted value.

| Part | Bytes |
| --- | --- |
| Envelope: map head, keys 0 to 7 with their values, and key 8 | 78 |
| Data body with a 1 024-byte fragment | 1 068 |
| Ack body with 8 partial entries | 175 |
| Error body | 23 |
| Tag | 16 |
| **Largest data datagram** | **1 162** |
| **Largest ack datagram** | **269** |
| **Largest error datagram** | **117** |

## 6. Reliability

### 6.1 Guarantees

The product channel gives these guarantees to products:

1. Within a session, the receiver delivers each message to the product once, in sequence order, with no gaps.
2. The sender reports each message as `delivered` or `failed`. `delivered` means that the receiving product took the message.
3. When the sender cannot deliver a message, it fails that message and every later message in the lane. The next message starts a new session. So a lane delivers a prefix of the messages sent in each session.
4. The receiver marks the first message that it delivers in each session it sees (the session start flag). Messages before a session start can be missing.
5. If the receiver restarts, it can deliver again a message that it delivered but did not acknowledge before the restart.

### 6.2 Constants

| Constant | Value |
| --- | --- |
| Fragment size | 1 024 bytes |
| Window | 8 messages and 65 536 bytes |
| Retransmission timeouts | 50, 100, 200, 400, 800, 800, 800 ms |
| Resolve again | At the 2nd timeout with no progress |
| Give up | At the 7th timeout with no progress (3 150 ms after the last progress) |
| Lane idle timeout | 60 s |
| Location cache idle timeout | 60 s |
| Minimum receive lanes per device | 4 |

### 6.3 Window

**[PROD-19]** A sender MUST NOT have more than 8 messages in flight in one lane. The sum of the lengths of the messages in flight in one lane MUST NOT be more than 65 536 bytes.

A message that does not fit the window waits in the lane queue. Because a message is never longer than 65 536 bytes, every message fits when nothing else is in flight.

**[PROD-20]** A receiver needs at most 65 536 bytes of message buffer per lane. A receiver MUST support at least 4 lanes at the same time, each with a full 65 536-byte buffer.

## 7. Sender

### 7.1 Lane state

| Field | Type | Meaning |
| --- | --- | --- |
| state | `Resolving` or `Open` | A lane with no state is `Closed`. |
| session | u64 | Random, not 0. Made when the lane leaves `Closed`. |
| next sequence | u64 | The sequence number for the next new message. Starts at 0. |
| base | u64 | The sequence number of the oldest message in flight. Equal to next sequence when nothing is in flight. |
| in flight | up to 8 messages | For each: sequence, bytes, fragment count, acked bit map (u64). |
| queue | messages | Messages that wait for the window or for a location. |
| timeout count | 0 to 7 | Timeouts since the last progress. |
| deadline | instant or none | When the retransmission timer expires. |
| last activity | instant | The last send, ack or error in the lane. |

### 7.2 Send

**[PROD-21]** When the product sends a message, the sender MUST reject it at once, with no datagram, if one of these conditions is true. It checks them in table order and reports the first that is true.

| Reason | Condition |
| --- | --- |
| `reserved-namespace` | The namespace is 0 ([PROD-43]). |
| `too-large` | The message is longer than 65 536 bytes. |
| `not-active` | The source endpoint is not active on this device. |
| `queue-full` | The lane queue has no room. The queue size is an implementation limit. |

Otherwise the sender adds the message to the lane queue. Every send, also a rejected one, gets the next message handle ([PROD-46]).

**[PROD-22]** When the lane is `Open`, the sender MUST move messages from the queue to in flight, in order, while the window permits. For each message that it moves, it MUST give the message the next sequence number, send every fragment once, and start the retransmission timer if it is not running.

**[PROD-23]** The sender MUST make a new session ID each time a lane leaves `Closed`. The session ID MUST NOT be 0. It SHOULD come from a cryptographically secure random source. In a sans-IO implementation the caller supplies the random source.

### 7.3 Acks

An ack makes **progress** when its `next` is above the lane base, or when it sets an acked bit that was clear.

**[PROD-24]** When the sender gets an ack for the current session of a lane, it MUST:

1. Report `delivered` for every message in flight with a sequence below `next`, in sequence order, and remove it. Set base to `next` if `next` is above base.
2. For each partial entry, OR the `received` bit map into the acked bit map of that message.
3. If the ack made progress: set the timeout count to 0. If messages are still in flight, set the deadline to now + 50 ms. If none are in flight, stop the timer.
4. If the lane is `Open`, move queued messages into flight as [PROD-22] permits.

**[PROD-25]** The sender MUST ignore an ack or error whose session is not the current session of the lane, or whose lane is `Closed`. It MUST ignore an ack whose `next` is above the next sequence of the lane.

### 7.4 Retransmission

**[PROD-26]** When the timer expires, the sender MUST add 1 to the timeout count and act on the new count:

| Timeout count | Action | Next deadline |
| --- | --- | --- |
| 1 | Retransmit. | now + 100 ms |
| 2 | Retransmit. Resolve the destination again (section 9.3). | now + 200 ms |
| 3 | Retransmit. | now + 400 ms |
| 4 | Retransmit. | now + 800 ms |
| 5 | Retransmit. | now + 800 ms |
| 6 | Retransmit. | now + 800 ms |
| 7 | Give up (section 7.6). | — |

The first deadline after a send with no timer running, and after progress, is now + 50 ms. So the sender gives up 3 150 ms after the last progress.

**[PROD-27]** To retransmit, the sender MUST send again every fragment that has a clear acked bit, for every message in flight, in sequence order and then fragment order. If every fragment of every message in flight is acked, the sender MUST send the last fragment of the oldest message in flight again, as a probe. Each datagram carries the current base.

### 7.5 Errors

**[PROD-28]** When the sender gets an error for the current session of a lane, it MUST act on the code:

| Code | Action |
| --- | --- |
| `not-here` | Invalidate the location of the destination endpoint and request a lookup. Move the lane to `Resolving`. Keep the messages in flight, their acked bit maps, the timeout count and the timer. Other lanes to the same endpoint keep their own copy of the location until they get their own `not-here`, or a lookup result gives a new location ([PROD-42]). |
| `no-handler` | Give up with reason `no-handler`. |
| `malformed` | Give up with reason `malformed`. |
| `no-resources` | Do nothing. The timer continues. |

**[PROD-29]** When a lookup gives a location for a lane that has messages in flight, the sender MUST compare the host device ID with the host of the location that it invalidated. If the host differs, the sender MUST retransmit (as [PROD-27]) at once. If the host is the same, the sender MUST wait for the next timer expiry. This rule bounds the lookups that a disagreement between the registry and a device can cause.

### 7.6 Give up

**[PROD-30]** To give up, the sender MUST report `failed` with the reason for every message in flight and every message in the queue, in sequence order, then delete the lane state. The lane is then `Closed`. The next message in the lane starts a new session. If the reason is `timeout`, the sender MUST also invalidate the location of the destination endpoint.

| Failure reason | Cause |
| --- | --- |
| `timeout` | No progress at the 7th timeout. |
| `not-found` | The registry has no active host for the destination endpoint. |
| `no-registry` | ResolveEndpoint failed (section 9.1). |
| `no-handler` | Error `no-handler` from the receiver. |
| `malformed` | Error `malformed` from the receiver. |
| `endpoint-moved` | The source endpoint is no longer active on this device. |
| `released` | The device was released from the system. |

**[PROD-31]** When a transaction makes a source endpoint inactive on a device, the device MUST give up every lane from that endpoint with reason `endpoint-moved`. This takes effect at the commit media time of the transaction.

### 7.7 State table

**[PROD-32]** The sender MUST implement this state table for each lane. Events not listed for a state are ignored.

| State | Event | Action | Next state |
| --- | --- | --- | --- |
| `Closed` | Product sends a message | Make the lane: new session, next sequence 0, base 0. Queue the message. If the location cache has the destination, transmit as [PROD-22]. Otherwise request a lookup. | `Open` if the location is cached, else `Resolving` |
| `Resolving` | Product sends a message | Queue the message. | `Resolving` |
| `Resolving` | Location found | Store it in the cache. For messages in flight, act as [PROD-29]. Transmit queued messages as the window permits. | `Open` |
| `Resolving` | Ack for the current session | As [PROD-24]. | `Resolving` |
| `Resolving` | Error for the current session, any code | None. The lane waits for the lookup, and gives up at the 7th timeout. | `Resolving` |
| `Resolving` | Lookup says not found | Give up with `not-found`. | `Closed` |
| `Resolving` | Lookup request fails | Give up with `no-registry`. | `Closed` |
| `Resolving` | Timer expires, timeout count becomes 1 to 6 | Set the next deadline as [PROD-26]. Do not retransmit. | `Resolving` |
| `Resolving` | Timer expires, timeout count becomes 7 | Give up with `timeout`. | `Closed` |
| `Open` | Product sends a message | Queue the message. Transmit as the window permits. | `Open` |
| `Open` | Ack for the current session | As [PROD-24]. | `Open` |
| `Open` | Timer expires, timeout count becomes 1 to 6 | As [PROD-26] and [PROD-27]. | `Open` |
| `Open` | Timer expires, timeout count becomes 7 | Give up with `timeout`. | `Closed` |
| `Open` | Re-lookup gives a different location | Update the cache. Send later datagrams to the new location. If the host device differs, retransmit at once. | `Open` |
| `Open` | Re-lookup gives the same location, not found, or fails | None. | `Open` |
| `Open` | Error `not-here` | As [PROD-28]. | `Resolving` |
| `Open` | Error `no-handler` or `malformed` | Give up with that reason. | `Closed` |
| `Open` | Error `no-resources` | None. | `Open` |
| `Open` | Nothing in flight or queued, and last activity is 60 s ago | Delete the lane state. | `Closed` |
| `Resolving`, `Open` | Source endpoint becomes inactive | Give up with `endpoint-moved`. | `Closed` |
| `Resolving`, `Open` | Device released | Give up with `released`. | `Closed` |

The timer runs in both `Resolving` and `Open` while messages are in flight. So a lane with messages in flight gives up 3 150 ms after its last progress in every state. ResolveEndpoint has its own retries and failure (04-control-protocol.md, deadline class `short`).

## 8. Receiver

### 8.1 Lane state

| Field | Type | Meaning |
| --- | --- | --- |
| session | u64 | The session that the lane follows. |
| ended sessions | up to 4 u64 | The last sessions that this lane state replaced. Datagrams of these sessions are dropped ([PROD-33] step 1). |
| next | u64 | The lowest sequence number not yet delivered to the product. |
| slots | 8 slots | Slot *k* holds message `next + k`: length, received bit map (u64) and buffer. |
| session start | bool | True until the first message of this session state is delivered. |
| ack pending | bool | An ack must be sent. |
| last receive | instant | When the last data datagram for the lane arrived. |

### 8.2 Data processing

**[PROD-33]** For each data datagram that passes section 4.2, the receiver MUST take these steps in order:

1. **Lane.** If lane state exists and the datagram session is one of its ended sessions: drop the datagram and stop. If no lane state exists for the lane key, or its session differs from the datagram session: if state exists, add its session to the ended sessions (keep the last 4) and delete the rest of the old state; then make lane state with this session, `next` = base, empty slots and session start = true. If the receiver cannot make lane state, send error `no-resources` and stop.
2. **Base.** If base is above `next`: delete slots for sequences below base, set `next` to base and set session start to true.
3. **Old message.** If the sequence is below `next`: set ack pending and go to step 8.
4. **Window.** If the sequence is `next` + 8 or above, or is 2^64 − 1: drop the datagram, set ack pending and go to step 8.
5. **Check.** If the data body breaks [PROD-18]: send error `malformed` and stop. Do not change the slots.
6. **Buffer.** If the slot is empty, give it the length and an empty bit map. If the total length of all occupied slots would then be above 65 536 bytes, or the receiver cannot allocate the buffer, empty the slot again, send error `no-resources` and stop.
7. **Store.** If the bit for the fragment index is clear, copy the fragment bytes into the buffer at index × 1 024 and set the bit. If the bit is set, the fragment is a duplicate: keep the stored bytes.
8. **Ready.** If the message at `next` is complete and the receiver has not given it to the product yet, give it to the product (section 8.3). Step 8 also runs after steps 3 and 4, because the base jump of step 2 can make the message at the new `next` complete.
9. **Ack.** Set ack pending.

**[PROD-34]** The receiver MUST delete lane state when no data datagram for the lane has arrived for 60 s.

**[PROD-35]** When a transaction makes a destination endpoint inactive on a device, the device MUST delete every receive lane to that endpoint at the commit media time. Later data datagrams to that endpoint get error `not-here`.

### 8.3 Delivery and backpressure

**[PROD-36]** The receiver MUST give ready messages to the product handler one at a time per lane, in sequence order: only the message at `next`, with the lane key, the session, the sequence, the session start flag and the bytes. A message is delivered when the product takes it (Take names the lane key, the session and the sequence). The receiver MUST act on a Take only if it still holds that message at `next` of that session and gave it to the product. Then it MUST add 1 to `next`, empty the slot, clear session start, set ack pending, and give the next message if it is complete (step 8 of [PROD-33]). It MUST ignore any other Take: for example, a late Take after a session change or a base jump deleted the message (steps 1 and 2 of [PROD-33]).

**[PROD-37]** If the product does not take a ready message, the receiver MUST keep it and MUST NOT advance `next`. The sender then stops making progress. If the product does not take the message before the sender gives up, the sender reports `timeout`.

### 8.4 Acks

**[PROD-38]** When ack pending is set, the receiver MUST send one ack before it waits for more input, and clear ack pending. It MAY send one ack for all data datagrams that it processed in one batch. The ack carries the current `next` and one partial entry for each occupied slot.

### 8.5 State table

**[PROD-39]** The receiver MUST implement this state table for each lane key.

| State | Event | Action | Next state |
| --- | --- | --- | --- |
| None | Data datagram | Step 1 of [PROD-33] makes state, then steps 2 to 9. | `Active` |
| None | Cannot make state | Send `no-resources`. | None |
| `Active` | Data datagram, same session | Steps 2 to 9. | `Active` |
| `Active` | Data datagram of an ended session | Drop it (step 1). | `Active` |
| `Active` | Data datagram, other session | Step 1 replaces the state, then steps 2 to 9. | `Active` |
| `Active` | Product takes a ready message | As [PROD-36]. | `Active` |
| `Active` | No data datagram for 60 s | Delete the state. | None |
| `Active` | Destination endpoint becomes inactive | Delete the state. | None |

## 9. Endpoint resolution

### 9.1 Location cache

The sender finds the destination of a lane through the master registry. It keeps the answers in a location cache:

| Field | Type |
| --- | --- |
| endpoint | `endpoint-id` |
| host | `device-id` of the device that hosts the endpoint as active |
| address | `socket-addr`: the path A product channel address of that device (ResolveReply key 2) |
| last use | instant |

**[PROD-40]** To resolve an endpoint, a device MUST send ResolveEndpoint to the master and map the answer as this table shows (04-control-protocol.md, message catalogue). A device MUST have at most one lookup in progress for each endpoint. All lanes that wait for the same endpoint use its result.

| Answer | Lookup result |
| --- | --- |
| ResolveReply | Location found: key 1 (active host) and key 2 (path A product channel address). |
| Error `UNKNOWN_ENDPOINT` | Not found. |
| Any other error, or no response by the end of the request's deadline class | Failed. |

### 9.2 Invalidation

**[PROD-41]** A device MUST remove a location from its cache when:

| Event | Note |
| --- | --- |
| A lane to that endpoint gets error `not-here` for its current session ([PROD-28]), from any address. | The endpoint moved, or the address now belongs to another device. |
| A lane to that endpoint gives up with `timeout`. | The host can be lost. |
| The location has not been used for 60 s. | Keeps the cache small. |
| The device is released. | All entries. |

### 9.3 Resolve again

**[PROD-42]** At the 2nd timeout with no progress, the sender MUST request a new lookup for the destination endpoint and keep its current location until the answer arrives. If the answer gives a different location, the sender MUST update the cache and send all later datagrams of every lane to that endpoint to the new location. This lets lanes follow an endpoint that a client moved (SetActive, 05-authority-and-routing.md section 10) from a lost device to its standby.

The new host has no state for the session. It makes state with `next` = base (section 8.2), so delivery continues with the first message that was not delivered on the old host.

## 10. Namespaces

### 10.1 Registry

| Namespace | Owner | Notes |
| --- | --- | --- |
| 0 | Reserved | Never sent. |
| 1 | Tunnel test | Echo (section 10.2). Used by [10-conformance.md](10-conformance.md) and for field checks. |
| 2 | Lambda | |
| 3 | Entangle | |
| 4 | Coherence | |
| 5 | Observer | |
| 6 to 32 767 | Reserved | Assigned by a change to this table. |
| 32 768 to 65 535 | Private use | For experiments and tools. Never assigned. |

**[PROD-43]** A device MUST NOT send messages in namespace 0. A product MUST NOT ship with a namespace in the private-use range.

**[PROD-44]** A device MUST let a product register one handler for each pair (endpoint that the device hosts, namespace), except namespace 0. The device answers data for a pair with no handler with error `no-handler` (section 4.2).

### 10.2 Echo

**[PROD-45]** A device MUST have an echo handler for namespace 1 on every endpoint that it hosts as active, unless a product registered its own namespace 1 handler for that endpoint ([PROD-44]), for example a test tool that reads echo replies. The echo handler takes each message at once. Lane numbers 0 to 32 767 carry echo requests, and lane numbers 32 768 to 65 535 carry echo replies:

- For a message on lane number n below 32 768, the device MUST send the same bytes in namespace 1 from the destination endpoint back to the source endpoint, on lane number n + 32 768.
- For a message on lane number 32 768 or above, the device MUST NOT send anything.

If the send of an echo is rejected or fails, the device drops the echo. So two devices never echo one message back and forth.

## 11. Sans-IO interface

Tunnel core implements the product channel as one sans-IO state machine per device. It holds all sender lanes, receiver lanes and the location cache. It does no I/O, reads no clock and makes no random numbers by itself.

**[PROD-46]** The state machine MUST take its inputs and give its outputs as follows. Time is a monotonic instant in microseconds that the caller supplies. It is not media time.

| Direction | Item | Fields |
| --- | --- | --- |
| Input | Send | lane key, message bytes, now. Returns a message handle or a reject reason (section 7.2). Handles count from 0 in the order of Send inputs; a rejected Send also uses its number. A Send can start the retransmission timer ([PROD-22]). |
| Input | Datagram | source socket address, UDP payload, now. |
| Input | Lookup result | endpoint, location or not found or failed, now. A found location can retransmit and start timers ([PROD-29]). |
| Input | Endpoint state | endpoint, active or inactive. |
| Input | Take | lane key, session, sequence, now. The product takes the message of a Ready output ([PROD-36]). A Take can start an echo ([PROD-45]). |
| Input | Timer | now. |
| Input | Release | Delete all state (section 3). |
| Output | Transmit | destination socket address, datagram bytes. |
| Output | Lookup | endpoint. The caller sends ResolveEndpoint and returns the result ([PROD-40]) as an input. |
| Output | Delivered | message handle. |
| Output | Failed | message handle, failure reason. |
| Output | Ready | lane key, session, sequence, session start flag, message bytes. |
| Query | Next deadline | The earliest instant at which the caller must give a Timer input, or none. |

**[PROD-47]** For the same inputs, random values and times, the state machine MUST give the same outputs in the same order. The product channel vectors (vectors/README.md) depend on this.

## 12. Security considerations

- The tag proves that the sender holds the system key. It does not prove which device sent the datagram. Any adopted device can send as any endpoint. v0 has no permission checks.
- Sequence numbers stop the replay of datagrams inside the current session. A receiver drops datagrams of the last 4 sessions that a lane replaced, so a delayed datagram of the previous session cannot reset the lane. v0 does not stop the replay of datagrams from an older session: a receiver accepts them as a new session, and the lane then fails until its sender starts a new session. Messages are still delivered at most once per session.
- Control and product datagrams use the same system key. A datagram cannot be valid on both ports: the control envelope is a CBOR array (04-control-protocol.md), and the product envelope is a CBOR map, so step 3 of section 4.2 rejects a control envelope.
- A receiver keeps at most 65 536 bytes of buffer per lane and can refuse new lanes with `no-resources`. It sends nothing in response to datagrams that fail authentication.

**[PROD-48]** Datagrams are not encrypted. A product MUST NOT put secrets in product messages unless it encrypts them itself.
