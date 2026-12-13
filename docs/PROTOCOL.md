# Move Freely Wire Protocol & Security

## Framing (`mf-protocol::frame`)

Every frame on both Control and Data TLS streams uses:

```
+------------------+-----------+------------------------+
| length (u32 BE)  | kind (u8) | payload (length - 1 B) |
+------------------+-----------+------------------------+
```

- Maximum frame length (`MAX_FRAME_LEN`): `8 MiB`.
- `kind = 0x01`: UTF-8 JSON-encoded `Message` enum.
- `kind = 0x02`: Raw binary bulk chunk (`transfer_id: u64 BE | file_index: u32 BE | offset: u64 BE | is_last: u8 | data: [u8]`).

## Security & Pairing Handshake

1. **Identity**: Each device generates a persistent ECDSA P-256 certificate + PKCS#8 private key (`identity.crt.pem`, `identity.key.pem`, mode `0600`). Its `DeviceId` is the SHA-256 hex fingerprint of its DER certificate.
2. **Transport Encryption**: All peer-to-peer sessions require TLS 1.2/1.3 (`rustls` + `ring`) with client and server certificates verified cryptographically during TLS handshake (`CertificateVerify`).
3. **LAN-Only Policy**: By default (`lan_only_ips = true`), peers outside RFC1918, loopback, link-local, ULA, and CGNAT (`100.64.0.0/10`) ranges are rejected before TLS negotiation.
4. **Channel-Bound PIN Pairing**:
   - Initiator sends `PairInit { device_id, name, os, arch, version, client_nonce }`.
   - The responder replies with `PairChallenge { server_nonce, ... }`. It uses either a six-digit ASCII PIN window opened by the user or a one-off PIN tied to this connection and its consent prompt. PINs expire after 120 seconds. Five failed proofs close the window and start a 30-second lockout.
   - Both sides compute `HMAC-SHA256(pin, role_tag || tls_ekm || client_nonce || server_nonce || client_fp || server_fp)` bound to TLS Exported Keying Material (`EXPORTER-move-freely-pair-v2`), verified in constant time via `PairProof` / `PairAccept`.
   - Once accepted, both sides persist the peer fingerprint in `trusted_peers.json`.
5. **Authenticated Sessions**: Every subsequent `Hello` requires the peer's certificate fingerprint to match an `enabled` entry in `trusted_peers.json`; unknown or revoked peers receive `Reject` and are dropped immediately.

## Controller and Clipboard Messages

- Ownership claims must come from the claimant or the current controller. A peer's ownership acknowledgement or advertised ownership can only name itself. Disabling remote controller switching blocks ownership changes received from peers.
- `FocusChange` and `LayoutSync` require the active controller and its current epoch. Input injection starts with that controller's `Enter` and ends on `Leave`, release, a controller change, or local pause. Mouse and keyboard settings gate their respective input.
- `ChannelRole::Data` requires the authenticated peer's active Control session nonce. After the handshake it carries binary chunks only. Scroll deltas sent by the engine must be finite.
- The sender waits for an affirmative `TransferAck` before streaming bulk clipboard chunks. The receiver verifies the file manifest, declared offsets and lengths, and all file hashes before publishing staged files to the clipboard.

## 2D Multi-Monitor Geometry (`mf-protocol::layout`)

- Each device reports its OS monitors (`x, y, width, height, physical_width, physical_height, scale_factor, is_primary`).
- Global arrangement uses DPI-normalized logical dimensions (`physical / scale_factor`) with gap-free multi-monitor packing (`normalize_device_monitors`), preserving exact OS coordinate mappings inside each monitor.
- Edge crossing supports `Overlapping` (macOS Display Settings-style vertical/horizontal span overlap) and `Proportional` boundary modes, plus configurable `edge_resistance_ms`, `edge_barrier_px`, `corner_deadzone_px`, and `pointer_sensitivity`.
