# 06 Discovery and adoption

This document defines how devices and clients find each other, how a device registers with the master, how a system is created, how the master adopts and releases a device, and what is and is not authenticated. Message layouts are in [04-control-protocol.md](04-control-protocol.md) and [cddl/control.cddl](cddl/control.cddl). Master behaviour is in [05-authority-and-routing.md](05-authority-and-routing.md). Terms are as defined in [README.md](README.md).

## 1. mDNS and DNS-SD

**[DISC-01]** Every device MUST advertise one DNS-SD service instance (RFC 6763) with mDNS (RFC 6762) on its path A link. The service type is `_tunnel._udp` and the port is the device's control port.

**[DISC-02]** The instance name MUST be the device name (`device-info` key 0). On a name conflict, the device MUST rename the instance as RFC 6762 section 9 requires. The instance name is a label only; the `id` key identifies the device.

**[DISC-03]** The TXT record MUST hold these keys. Values are ASCII. Hex is lowercase with no separators.

| Key | Value | Present |
| --- | --- | --- |
| `txtvers` | `0` | Always. |
| `id` | Device ID, 16 hex digits. | Always. |
| `st` | `u` unadopted, `a` adopted. | Always. |
| `sys` | System ID, 32 hex digits. | When adopted. |
| `cls` | `hw` hardware class, `host` host class. | Always. |
| `mc` | `1` master-capable, else `0`. | Always. |
| `m` | `1` if the device is the master now, else `0`. | When adopted. |
| `model` | Model, as in `device-info` key 1. | Always. |

**[DISC-04]** A device MUST update its TXT record within 1 s when a value changes. Receivers MUST ignore unknown TXT keys.

**[DISC-05]** A client on the master's link SHOULD find the master by browsing `_tunnel._udp` for an instance with its `sys` and `m=1`. A client MUST NOT trust TXT values for any security decision. The HMAC on control messages proves the master.

mDNS does not cross routers. Section 5 covers routed subnets.

## 2. Identify

**[DISC-06]** Every device, adopted or not, MUST answer Identify with IdentifyReply: its device info, capabilities, adoption state, and system ID when adopted. Identify and IdentifyReply are pre-adoption messages (null system, no tag). The rate limit in CTL-19 applies.

## 3. Unadopted devices

**[DISC-07]** An unadopted device MUST:

- advertise mDNS with `st=u` (DISC-03);
- answer Identify, AdoptOffer, AdoptKey, and CreateSystem (section 4);
- drop every datagram with a non-null system ID (CTL-15);
- have an empty table, and send and receive no media;
- send no PTP messages.

**[DISC-08]** An unadopted device MUST keep its device ID across reboots.

## 4. System creation

A system starts on one unadopted, master-capable device.

**[DISC-09]** A device MUST accept CreateSystem only from a loopback source address (127.0.0.0/8). Otherwise it MUST reply `NOT_LOCAL`. A product MAY offer system creation in its own local user interface; it then MUST do the same steps as for CreateSystem.

**[DISC-10]** On CreateSystem, the device MUST check, in this order: it is unadopted (`ADOPTED`), it is master-capable (`CAPABILITY`), and it supports the sample rate (`CAPABILITY`). It MUST then:

1. Make a system ID: 16 random bytes, formatted as a UUIDv4 (RFC 9562).
2. Make a system key: 32 random bytes.
3. Set the PTP domainNumber to the request's key 1, or the default in [02-timing.md](02-timing.md).
4. Set priority2 = 128, an empty table, and the default `system-config` for the rate (ROUTE-40, [08-network.md](08-network.md) section 3).
5. Store all of these persistently.
6. Reply CreateSystemReply with the system ID.
7. Enter the master state at once with epoch 1 ([02-timing.md](02-timing.md) section 7.4, row 2: priority1 = 1, E_s = 1), and start authority (05 ROUTE-15, which stores `E_acc` = 1).

No other device has the system key, so there is no election.

**[DISC-11]** All random values in this document MUST come from a cryptographically secure random number generator.

## 5. Master address in routed subnets

**[DISC-12]** A device MUST store a list of up to 4 configured master control addresses (`socket-addr`). The operator sets the list by a local, product-defined method. The list MAY be empty.

**[DISC-13]** A device MUST store the control address of the last master it accepted. After adoption, this is the source address of the AdoptOffer.

**[DISC-14]** A device MUST pick the destination of Register in this order:

1. If it has a current grandmaster (05 ROUTE-09): the first control address in the grandmaster's Announce TLV ([02-timing.md](02-timing.md)) that is in the device's path A subnet, else the first address in the TLV.
2. Else: the stored last master address, then each configured master address, in list order.

**[DISC-15]** When Register gets `NOT_MASTER` with key 3, the device MUST send Register to that address next. A master-capable device that is not master MUST put the current master's address in key 3 when it knows it (CTL-30).

**[DISC-16]** A client in another subnet MUST be configured with a master control address. An unadopted device in another subnet is adopted by its address: the operator enters it in the client, and the client sends AdoptRequest with it.

## 6. Adoption

### 6.1 Sequence

```
Client                  Master                              Device (unadopted)
  | AdoptRequest(id, addr) |                                     |
  |----------------------->| Identify                            |
  |                        |------------------------------------>|
  |                        |              IdentifyReply (st = u) |
  |                        |<------------------------------------|
  |                        | AdoptOffer(system ID, pub_M)        |
  |                        |------------------------------------>|
  |                        |               AdoptAccept(pub_D)    |
  |                        |<------------------------------------|
  |                        | AdoptKey(AEAD(adopt-secret))        |
  |                        |------------------------------------>|
  |                        |      AdoptDone (tagged, new key)    |
  |                        |<------------------------------------|
  |                   Ack  |                                     |
  |<-----------------------|          ... Register, Status ...   |
```

**[DISC-17]** The operator MUST confirm the device in a client before the client sends AdoptRequest. The client SHOULD show the device ID, name and model from TXT or IdentifyReply.

### 6.2 Master

**[DISC-18]** The master MUST process AdoptRequest as a long request (04, section 5.2) and reply after adoption ends: Ack on success, Error on failure. It MUST run these steps and stop at the first failure:

| Step | Action | Failure |
| --- | --- | --- |
| 1 | Send Identify to the address. Check the reply's sender ID equals the requested device ID, the state is unadopted, and the capabilities list the system rate. | `UNKNOWN_DEVICE`, `ADOPTED`, `CAPABILITY`, or `TIMEOUT` |
| 2 | Make an ephemeral X25519 key pair (`priv_M`, `pub_M`). Send AdoptOffer `{0: system ID, 1: pub_M}`. | Device Error, or `TIMEOUT` |
| 3 | On AdoptAccept `{0: pub_D}`: derive K (6.4). Encrypt `adopt-secret` (6.5). Send AdoptKey. | `ADOPT_FAILED`, device Error, or `TIMEOUT` |
| 4 | On AdoptDone: check its tag with the system key (CTL-14). Add the device to the registry with state `adopting`. | `ADOPT_FAILED` if the tag is bad, or `TIMEOUT` |

**[DISC-19]** The master MUST set `adopt-secret` key 2 (priority2) to 128, and key 3 to the system's PTP domainNumber. A client changes priority2 later with SetRoles key 2.

**[DISC-20]** The master MUST wipe `priv_M`, the shared secret and K when adoption ends.

**[DISC-21]** When the adopted device registers, the master MUST set its state to `online` and run a transaction that writes the system config (`[6, system-config]`) to it. When the system has a route policy, the same transaction writes it too (`[7, route-policy]`, 05 ROUTE-81).

### 6.3 Device

**[DISC-22]** A device MUST handle adoption messages as this table shows.

| State | Event | Action | Next |
| --- | --- | --- | --- |
| UNADOPTED | AdoptOffer | Make an ephemeral X25519 key pair (`priv_D`, `pub_D`). Derive K (6.4). Reply AdoptAccept `{0: pub_D}`. Start the adoption timer (10 s). | OFFERED |
| OFFERED | AdoptOffer with the same (sender, request ID) as the current offer | Reply the same AdoptAccept again (same `pub_D`). | OFFERED |
| OFFERED | AdoptOffer with another (sender, request ID) | Reply `BUSY`. | OFFERED |
| OFFERED | CreateSystem | Reply `BUSY`, so that the adoption in progress is not cut off. | OFFERED |
| OFFERED | AdoptKey | Decrypt (6.5). On failure: reply `ADOPT_FAILED`, wipe keys. If the rate is not supported: reply `CAPABILITY`, wipe keys. Else store the system state (DISC-23), then reply AdoptDone. | ADOPTED, or UNADOPTED on failure |
| OFFERED | Adoption timer expires | Wipe `priv_D`, the shared secret and K. | UNADOPTED |
| UNADOPTED | AdoptKey | Reply `BAD_STATE`. | UNADOPTED |
| ADOPTED | AdoptOffer, AdoptKey or CreateSystem | Reply `ADOPTED`. | ADOPTED |

Retries of AdoptOffer and AdoptKey get the cached response (CTL-32), so a retry never makes a new key pair. The OFFERED row for the same (sender, request ID) covers a retry that arrives after its cache entry has expired.

**[DISC-23]** Before it sends AdoptDone, the device MUST store persistently: system ID (from AdoptOffer), system key, sample rate, priority2 and PTP domainNumber (from `adopt-secret`), `E_s` = 0, `E_acc` = 0, an empty table, the default `system-config` for the rate (ROUTE-40, [08-network.md](08-network.md) section 3), and the AdoptOffer source address as the last master address (DISC-13).

**[DISC-24]** AdoptDone MUST carry: system = the new system ID, sender = device ID, to = the master's device ID, epoch = 0, request ID = the AdoptKey request ID, type 24, body `{}`, and a tag made with the new system key. This proves the device holds the key.

**[DISC-25]** After AdoptDone, the device MUST wipe `priv_D`, the shared secret and K, set TXT `st=a`, `sys`, and `m=0`, and enter the listening state ([02-timing.md](02-timing.md) section 7.4, row 1) with priority1 = 128 (255 if not master-capable).

### 6.4 Key derivation

```
shared = X25519(own private key, peer public key)            ; RFC 7748, 32 bytes
K      = HKDF-SHA256(                                        ; RFC 5869, 32 bytes
                     salt = system ID,                       ; 16 bytes
                     IKM  = shared,                          ; 32 bytes
                     info = "tunnel adopt v0",               ; 15 ASCII bytes, no terminator
                     L    = 32)
```

**[DISC-26]** Each side MUST make a new ephemeral key pair for each adoption and MUST NOT store it persistently. Each side MUST reject an all-zero `shared` value with `ADOPT_FAILED` (RFC 7748 section 6.1).

### 6.5 Key transport

```
plaintext  = deterministic CBOR of adopt-secret
             { 0: system key (32 bytes), 1: sample rate, 2: priority2, 3: PTP domainNumber }
nonce      = 12 zero bytes
AAD        = system ID (16) || master device ID (8) || device ID (8) || pub_M (32) || pub_D (32)
ciphertext = ChaCha20-Poly1305-Encrypt(key = K, nonce, AAD, plaintext)    ; RFC 8439
AdoptKey   = { 0: ciphertext || 16-byte Poly1305 tag }
```

`||` is concatenation. The AAD is 96 bytes. The master device ID is the AdoptOffer envelope sender. The device ID is the AdoptAccept envelope sender.

**[DISC-27]** The master MUST encrypt, and the device MUST decrypt, with exactly these inputs. The all-zero nonce is safe because K is new for each adoption and encrypts one message. A retry of AdoptKey MUST resend the same bytes.

**[DISC-28]** The device MUST check that `adopt-secret` decodes and matches the schema. Otherwise it MUST reply `ADOPT_FAILED`.

## 7. Registration

**[DISC-29]** An adopted device MUST send Register to the master (destination per DISC-14) when:

- it accepts a new master or epoch (ROUTE-10);
- it selects an established grandmaster whose epoch is below its `E_acc` (ROUTE-09);
- StatusAck has key 0 = false (ROUTE-64);
- its config version changes.

**[DISC-30]** Register MUST carry the device info, capabilities, addresses (path A interface, path B interface if present, control, media and product ports, and the video port when capabilities key 8 lists video), config version, number of declared endpoints, and table version. Capabilities key 8 lists the essences that the device supports, and always lists audio. Key 9 gives the link rate of each interface, for link admission ([05-authority-and-routing.md](05-authority-and-routing.md) section 8.7).

**[DISC-31]** The device MUST set its config version to a random value at boot. It MUST add 1 (mod 2^32) each time its device info, capabilities, addresses or endpoint declarations change.

**[DISC-32]** If Register fails (no response), the device MUST send a new Register 1 s later, and repeat until it succeeds or its accepted master changes.

**[DISC-33]** The master MUST reply Ack to a valid Register, then read the endpoint list (ROUTE-55) and reconcile when needed (ROUTE-28). The master MUST reply `CAPABILITY` if the capabilities do not list the system rate, if capabilities key 8 does not list audio, or if key 8 lists video and the addresses have no video port (`device-addresses` key 5).

**[DISC-37]** A device MUST declare `endpoint-decl` key 5 for each endpoint that is not audio, and key 6 for each video endpoint, with one format per stream. When the master reads an endpoint list (ReadEndpoints), it MUST:

- treat a video endpoint as not declared when key 6 is absent or its length differs from the channel count;
- ignore key 6 on an endpoint that is not video;
- keep in the registry an endpoint whose essence the device does not list in capabilities key 8. Query endpoints shows it. Routes to and from it get `CAPABILITY` (ROUTE-35), and SetActive to that device gets `CAPABILITY` (ROUTE-58).

## 8. Release

**[DISC-34]** The master MUST process ReleaseRequest as a long request. It MUST reply `UNKNOWN_DEVICE` if the device is not in the registry, and `BAD_STATE` if the device is the master (hand over first). It MUST then:

1. Remove the device from its working registry and build flows without it (05, section 8). Routes to endpoints with no other host are removed. Endpoints with another host get a new active host (ROUTE-56). Routes that the route policy refuses on the new host are removed (ROUTE-80).
2. Run one transaction with the diff on every other affected device. The transaction does not include the released device.
3. If the device is online, send Release to it.
4. Remove the device from the registry.
5. Reply Ack to the client, or `TIMEOUT` (key 2 = device) if Release got no response.

**[DISC-35]** On Release from the current master, a device MUST reply Ack (tagged with the system key), then wipe the system ID, system key, sample rate, PTP domain, `E_s`, `E_acc`, clock role, table, system config and last master address. It MUST stop media and PTP, set TXT `st=u` and remove `sys` and `m`, and become unadopted. It MUST keep its device ID and configured master addresses.

## 9. Client keys

A client needs the system key to send master requests.

**[DISC-36]** A client that runs inside a device MUST use that device's system key and device ID. Any other client gets the system key by an operator action on a device of the system. The method is product-defined and is not part of the v0 wire protocol. A client MUST store the key as a secret.

## 10. Security notes

| Item | Authenticated | Encrypted |
| --- | --- | --- |
| Control messages with a system ID | Yes, HMAC tag (04) | No |
| Pre-adoption messages: Identify, CreateSystem, AdoptOffer, AdoptAccept and their replies | No | No |
| AdoptKey | Yes, by the AEAD tag under K | Yes |
| AdoptDone | Yes, HMAC with the new system key | No |
| PTP Announce | Yes, HMAC in the Tunnel TLV ([02-timing.md](02-timing.md)) | No |
| PTP Sync, Follow_Up, Delay_Req, Delay_Resp | No ([02-timing.md](02-timing.md) section 6.4) | No |
| Media packets ([01-wire-format.md](01-wire-format.md)) | No | No |
| Product channel ([07-product-channel.md](07-product-channel.md)) | Yes, HMAC | No |
| mDNS | No | No |

Notes:

1. **Trust on first use.** Nothing authenticates the ephemeral keys. An attacker that controls the network path during adoption can sit in the middle and learn the system key. Adopt devices on a network you trust. The operator's check of the device ID (DISC-17) does not stop this attack.
2. **One key, full trust.** Any holder of the system key can act as any client or, with a valid device ID, forge master commands. The route policy (05 section 8.6) is admission control for honest clients, not a permission check: a holder of the key can change the policy, join any multicast group, or forge a Stage.
3. **Replay.** The `to` field (CTL-09) binds each master command to one device, so a command cannot be replayed to another device. On the same device, the duplicate cache (10 s), the epoch rule (ROUTE-09) and the transaction ID rule (ROUTE-13, which uses the persistent committed table version) stop replays of Stage and Commit, also after a restart. A captured client request (for example RouteRequest) can be replayed after 10 s in the same epoch. v0 accepts this risk.
4. **No revocation.** Release wipes the key on the device. If the device is offline, it keeps the key and can register again. v0 has no rekey; to exclude a lost device, create a new system and adopt the devices again.
5. **Unauthenticated discovery.** mDNS and IdentifyReply can be spoofed. A false master cannot answer a client's request with a valid tag, so a client detects it.
6. **Storage.** Devices SHOULD keep the system key in protected storage. Implementations MUST compare tags in constant time (CTL-14).
7. **Amplification.** Pre-adoption replies are rate limited (CTL-19).
8. **Unauthenticated time.** Sync, Follow_Up and Delay_Resp are not authenticated. A follower accepts them only from its parent's sourcePortIdentity, and steps its clock only when the filtered offset stays above S ([02-timing.md](02-timing.md) TIME-34). So one forged Sync can at most slew a follower; it cannot step it.
9. **Forged version errors.** Error `UNSUPPORTED_VERSION` has no tag, and a requester accepts it for any request (CTL-26). A node that can send from the responder's IPv4 address and guesses a pending request ID can end that request. The requester then reports a failure; no state changes. v0 accepts this risk.
