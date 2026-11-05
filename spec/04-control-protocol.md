# 04 Control protocol

This document defines control datagrams: the layout, the envelope, authentication, request and response rules, retries, the duplicate response cache, chunked transfer, error codes and the message catalogue. [05-authority-and-routing.md](05-authority-and-routing.md) and [06-discovery-and-adoption.md](06-discovery-and-adoption.md) define what the messages do. The schema is [cddl/control.cddl](cddl/control.cddl). Terms are as defined in [README.md](README.md).

## 1. Transport

**[CTL-01]** A device MUST receive control datagrams on its control port (README, Constants: control UDP port). The port MUST be configurable. A device MUST also receive control datagrams on its loopback interface (127.0.0.1, control port); it accepts only CreateSystem there ([06-discovery-and-adoption.md](06-discovery-and-adoption.md), DISC-09). It MUST drop every other datagram from a loopback source address (127.0.0.0/8). A client on the same host sends every other request to the device's path A address.

**[CTL-02]** Control datagrams are UDP over IPv4. A sender MUST mark them with the system's control DSCP (`system-config` key 5; default 0, see [08-network.md](08-network.md)).

**[CTL-03]** A sender MUST send a request to the control port of the destination. A responder MUST send the response to the source address and source port of the request. A client MAY use any source port.

**[CTL-04]** A sender MUST NOT send a control datagram with more than 1400 bytes of UDP payload, including the tag. A receiver MUST drop a datagram that is longer than 1400 bytes.

**[CTL-05]** Control traffic between devices uses path A. A device MUST send and receive control datagrams on its path A interface. If path A fails, control to and from an A/B device stops until path A recovers ([03-redundancy.md](03-redundancy.md), section 6).

## 2. Datagram layout

```
+-----------------------------------------+------------------+
| envelope: one CBOR data item (n bytes)  | tag (16 bytes)   |
+-----------------------------------------+------------------+
                                            present only when
                                            envelope.system != null
```

**[CTL-06]** A control datagram MUST be one CBOR data item, the `envelope`, encoded with the deterministic rules of RFC 8949 section 4.2.1. When `system` is a system ID, exactly 16 tag bytes MUST follow the envelope. When `system` is null, no bytes MUST follow the envelope.

**[CTL-07]** A receiver MUST find the end of the envelope by decoding one CBOR data item. A receiver MUST drop a datagram where the bytes after the envelope are not exactly 16 (system ID present) or 0 (system null).

### 2.1 Envelope

The envelope is a CBOR array of eight elements (`envelope` in control.cddl).

| Index | Field | CBOR type | Meaning |
| --- | --- | --- | --- |
| 0 | version | uint | Control envelope version. 0 in v0. |
| 1 | system | bstr (16) or null | System ID of the sender. Null only for pre-adoption messages (section 3.2). |
| 2 | sender | bstr (8) | Device ID of the sending device, or the client ID of a client. |
| 3 | to | bstr (8) or null | Device ID or client ID of the receiver. See CTL-09. |
| 4 | epoch | uint (32-bit) | See section 2.2. |
| 5 | request | uint (32-bit) | Request ID. A response carries the request ID of the request it answers. |
| 6 | type | uint (16-bit) | Message type (section 7). |
| 7 | body | map | Body for the message type. `{}` when the body is empty. |

**[CTL-08]** A receiver MUST reject an envelope whose version it does not support with Error `UNSUPPORTED_VERSION`, sent as a version 0 envelope with a null system and no tag. It MUST NOT reply when the type is a response type of the v0 registry (section 7): it drops the datagram. So two nodes never answer each other's Errors. The rate limit of CTL-19 applies to these replies.

**[CTL-09]** The sender MUST set `to` to the receiver's device ID (or client ID). It MAY set `to` to null only on a request that is not a master command, when it does not know the receiver's ID (for example Identify, CreateSystem, or a first request to a configured master address). A response carries the sender ID of the request in `to`. A receiver MUST drop a datagram whose `to` is not its own ID, unless `to` is null and the datagram is a request that is not a master command. The tag covers `to`, so a datagram for one device cannot be replayed to another device of the system.

### 2.2 Epoch field

**[CTL-10]** The sender MUST set the epoch field as follows:

| Sender | Epoch value |
| --- | --- |
| Master | Its current epoch (E, [05-authority-and-routing.md](05-authority-and-routing.md) section 3). |
| Device that is not master | Its accepted epoch E_acc ([05-authority-and-routing.md](05-authority-and-routing.md) section 3), 0 if none. |
| Client | The epoch of the last response it got from the master, or 0. |
| Any sender of a pre-adoption message | 0. |

**[CTL-11]** Receivers MUST ignore the epoch field of pre-adoption messages and of client requests. [05-authority-and-routing.md](05-authority-and-routing.md) section "Epoch" defines how devices and the master use the field.

### 2.3 Client ID

**[CTL-12]** A client that is not a device MUST make an 8-byte client ID from a random source. It MUST set bit 1 (locally administered) and clear bit 0 (group) of the first byte. It SHOULD keep the ID for the life of the process. A device that acts as a client MUST use its device ID.

## 3. Authentication

### 3.1 Tag

```
tag = first 16 bytes of HMAC-SHA256(key = system key, message = envelope bytes)
```

**[CTL-13]** The HMAC input MUST be the exact envelope bytes as sent on the wire, from the first byte of the envelope to its last byte. The input MUST NOT include the tag, the UDP header or any other data.

**[CTL-14]** A receiver MUST compute the tag over the envelope bytes as received. It MUST NOT re-encode the envelope before it computes the tag. It MUST compare tags in constant time.

**[CTL-15]** A receiver MUST drop, with no response, a datagram whose system ID is not its own system ID, or whose tag does not match. A device that is unadopted MUST drop every datagram that has a non-null system ID.

### 3.2 Pre-adoption messages

Pre-adoption messages carry a null system ID and no tag. They are not authenticated.

**[CTL-16]** Only these message types MAY carry a null system ID: Identify, IdentifyReply, CreateSystem, CreateSystemReply, AdoptOffer, AdoptAccept, AdoptKey, and Error when it answers one of these requests or reports `UNSUPPORTED_VERSION`. A receiver MUST drop any other message that has a null system ID.

**[CTL-17]** A response to a pre-adoption request MUST carry a null system ID and no tag. Exception: AdoptDone carries the new system ID and a tag (see [06-discovery-and-adoption.md](06-discovery-and-adoption.md), "Adoption").

**[CTL-18]** A response to a request that has a system ID MUST carry the same system ID and a tag.

**[CTL-19]** A device MUST send no more than 20 pre-adoption responses per second in total. It MUST drop pre-adoption requests above that rate.

A product datagram ([07-product-channel.md](07-product-channel.md)) cannot pass step 2 of CTL-20, because its envelope is a CBOR map. A control datagram cannot pass the product receive steps, because its envelope is an array (07 section 12).

## 4. Receive procedure

**[CTL-20]** A receiver MUST process each datagram in this order. "Drop" means discard with no response.

| Step | Check | On failure |
| --- | --- | --- |
| 1 | Length is 1400 bytes or less. | Drop. |
| 2 | One CBOR data item decodes as a definite-length array of 8 elements, and elements 0 to 6 have the types in section 2.1. (An indefinite-length array is never deterministic.) | Drop. |
| 3 | Version is supported. | Error `UNSUPPORTED_VERSION` (CTL-08), or drop if the type is a v0 response type. |
| 4 | Trailing bytes are 16 (system ID) or 0 (null) (CTL-07). | Drop. |
| 5 | Null system: type is in the pre-adoption set (CTL-16), and `to` is valid (CTL-09). | Drop. |
| 6 | System ID: equals own system ID, tag is valid (CTL-15), and `to` is valid (CTL-09). | Drop. |
| 7 | Type is a response type (section 7): it matches a pending request (section 5.3). | Drop. |
| 8 | Type is a request type: look up the duplicate cache (section 6). | Send cached response, or drop if in progress. |
| 9 | Type is known. | Error `UNKNOWN_TYPE`. |
| 10 | Body matches the schema for the type. The envelope is deterministic CBOR. | Error `MALFORMED`. |
| 11 | Every enum value in the body is known. | Error `UNKNOWN_VALUE`. |
| 12 | Role and authority checks (section 5.5). | Error as in section 5.5. |
| 13 | Process the request (05, 06). | Error from the message rules. |

Steps 8 to 13 apply to requests. A receiver never answers a response. For a response that passes step 7, the receiver checks the body as steps 10 and 11 say. If the body fails, the receiver drops the response, and the request stays pending. The Error code is an exception (CTL-48).

If a body breaks the schema and also has an unknown enum value, the receiver MAY reply either `MALFORMED` or `UNKNOWN_VALUE`.

**[CTL-21]** A receiver MUST ignore unknown keys in body maps (README, Conventions).

## 5. Requests and responses

### 5.1 Request IDs

**[CTL-22]** A sender MUST pick a random initial request ID at start-up and add 1 (mod 2^32) for each new request. Request IDs MUST be unique per sender for at least 60 s.

**[CTL-23]** A retry MUST resend the same datagram bytes, with the same request ID.

### 5.2 Retries and deadlines

Each request type has a deadline class (section 7).

| Class | Transmissions (ms after the first) | Request fails at |
| --- | --- | --- |
| short | 0, 50, 100, 200, 400 | 800 ms |
| long | 0, 50, 100, 200, 400, then every 400 ms | 5000 ms |
| none | 0 | 1000 ms (no retry) |

**[CTL-24]** A requester MUST retransmit a request at the times for its class until it gets a matching response. When the request fails, the requester MUST report "no response" to its caller. A failed request is not an error from the destination.

**[CTL-25]** A requester MAY have more than one request pending to the same destination, except where a message rule requires one at a time (Stage chunks, chunked reads).

### 5.3 Response matching

**[CTL-26]** A requester MUST accept a response only if all of these are true:

1. The request ID equals the ID of a pending request.
2. The response type is one of the response types listed for that request type in section 7.
3. The sender ID equals the destination's device ID, when the requester knows it. (For Identify to an address, any sender ID matches.)
4. The source IP address equals the request's destination IP address.
5. The system field fits the request. A response with a null system matches only a pre-adoption request (section 3.2), or is Error `UNSUPPORTED_VERSION`. A response with a system ID passed step 6 of CTL-20, so it is authenticated, and it matches any request.

Because Error `UNSUPPORTED_VERSION` has no tag, a forged one can end a pending request ([06-discovery-and-adoption.md](06-discovery-and-adoption.md) section 10, note 9). v0 accepts this risk.

**[CTL-27]** A requester MUST stop retries for a request when it accepts a response. It MUST drop later responses to the same request.

### 5.4 Error responses

**[CTL-28]** An Error response MUST contain an error code from section 8. It MAY contain a detail string for logs. Implementations MUST NOT make decisions from the detail string.

**[CTL-48]** A requester MUST accept an Error response whose code is not in section 8, and act on it as on `INTERNAL`. Step 11 of CTL-20 does not apply to the Error code. So a responder of a later version can add codes, and the requester does not retry until its deadline. A decode and re-encode of such an Error body keeps the code.

### 5.5 Role and authority checks

[05-authority-and-routing.md](05-authority-and-routing.md) defines the master, the grandmaster and the epoch. These checks use them.

**[CTL-29]** A device MUST accept a "master command" (section 7, column Auth = M) only if the sender is the master that the device accepts (05 ROUTE-09) and the envelope epoch equals the epoch in that master's last valid Announce TLV. Otherwise it MUST reply:

| Condition | Error |
| --- | --- |
| The envelope epoch is lower than the device's E_acc, or the sender is the current grandmaster and its Announce epoch is lower than E_acc (ROUTE-09). | `STALE_EPOCH`, with key 4 = E_acc. |
| Any other case: the sender is not the accepted master (for example a claiming grandmaster, or no grandmaster), or the envelope epoch differs from its Announce epoch. | `WRONG_MASTER`. |

**[CTL-30]** A device MUST accept a "master request" (column Auth = R) only if it is master. Otherwise it MUST reply `NOT_MASTER`. It SHOULD put the current grandmaster's control address in key 3 when it knows it.

## 6. Duplicate response cache

Retries make requests repeat. The cache makes the repeats harmless.

**[CTL-31]** A receiver MUST keep a duplicate cache entry for each request of a type marked "Cache: yes" in section 7. The key is (sender ID, request ID). The value is either "in progress" or the exact response datagram bytes.

**[CTL-32]** When a request arrives whose key is in the cache:

| Entry state | Action |
| --- | --- |
| In progress | Drop the request. |
| Response stored | Resend the stored bytes. Do not process the request again. |

**[CTL-33]** The receiver MUST create the entry as "in progress" before it starts to process the request. It MUST store the response bytes when it sends the response. It MUST keep the entry for 10 s after it sends the response. An entry that stays in progress MUST expire 10 s after the deadline of its class.

**[CTL-34]** A device MUST hold at least 32 cache entries. A master MUST hold at least 256. When the cache is full, the receiver MUST evict the entry with the oldest stored response: the entry that would expire first. If every entry is in progress, the receiver MUST reply `BUSY` and MUST NOT cache that request.

**[CTL-35]** Requests marked "Cache: no" are reads. A receiver MAY process them again on each retry.

## 7. Message type registry

Auth column: **P** pre-adoption (null system, no tag), **T** tagged, **M** master command (tagged, CTL-29), **R** master request (tagged, CTL-30). Deadline is the class from section 5.2.

| Type | Name | Kind | From → to | Auth | Responses | Deadline | Cache | Body defined in |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| 0 | (reserved) | | | | | | | |
| 1 | Ack | response | any | as request | | | | 04 |
| 2 | Error | response | any | as request | | | | 04 |
| 3 | Chunk | response | any | T | | | | 04 |
| 16 | Identify | request | any → device | P | IdentifyReply, Error | short | no | 06 |
| 17 | IdentifyReply | response | device → any | P | | | | 06 |
| 18 | CreateSystem | request | local client → device | P | CreateSystemReply, Error | short | yes | 06 |
| 19 | CreateSystemReply | response | device → local client | P | | | | 06 |
| 20 | AdoptRequest | request | client → master | R | Ack, Error | long | yes | 06 |
| 21 | AdoptOffer | request | master → unadopted device | P | AdoptAccept, Error | short | yes | 06 |
| 22 | AdoptAccept | response | device → master | P | | | | 06 |
| 23 | AdoptKey | request | master → device | P | AdoptDone, Error | short | yes | 06 |
| 24 | AdoptDone | response | device → master | T (new key) | | | | 06 |
| 25 | ReleaseRequest | request | client → master | R | Ack, Error | long | yes | 06 |
| 26 | Release | request | master → device | M | Ack, Error | short | yes | 06 |
| 27 | Register | request | device → master | R | Ack, Error | short | yes | 06 |
| 28 | ReadEndpoints | request | master → device | M | Chunk, Error | short | no | 06 |
| 64 | Status | request | device → master | R | StatusAck, Error | none | no | 05 |
| 65 | StatusAck | response | master → device | T | | | | 05 |
| 66 | Stage | request | master → device | M | StageAck, Error | short | yes | 05 |
| 67 | StageAck | response | device → master | T | | | | 05 |
| 68 | Commit | request | master → device | M | CommitAck, Error | long | yes | 05 |
| 69 | CommitAck | response | device → master | T | | | | 05 |
| 70 | Cancel | request | master → device | M | Ack, Error | short | yes | 05 |
| 71 | ReadTable | request | master → device | M | Chunk, Error | short | no | 05 |
| 73 | ProtectReport (proposed) | request | device → master | R | Ack, Error | short | yes | 03, 05 |
| 74 | ProtectSwitch (proposed) | request | master → device | M | Ack, Error | short | yes | 03, 05 |
| 92 | ProtectSelect (proposed) | request | client → master | R | Ack, Error | short | yes | 05 |
| 93 | SetProtection (proposed) | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 95 | SetRoutePolicy | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 96 | RouteRequest | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 97 | TxnReply | response | master → client | T | | | | 05 |
| 98 | SetActive | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 99 | SetRoles | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 100 | SetSystemConfig | request | client → master | R | TxnReply, Error | long | yes | 05 |
| 101 | Query | request | client → master | R | Chunk, Error | short | no | 05 |
| 102 | ResolveEndpoint | request | device or client → master | R | ResolveReply, Error | short | no | 05 |
| 103 | ResolveReply | response | master → requester | T | | | | 05 |
| 104 | RunPreflight | request | client → master | R | Ack, Error | short | yes | 05, 08 |

Types 4 to 15, 29 to 63, 72 to 94 and 105 to 65535 are reserved. SetRoutePolicy takes type 95, below the other client requests, because a v0 test vector uses type 105 as an unknown type.

> **Proposed amendment (protected flows, not in force).** Types 73, 74, 92 and 93 are assigned as the four rows marked "proposed" above. The reserved types become 4 to 15, 29 to 63, 72, 75 to 91, 94 and 105 to 65535. Types 72 and 94 stay reserved, because the registry unit tests of `tunnel-control` use them as reserved types.

**[CTL-36]** A receiver MUST reply `UNKNOWN_TYPE` to a request with a reserved or unknown type that passes steps 1 to 8 of section 4.

**[CTL-37]** The master applies its own device's changes locally. It MUST NOT send master commands to itself over the network.

## 8. Error codes

| Code | Name | Meaning |
| --- | --- | --- |
| 0 | (reserved) | |
| 1 | `MALFORMED` | Body does not match the schema, or the CBOR is not deterministic. |
| 2 | `UNSUPPORTED_VERSION` | Envelope version is not supported. |
| 3 | `UNKNOWN_TYPE` | Message type is reserved or unknown. |
| 4 | `UNKNOWN_VALUE` | An enum value is unknown. |
| 5 | `NOT_MASTER` | The receiver is not master. Key 3 MAY give the master's control address. |
| 6 | `STALE_EPOCH` | The envelope epoch, or the epoch of the sending grandmaster, is lower than the receiver's accepted epoch E_acc. Key 4 gives E_acc. |
| 7 | `WRONG_MASTER` | The sender is not the current grandmaster, or its epoch does not match. |
| 8 | `BUSY` | The receiver cannot take the request now. The requester MAY send a new request later. |
| 9 | `SNAPSHOT_CHANGED` | The value changed during a chunked read. Restart at offset 0. |
| 10 | `BAD_CHUNK` | Chunk offset or length is wrong. |
| 11 | `TOO_LARGE` | A value is larger than the receiver can hold. |
| 12 | `UNKNOWN_DEVICE` | The device ID is not in the registry. |
| 13 | `UNKNOWN_ENDPOINT` | The endpoint ID is not declared, or has no active host. |
| 14 | `UNKNOWN_FLOW` | The flow ID is not in the device table. |
| 15 | `UNKNOWN_TXN` | No staged transaction has this ID. |
| 16 | `STALE_TXN` | The transaction ID is not higher than the last one this device staged in this epoch, or than the transaction of its committed table in this epoch (05 ROUTE-13). |
| 17 | `BAD_GENERATION` | The generation of a flow half is wrong. |
| 18 | `BAD_REFERENCE` | A channel index is out of range, an endpoint has the wrong kind, an endpoint is not active on the device, a sink channel is mapped twice, a route joins channels of different essences or video streams of different formats, or a system-config value is not allowed (05 ROUTE-67). |
| 19 | `CAPABILITY` | The change needs a capability the device lacks, for example an essence that it does not list. |
| 20 | `LIMIT` | The change exceeds a declared limit, or the link load limit of a device interface (05 section 8.7). |
| 21 | `ENDPOINT_MISMATCH` | Two hosts declare the endpoint with a different kind, essence, channel count or stream formats. |
| 22 | `ADOPTED` | The device is already adopted. |
| 23 | `BAD_STATE` | The message is not valid in the receiver's current state. |
| 24 | `ADOPT_FAILED` | AEAD decryption or a key check failed. |
| 25 | `NOT_LOCAL` | The request is allowed only from the same host. |
| 26 | `TIMEOUT` | A device that the master needed did not respond. Key 2 names it. |
| 27 | `INTERNAL` | Any other failure. |
| 28 | `DENIED` | The route policy refuses a route ([05-authority-and-routing.md](05-authority-and-routing.md) ROUTE-79). |

**[CTL-38]** When the master fails a client request because of a device, it MUST put that device ID in key 2 and the device's error code in key 0 (or `TIMEOUT`).

## 9. Chunked transfer

Some values are larger than one datagram: a device table, the endpoint list, query results and staged changes. Chunked transfer moves the deterministic CBOR encoding of such a value as byte ranges.

**[CTL-39]** The encoded value MUST be the deterministic CBOR encoding of the CDDL rule named for the message. A chunk carries at most 1024 data bytes.

### 9.1 Chunked read (ReadEndpoints, ReadTable, Query)

**[CTL-40]** The reader MUST send its first read with offset 0 and no snapshot. The responder MUST return a Chunk with a snapshot value, the total length, the offset, and `min(1024, total - offset)` data bytes.

**[CTL-41]** The snapshot MUST change whenever the encoded value changes. For a device table and the endpoint list, the device MUST use a counter that it increments on each commit or endpoint change. For a query, the master MUST use a counter that it increments on each change to the data of that query kind.

**[CTL-42]** The reader MUST send each later read with the next offset and the snapshot from the first chunk. It MUST have at most one read pending per value. If the snapshot differs from the responder's current value, the responder MUST reply `SNAPSHOT_CHANGED`, and the reader MUST restart at offset 0. A responder MAY serve a read that has an offset above 0 and no snapshot. The reader MUST check that the snapshot of each chunk equals the snapshot of the first chunk, and restart at offset 0 if it does not.

**[CTL-43]** If the offset is greater than the total length, the responder MUST reply `BAD_CHUNK`. The read is complete when `offset + data length = total`.

**[CTL-44]** A responder MAY re-encode the value for each read. Deterministic encoding makes the bytes the same each time.

### 9.2 Chunked write (Stage)

**[CTL-45]** The master MUST send Stage chunks to one device in offset order, one at a time. It MUST send the next chunk only after it accepts the StageAck for the previous one. Chunks to different devices MAY be in parallel.

**[CTL-46]** A device MUST accept a Stage chunk only if its offset equals the next expected offset for that transaction, and `offset + data length ≤ total`. Otherwise it MUST reply `BAD_CHUNK`. So a chunk with an offset other than 0 for a transaction that the device is not receiving gets `BAD_CHUNK`. A chunk with offset 0 starts a transaction (see 05, "Device states").

**[CTL-47]** If the total length is larger than the device can hold, the device MUST reply `TOO_LARGE` to the first chunk. A device MUST be able to hold a stage-changes value that replaces its full table at its declared limits.

## 10. Message catalogue

Each entry gives the body rule in [cddl/control.cddl](cddl/control.cddl) and the document with the full rules.

### 10.1 Generic

| Message | Body | Rules |
| --- | --- | --- |
| Ack | `ack` | Success with no data. |
| Error | `error` | Section 8. |
| Chunk | `chunk` | Section 9.1. |

### 10.2 Discovery, adoption and registration ([06](06-discovery-and-adoption.md))

| Message | Body | Purpose |
| --- | --- | --- |
| Identify | `identify` | Ask a device for its info, capabilities and adoption state. |
| IdentifyReply | `identify-reply` | Device info, capabilities, adoption state, system ID if adopted. |
| CreateSystem | `create-system` | Make an unadopted master-capable device create a system and become master. Same host only. |
| CreateSystemReply | `create-system-reply` | The new system ID. |
| AdoptRequest | `adopt-request` | A client asks the master to adopt a device at an address. |
| AdoptOffer | `adopt-offer` | Master's ephemeral X25519 public key and the system ID. |
| AdoptAccept | `adopt-accept` | Device's ephemeral X25519 public key. |
| AdoptKey | `adopt-key` | AEAD-encrypted `adopt-secret`: system key, rate, priority2, PTP domain. |
| AdoptDone | `adopt-done` | Proof: tagged with the new system key. |
| ReleaseRequest | `release-request` | A client asks the master to release a device. |
| Release | `release` | Master tells a device to wipe its system key. |
| Register | `register` | Device info, capabilities, addresses, config version, endpoint count, table version. |
| ReadEndpoints | `read-endpoints` | Chunked read of `[* endpoint-decl]`. |

### 10.3 Authority and routing ([05](05-authority-and-routing.md))

| Message | Body | Purpose |
| --- | --- | --- |
| Status | `status` | Liveness and telemetry, every 1 s. |
| StatusAck | `status-ack` | Tells the device whether the master has it registered. |
| Stage | `stage` | One chunk of an encoded `stage-changes`. |
| StageAck | `stage-ack` | Next expected offset. Equals the total when the device has validated and staged the transaction. |
| Commit | `commit` | Apply the staged transaction at media time T. T is a multiple of 24 (TIME-04). A Commit with another T breaks the schema (`MALFORMED`, CTL-20 step 10). |
| CommitAck | `commit-ack` | The swap is done. Says if the Commit was late. |
| Cancel | `cancel` | Discard a staged transaction. |
| ReadTable | `read-table` | Chunked read of the `device-table`. |
| RouteRequest | `route-request` | Add or remove route ranges, as one transaction. |
| TxnReply | `txn-reply` | Transaction ID and commit time, or 0 and 0 when nothing changed. The largest hardware-class latency budget when it is above the system latency ([08-network.md](08-network.md) NET-21). |
| SetActive | `set-active` | Make a device the active host of an endpoint. |
| SetRoles | `set-roles` | Hand over the master role, name the backup, set priority2. |
| SetSystemConfig | `set-system-config` | Replace the system configuration. |
| SetRoutePolicy | `set-route-policy` | Replace the route policy, or remove it (05 section 8.6). |
| Query | `query` | Chunked read of system, devices, endpoints, routes, flows, telemetry, preflight results or the route policy. |
| ResolveEndpoint | `resolve-endpoint` | Find the active host and product channel address of an endpoint. Used by [07-product-channel.md](07-product-channel.md). |
| ResolveReply | `resolve-reply` | Active host device ID and product channel addresses. |
| RunPreflight | `run-preflight` | Start a network preflight run ([08-network.md](08-network.md) section 10). |

### 10.4 Protected flows (proposed) ([03](03-redundancy.md) section 9, [05](05-authority-and-routing.md) section 8.8)

> **Proposed, not in force.** Part of the [protected flows proposal](../plans/2026-11-05-tunnel-protected-flows-proposal.html).

| Message | Body | Purpose |
| --- | --- | --- |
| ProtectReport | `protect-report` | A receiver tells the master that it cut a protected group to the backup by itself. |
| ProtectSwitch | `protect-switch` | The master tells a receiver or a sender of a protected group which side to play. Not a transaction. |
| ProtectSelect | `protect-select` | An operator command: return a group to the main, or switch it to the backup. |
| SetProtection | `set-protection` | Replace the protected groups, as one transaction. |

**[CTL-49]** *Proposed.* ProtectSwitch is a master command (CTL-29), but it is not part of a transaction. A device MUST process it in every state of [05](05-authority-and-routing.md) ROUTE-51, also in COMMIT_WAIT. It MUST NOT reply `BUSY` to it because a transaction is in progress.

## 11. Constants

| Name | Value |
| --- | --- |
| Maximum control datagram | 1400 bytes of UDP payload, tag included |
| Tag | HMAC-SHA256 truncated to 16 bytes |
| Maximum chunk data | 1024 bytes |
| Retry times, short and long | 50, 100, 200, 400 ms after the first transmission |
| Long class retry interval after 400 ms | 400 ms |
| Deadline: short, long, none | 800 ms, 5000 ms, 1000 ms |
| Duplicate cache hold time | 10 s after the response |
| Duplicate cache size | 32 entries (device), 256 entries (master), minimum |
| Pre-adoption response rate limit | 20 per second per device |
