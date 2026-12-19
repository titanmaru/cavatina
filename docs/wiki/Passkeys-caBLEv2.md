# Passkeys (caBLEv2)

Linux desktop browsers often fall short with **iPhone Face ID / Android cross-device passkeys** because WebKitGTK lacks a built-in hybrid (`caBLEv2`) authenticator transport. Cavatina implements `caBLEv2` natively in pure Rust inside `crates/passkey-bridge` — with **no `/dev/uhid`**, **no `sudo`**, and **no external daemon**.

## Verified Live Sites

- `webauthn.io` (registration & assertion)
- `github.com` (discoverable passkey sign-in)
- `dash.cloudflare.com` (passkey sign-in)

| QR Proximity Pairing (`caBLEv2`) | Phone Confirmation |
| --- | --- |
| ![Cavatina caBLEv2 passkey QR modal on webauthn.io](../screenshots/passkey-qr.png) | ![Cavatina waiting for phone confirmation modal](../screenshots/passkey-confirm.png) |

## End-to-End Flow

```mermaid
sequenceDiagram
    participant Page as "Web Page (Top Frame)"
    participant Shim as "webauthn_shim.js"
    participant Shell as "shell-gtk/src/webauthn.rs"
    participant Bridge as "passkey-bridge (caBLEv2)"
    participant Phone as "iPhone / Android (Face ID)"

    Page->>Shim: navigator.credentials.create / get
    Shim->>Shell: Post payload + 256-bit BRIDGE_TOKEN
    Shell->>Shell: Constant-time token check, 64 KiB cap, single-flight lock
    Shell->>Bridge: Validate origin & PSL rpId, start ceremony
    Bridge-->>Shell: QR matrix (FIDO:/...)
    Shell-->>Page: Show native AdwDialog QR modal
    Phone->>Bridge: Scan QR + BlueZ BLE proximity advert
    Bridge->>Phone: Encrypted Noise P-256 WebSocket tunnel
    Phone->>Bridge: CTAP2 response (incl. userHandle key 0x04)
    Bridge-->>Shell: Normalized WebAuthn response
    Shell-->>Page: Resolve Promise & close QR modal
```

## Key Technical Details

- **Origin & `rpId` validation (`protocol.rs`):** Accepts only `https://` or `http://localhost` origins. Uses W3C `origin().ascii_serialization()` for `clientDataJSON` (preventing trailing-slash origin mismatches) and validates `rpId` against the Public Suffix List (`psl`).
- **Transport lifecycle & cancellation (`cable.rs`):** Uses `CancellableToken` across BLE proximity, WebSocket tunnel setup, and CTAP2 execution. Ceremonies enforce end-to-end deadlines and cancel immediately on cross-origin navigation, tab close, or QR dialog dismissal.
- **Single-flight fencing:** `ceremony_gate` ensures at most one active passkey request per WebView and prevents stale completions from affecting newer ceremonies.
- **Vendored CTAP2 patch (`vendor/webauthn-authenticator-rs/`):** Minimal MPL-2.0 patch supporting discoverable assertion `userHandle` (CTAP2 map key `0x04`) and transport-level cancellation hooks (`connect_cable_tunnel`, `Tunnel::into_authenticator_with`). Every change is documented in `vendor/webauthn-authenticator-rs/PATCHES.md`.

## Security Hardening of the JS Bridge

- Each WebView receives a fresh **256-bit CSPRNG `BRIDGE_TOKEN`** injected strictly into `TopFrame` at document start.
- The shim avoids passing `BRIDGE_TOKEN` through `JSON.stringify` or attaching it to objects inheriting `Object.prototype` (mitigating `Object.prototype.toJSON` / `String.prototype.toJSON` exfiltration).
- Rust validates tokens with constant-time comparison and enforces a 64 KiB message size limit.
- Private-window RP IDs and origins are redacted to `"[private]"` in diagnostic logs.

## Host Requirements

- Bluetooth adapter with BlueZ enabled on the Linux host (used for BLE proximity verification required by `caBLEv2`).
- Internet access for the encrypted tunnel relay between desktop and phone.
- A phone supporting hybrid passkeys (iOS 16+ / Android 9+) with Bluetooth enabled.

## Automated Tests

`crates/passkey-bridge` includes mock-backend end-to-end regression tests covering registration, discoverable assertions, origin/trailing-slash validation, PSL `rpId` enforcement, and end-to-end cancellation/timeout behavior. `crates/shell-gtk` tests token uniqueness, constant-time verification, spoof rejection, shim invariants, and ceremony fencing.
