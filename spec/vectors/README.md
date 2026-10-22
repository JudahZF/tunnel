# Test vectors

Status: **draft 0.1**, 2 October 2026.

Tunnel core generates the test vectors. Rust implementations check them through Tunnel core's own tests. Other implementations, such as the Qubit 2 RTL, read the files. [10-conformance.md](../10-conformance.md) says which implementations must pass which sets (CT-VEC-01).

## 1. Files

Each vector set is one JSON file in this directory, named `<set>.json`. Section 3 lists the sets.

**[VEC-01]** The vector generator in Tunnel core MUST write every file in this directory except this README. A check in continuous integration MUST fail when a committed file differs from the generator output.

**[VEC-02]** The generator MUST write UTF-8 JSON (RFC 8259) with LF line ends, two-space indents, and object keys in the order that this document gives. So a change to a vector shows as a small diff.

## 2. Format

```json
{
  "format": "tunnel-vectors",
  "format_version": 0,
  "set": "media-header",
  "spec_version": "0.1",
  "generator": "tunnel-core 0.1.0",
  "vectors": [
    {
      "name": "encode-max-generation",
      "description": "Path A, generation 65535, flow 7, timestamp 96000.",
      "op": "encode",
      "inputs": {
        "version": 0,
        "type": 0,
        "path": "a",
        "generation": 65535,
        "flow_id": 7,
        "timestamp": 96000
      },
      "expected": {
        "header_hex": "0000ffff000000070000000000017700"
      }
    }
  ]
}
```

| Key | Type | Meaning |
| --- | --- | --- |
| `format` | string | Always `tunnel-vectors`. |
| `format_version` | integer | 0 for this document. |
| `set` | string | The set name. Equals the file name without `.json`. |
| `spec_version` | string | The version of this specification that the vectors follow. |
| `generator` | string | The generator name and version. |
| `vectors` | array | The vectors. |
| `name` | string | Unique in the set. Lower-case words joined by `-`. |
| `description` | string | One or two sentences: what the vector checks. |
| `op` | string | The operation under test. Each set defines its operations. |
| `inputs` | object | Every input of the operation. |
| `expected` | object | The expected output, or `{"error": "<code>"}`. |

### 2.1 Value rules

**[VEC-03]** A byte string MUST be a JSON string of lower-case hex digits with no separators. Its key MUST end in `_hex`. An empty byte string is `""`.

**[VEC-04]** An integer MUST be a JSON number with no fraction and no exponent. Values go up to 2^64 − 1. A reader MUST parse integers exactly, not as floating point.

**[VEC-05]** An IPv4 socket address MUST be a string `"a.b.c.d:port"`. An IPv4 subnet MUST be a string `"a.b.c.d/len"`.

**[VEC-06]** A key that ends in `_edn` holds CBOR diagnostic notation (RFC 8949 section 8) of a byte string in the same object. It is for people only. A reader MUST NOT use it to compute a result.

**[VEC-07]** Every CBOR byte string in `expected` MUST use the deterministic encoding of RFC 8949 section 4.2.1.

**[VEC-08]** `inputs` MUST hold every value that the operation needs, including keys, ephemeral private keys, session IDs, nonces and times. No vector depends on a random source or a clock.

**[VEC-09]** A negative vector has `expected` equal to `{"error": "<code>"}`, with a code from the set's error list in section 3. An implementation passes it when it rejects the input for that reason. If the implementation cannot tell reasons apart, it passes when it rejects the input.

### 2.2 Names are stable

**[VEC-10]** The generator MUST NOT reuse a vector name for different inputs or outputs. When a vector must change because the specification changed, it gets a new name, and `spec_version` changes.

### 2.3 Readers

**[VEC-11]** A reader MUST reject a file whose `format` is not `tunnel-vectors` or whose `format_version` it does not know. It MUST ignore unknown keys in the file object, in vector objects and in `inputs`. It MUST run every vector in each set that it claims, and fail the set when one vector fails.

## 3. Vector sets

**[VEC-12]** The generator MUST make the sets in this section, with at least the cases in the "Must include" column.

| Set | Source | Used by RTL |
| --- | --- | --- |
| `media-header` | 01-wire-format.md | Yes |
| `payload-packing` | 01-wire-format.md, 10-conformance.md (test pattern) | Yes |
| `media-time` | 02-timing.md | Yes |
| `announce-tlv` | 02-timing.md | No (the A9 handles it) |
| `control-envelope` | 04-control-protocol.md, cddl/control.cddl | No |
| `adoption` | 06-discovery-and-adoption.md | No |
| `product-channel` | 07-product-channel.md, cddl/product.cddl | No |
| `flow-building` | 05-authority-and-routing.md | No |
| `ab-merge` | 03-redundancy.md | Yes |

### 3.1 `media-header`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `encode` | `version`, `type`, `path` (`"a"` or `"b"`), `generation`, `flow_id`, `timestamp` | `header_hex` (16 bytes) | Path A and B; generation 0 and 65535; flow ID 1 and 2^32 − 1; timestamp 0 and 2^64 − 1. |
| `decode` | `header_hex` | The `encode` inputs, or an error | Each `encode` case; each error. |

Errors: `short` (fewer than 16 bytes), `version`, `type`, `flow-id` (flow ID 0), and any other check that 01 defines.

### 3.2 `payload-packing`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `pack` | `packet_time`, `channels`, `samples`: an array of `packet_time` rows, each an array of `channels` signed integers from −8 388 608 to 8 388 607 | `payload_hex` | Each packet time; 1 channel; the frame rule limit; the extreme sample values. |
| `unpack` | `packet_time`, `channels`, `payload_hex` | `samples`, or an error | Each `pack` case; a payload one byte short and one byte long. |
| `pattern` | `source_channels` (the source channel index at each flow position), `timestamp`, `packet_time` | `payload_hex` filled with the test pattern *v*(*c*, *t*) of 10-conformance.md section 2.4 | Timestamps that wrap the low 16 bits; channel indices above 255. |

Errors: `length`.

### 3.3 `media-time`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `from-ptp` | `seconds` (48-bit), `nanoseconds`, `rate` | `media_time`, or an error | Both rates; times at, just before and just after a sample boundary; the largest PTP time at each rate (at 96 kHz: error `overflow`); `nanoseconds` = 10^9 (error `range`). |
| `to-ptp` | `media_time`, `rate` | `seconds`, `nanoseconds`, or an error | Both rates; a media time that is not a whole number of nanoseconds; m = 2^48 × 48 000 at 48 kHz (error `overflow`); m = 2^64 − 1 at 96 kHz. |

The rounding rules and the limits come from 02 section 2.3 (TIME-02).

Errors: `overflow` (the result does not fit its field: a media time above 2^64 − 1, or seconds above 2^48 − 1), `range` (an input is out of range: `seconds` above 2^48 − 1, or `nanoseconds` above 999 999 999).

### 3.4 `announce-tlv`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `seal` | `system_key_hex`; every Announce header and body field that 02 defines, with the IEEE 1588 field name in snake case; `system_id_hex`, `epoch`, `established` (TLV flags bit 0), `control_addrs` (array of socket addresses) | `tlv_hex`, `hmac_hex`, `announce_hex` (the whole PTP message) | One and two control addresses; epoch 1 and 2^32 − 1; each priority1 value of the Tunnel priority scheme. |
| `verify` | `system_key_hex`, `system_id_hex`, `announce_hex` | `system_id_hex`, `epoch`, `established`, `control_addrs`, or an error | Each `seal` case; each error. |

Errors: `no-tlv`, `system` (another system ID), `hmac`, `organization` (another organizationId), `length`.

### 3.5 `control-envelope`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `seal` | `system_key_hex` or `null`; `system_id_hex` or `null`; `sender_hex`; `to_hex` or `null`; `epoch`; `request_id`; `message_type`; `body_hex` (CBOR) | `envelope_hex`, `tag_hex` (absent when there is no key), `datagram_hex` | A tagged message; a pre-adoption message with a null system ID and no tag; a client sender; a request with a null `to`. |
| `open` | `system_key_hex` and `system_id_hex` (both `null` for an unadopted receiver), `own_id_hex`, `datagram_hex` | The `seal` inputs, or an error | Each `seal` case; each error; a master command addressed to another device; a master command with a null `to`. |
| `roundtrip` | `message_type`, `body_hex` (and `body_edn`) | `body_hex` after decode and deterministic re-encode, or an error | At least one valid body for every message type in cddl/control.cddl; a body with an unknown map key (expected: the same body without the key); a body with an unknown enum value; a `system-config` with key 7 = false (expected: the same body without key 7); an Error body with a code that is not in 04 section 8 (expected: the same body, CTL-48); a Commit whose T is not a multiple of 24 (error `cbor`); a body with an unknown `message_type` (error `unknown-type`); a SetRoutePolicy with a route policy that has endpoint and device grants, one with an empty policy, and one with null; a route policy that breaks ROUTE-77 (error `cbor`). |

Errors, with the rule that each one names:

| Error | Rule |
| --- | --- |
| `size` | CTL-04: more than 1400 bytes. |
| `cbor` | CTL-20 step 2 (the envelope is not one definite-length array of 8 elements with the right types), or step 10 (the body breaks the schema, or the CBOR is not deterministic). |
| `version` | CTL-08: the version is not 0. |
| `trailing` | CTL-07: the bytes after the envelope are not exactly 16 (system ID) or 0 (null system). |
| `pre-adoption` | CTL-16: a null system ID on a type that is not in the pre-adoption set. |
| `system` | CTL-15: another system ID, or a non-null system ID at an unadopted receiver (`system_key_hex` and `system_id_hex` null in `open`). |
| `tag` | CTL-15: the tag does not match. |
| `to` | CTL-09: `to` is not the receiver's ID, or is null where 04 does not allow it. |
| `unknown-type` | CTL-20 step 9. |
| `enum` | CTL-20 step 11: an unknown enum value (README, Conventions). |

A vector body has at most one fault, so the expected error is unique (CTL-20).

### 3.6 `adoption`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `exchange` | `master_private_hex`, `device_private_hex` (X25519, 32 bytes each), `system_id_hex`, `master_id_hex` and `device_id_hex` (the device IDs in the AAD, 8 bytes each), and `secret`: the fields of `adopt-secret` in cddl/control.cddl (`system_key_hex`, `sample_rate`, `priority2`, `domain`). The nonce is fixed (06 section 6.5). | `master_public_hex`, `device_public_hex`, `shared_secret_hex`, `derived_key_hex` (HKDF-SHA256, salt = system ID, info = `tunnel adopt v0`), `aad_hex` (the 96-byte AAD of 06 section 6.5), `adopt_secret_hex` (the CBOR plaintext), `adopt_key_hex` (ciphertext and tag, the AdoptKey body key 0) | Both rates; two different key pairs. |
| `agree` | `private_hex`, `public_hex` (X25519, 32 bytes each) | `shared_secret_hex`, or an error | A valid pair; a low-order public key that gives an all-zero shared secret (error `contributory`). |
| `open-key` | `derived_key_hex`, `aad_hex`, `adopt_key_hex` | `secret`, or an error | Each `exchange` case; a changed ciphertext byte; a changed tag byte; a changed AAD byte; a plaintext that is not a valid `adopt-secret` (error `cbor`). |

Errors: `aead` (the AEAD tag does not verify), `cbor` (the plaintext does not decode as `adopt-secret`, DISC-28), `contributory` (the X25519 shared secret is all zero, DISC-26).

### 3.7 `product-channel`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `fragment` | `system_key_hex`, `system_id_hex`, `sender_hex`, `source_hex`, `destination_hex`, `namespace`, `lane`, `session`, `sequence`, `base`, `message_hex` | `datagrams_hex`: the data datagrams in fragment order | Message lengths 0, 1, 1 024, 1 025 and 65 536; sequence and base at 2^64 − 2, the largest sequence that is used (07 section 2). |
| `ack` | The envelope inputs of `fragment`, `session`, `next`, `partial` (array of `[sequence, received]`) | `datagram_hex` | No partial entries; 8 partial entries with every bit map set. |
| `trace` | `role` (`"sender"` or `"receiver"`), `system_key_hex`, `system_id_hex`, `device_hex`, `active_endpoints_hex`, `handlers` (array of `[endpoint_hex, namespace]`), `random` (array of 64-bit values, used in order for session IDs), `queue_limit` (messages one sender lane queues before `queue-full`; PROD-21), `events` | `outputs` | Loss, reorder and duplicates; every timeout to give-up; each error code; `not-here` with relocation; a session change; a datagram of the previous session after a session change (dropped); a base jump; backpressure; each reject reason; a late `take` after a base jump (ignored); an echo request and an echo reply in namespace 1. |

`events` is an array of objects in time order. Each has `at_us` (the monotonic time in microseconds) and one of: `send` (`lane`, `message_hex`), `datagram` (`from`, `datagram_hex`), `lookup_result` (`endpoint_hex`, and `location` or `"not-found"` or `"failed"`), `endpoint_state` (`endpoint_hex`, `active`), `take` (`lane`, `session`, `sequence`), `timer`, `release`. `at_us` is the `now` of every input that has one (07 PROD-46). `outputs` is an array of the outputs that the state machine gives after each event, in order: `transmit` (`to`, `datagram_hex`), `lookup` (`endpoint_hex`), `delivered` (`handle`), `failed` (`handle`, `reason`), `rejected` (`handle`, `reason`: a reject reason of PROD-21), `ready` (`lane`, `session`, `sequence`, `session_start`, `message_hex`), each with the index of the event that caused it. A `lane` is an object with `source_hex`, `destination_hex`, `namespace` and `lane`. A `location` is an object with `device_hex` and `addr`. Message handles count from 0 in the order of `send` events: every `send` event takes the next handle, also one that gets `rejected`. Namespace 1 has the echo handler of PROD-45 on every active endpoint, unless `handlers` lists that endpoint with namespace 1.

### 3.8 `flow-building`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `build` | `rate`; `master_hex` (one of the devices); `system_config` (`latency_hardware`, `latency_host`, `multicast_range`); `devices` (each: `device_hex`, `addr`, `subnet`, optional `addr_b` and `subnet_b`, `capabilities`, `endpoints`); `routes` (each: `[source_endpoint_hex, source_channel, sink_endpoint_hex, sink_channel]`); `allocator` (`next_flow_id`, `reserved_flow_ids`: array of flow IDs in use, `reserved_groups`: array of IPv4 addresses in use) | `tables`: for each device, `device_hex`, `tx_hex` and `rx_hex` (with `tx_edn` and `rx_edn`): the CBOR arrays `[* flow-tx]` and `[* flow-rx]` of the device, in ascending flow ID order, as `device-table` keys 1 and 2 encode them (ROUTE-73); or an error | One receiver (unicast); two receivers with the same channel set (multicast); receivers with different sets; mixed classes; a host-class master with two hardware-class devices (host-class flow); two hardware-class devices in different subnets (host-class unicast flow); a flow above the frame rule limit (split); receivers in two subnets (unicast); a capability that excludes the default packet time; a route that exceeds a device's flow limit. |

`addr` is the device's path A media socket address: its path A interface address and its media port. `subnet` is its path A subnet. `addr_b` (an IPv4 address with no port; the media port is the same) and `subnet_b` describe the path B interface, and are present only when the device has one. `capabilities` is an object with `class` (`"hardware"` or `"host"`), `master_capable`, `rates`, `packet_times`, `max_tx_flows`, `max_rx_flows`, `ab` and `max_unicast_destinations`. Each endpoint is an object with `id_hex`, `kind` (`"source"` or `"sink"`) and `channels`. Every endpoint is active on the device that lists it, and no two devices list the same endpoint. A vector starts with no current flows, so every planned flow is new (05 section 8.5). Control and product ports, the table version, the clock role and the active endpoints do not affect flow building, so the vector leaves them out.

Errors: `capacity` (`LIMIT`: a device limit is exceeded (ROUTE-46), or no flow ID or multicast group is free (ROUTE-44, ROUTE-45)), `capability` (`CAPABILITY`: no packet time fits (ROUTE-37), or a sender with unicast receivers declares 0 unicast destinations (ROUTE-36)), `unknown-endpoint` and `bad-reference` (ROUTE-35 step 1).

### 3.9 `ab-merge`

| Op | Inputs | Expected | Must include |
| --- | --- | --- | --- |
| `merge` | `rate`, `packet_time`, `channels`, `declared_latency`, `start` and `end` (flow sample times, see below), `arrivals` (each: `path`, `timestamp`, `arrival_ns` as PTP time in nanoseconds, `payload_hex`) | `output_hex` (the presented samples of flow samples `start` to `end` − 1, in payload format) and `counters` (`received`, `late`, `lost`, `duplicate` as 03 and 05 define them) | A only; B only; both with B first; alternate losses; a copy after its deadline on one path; losses on both paths; losses on both paths of the first slots (not counted lost, TIME-47). |

The receiver of a `merge` vector has one RX flow with the identity map (position p to sink channel p) and generation 0. `path` is both the path bit and the interface that the copy arrives on. The run is:

1. `start` and `end` are flow sample times (media timestamps), not presentation times. Row t of `output_hex` is what the receiver presents for flow sample t, at instant(t + `declared_latency`).
2. The receiver takes the copies in `arrival_ns` order; copies with equal `arrival_ns` in their order in `arrivals`. A copy that arrives at the same instant as a presentation comes before it, because a copy that arrives at its deadline is in time.
3. After the last presentation, time moves to instant(`end` + 2 × `declared_latency`). A slot with timestamp t0 is decided just after instant(t0 + 2 × `declared_latency`) (TIME-47), so every slot before `end` has its lost decision, and no later slot has one. Copies with timestamps outside `start` to `end` − 1 still count in `counters`.
4. Lost counting starts at the first accepted copy (TIME-47). So slots before it, lost on both paths, are not counted lost.

The deadline in these vectors is instant(*timestamp* + *declared_latency*): the deadline of TIME-43 (02-timing.md section 9.3) with a fixed internal time D of 0. A receiver with a non-zero fixed internal time (09-device-profiles.md, [PROF-12] and [PROF-15]) subtracts it in its own tests.
