---
name: cavatina-passkey-bridge
description: >-
  Maintain, debug, and harden Cavatina's pure-Rust iPhone Face ID caBLEv2 passkey engine
  (`crates/passkey-bridge`, `crates/shell-gtk/src/webauthn.rs`, `webauthn_shim.js`, and
  `vendor/webauthn-authenticator-rs`) without breaking GitHub/webauthn.io compatibility or
  introducing bridge security vulnerabilities.
---

# Cavatina Passkey (`caBLEv2`) Bridge

Use this skill whenever touching `crates/passkey-bridge/`, `crates/shell-gtk/src/webauthn.rs`, `crates/shell-gtk/src/webauthn_shim.js`, or `vendor/webauthn-authenticator-rs/`.

## 1. Architecture & Threading Model
- **`webauthn_shim.js`** injects at `UserScriptInjectionTime::Start` into `UserContentInjectedFrames::TopFrame` only.
- **`crates/shell-gtk/src/webauthn.rs`** handles script messages, enforces bridge security, renders the native `AdwDialog` QR modal, and spawns ceremonies on a worker thread.
- **Critical Tokio runtime rule:** `webauthn-authenticator-rs` internally calls `futures::executor::block_on` on Tokio sockets while inside `rt.enter()`. Always use `tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all()` — **never** `new_current_thread()`, whose I/O reactor stalls outside `rt.block_on` (causes infinite "waiting for confirmation from iPhone" spin).

## 2. Security Invariants (Never Relax)
- **Per-WebView `BRIDGE_TOKEN`:** 256-bit CSPRNG hex token generated via `getrandom`, interpolated only into the `TopFrame` IIFE closure — never stored on `window` or DOM.
- **`toJSON` exfiltration defense:** In `webauthn_shim.js`, assemble the outgoing JSON envelope string directly without passing `BRIDGE_TOKEN` through `JSON.stringify` or putting it on an object inheriting `Object.prototype` (prevents malicious `Object.prototype.toJSON` / `String.prototype.toJSON` overrides from stealing the token).
- **Rust verification:** Constant-time byte comparison (`constant_time_eq`), 64 KiB payload size cap (`MAX_BRIDGE_PAYLOAD_BYTES`) before JSON parsing, single-flight lock per WebView, and automatic ceremony cancel + dialog close on `connect_uri_notify` and `connect_destroy`.
- **Origin & PSL `rpId` (`crates/passkey-bridge/src/protocol.rs`):**
  - Derive origin strictly from WebKit's authoritative URI (`https://` with domain host, or `http://localhost`).
  - Format `clientDataJSON.origin` with `url.origin().ascii_serialization()` (never `url.as_str()`, which adds a trailing `/`).
  - Validate `rpId` with suffix check **and** `psl::domain(rp_id.as_bytes()).is_some()` (except exact `"localhost"`).

## 3. Real-World WebAuthn Compatibility Invariants (`webauthn.io` & `github.com`)
Keep all of these working and covered by regression tests:
- **`PublicKeyCredential.getClientCapabilities()`** implemented (avoids GitHub's "partial passkey support" warning).
- **Conditional/silent mediation:** Reject `mediation: "conditional"` / `"silent"` cleanly with `NotAllowedError` so autofill probes don't pop a QR modal on page load.
- **Response prototypes & mutable properties:** Set `AuthenticatorAttestationResponse.prototype` / `AuthenticatorAssertionResponse.prototype` on `cred.response`, and define properties with **`writable: true`** (required by `@github/webauthn-json` in strict mode, which assigns `cred.toJSON = ...`).
- **Null extension stripping:** Strip `null` values in `clientExtensionResults` (e.g. `webauthn-rs-proto` serializing `{"appid": null, "hmac_get_secret": null}`).
- **CTAP2 normalization (`cable.rs` + `vendor/webauthn-authenticator-rs`):**
  - Always set `type: "public-key"` and populate unpadded base64url `id`/`rawId` (extracting from CBOR `attestationObject.authData` when omitted).
  - Preserve CTAP2 key `0x04` (`userHandle`) on discoverable passkey assertions via the minimal 3-file patch in `vendor/webauthn-authenticator-rs` (keep `PATCHES.md` updated for any vendored edit).

## 4. Verification
Always run JS syntax check plus the full passkey and bridge regression suite:
```bash
node --check crates/shell-gtk/src/webauthn_shim.js
cargo clippy --all-targets -- -D warnings
cargo test -p passkey-bridge
cargo test -p shell-gtk webauthn
```
