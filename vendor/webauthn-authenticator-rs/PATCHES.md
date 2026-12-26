# Local Modifications to `webauthn-authenticator-rs` 0.6.3

This vendored copy of `webauthn-authenticator-rs` v0.6.3 (licensed under MPL-2.0,
upstream: <https://github.com/kanidm/webauthn-rs>) includes three minimal patches:

## 1. Discoverable passkey `userHandle` (CTAP2 response key `0x04`)

- `src/ctap2/commands/get_assertion.rs`: Added `user_handle: Option<Vec<u8>>` to
  `GetAssertionResponse` and parsed/serialized CTAP2 CBOR key `0x04` (`{ "id": bstr }`).
- `src/ctap2/ctap20.rs`: Propagated `ret.user_handle` into
  `AuthenticatorAssertionResponseRaw::user_handle` in `perform_auth`.
- `src/authenticator_hashed.rs`: Propagated `cred.response.user_handle` in
  `perform_auth_with_request`.

## 2. Transport-level caBLE cancellation and deadline wrapping

Upstream `connect_cable_authenticator` consumes the negotiated `Tunnel` directly inside
`CtapAuthenticator<'a, Tunnel, U>`, while `Ctap20Authenticator::{perform_register,perform_auth}`
ignores `_timeout_ms` and blocks synchronously via `futures::executor::block_on(self.token.transmit(...))`.
Without intercepting the `Token` transport before `CtapAuthenticator` is constructed,
cancelling or timing out a passkey ceremony during CTAP2 execution cannot abort an
in-flight `Tunnel::transmit_raw` WebSocket read or close the tunnel promptly.

- `src/cable/mod.rs`: Factored `connect_cable_tunnel_impl` out of
  `connect_cable_authenticator_impl` and exposed `pub async fn connect_cable_tunnel` so
  callers can receive the raw `Tunnel` before constructing `CtapAuthenticator`.
- `src/cable/tunnel.rs`: Added `Tunnel::into_authenticator_with` to wrap a connected
  `Tunnel` in a custom `Token` adapter (used by `passkey-bridge`'s `CancellableToken` to
  propagate ceremony cancellation and end-to-end deadlines into `init()`/`transmit_raw()`
  and close the inner tunnel with a bounded timeout).

## 3. Prompt BLE scan stop and tunnel error redaction

- `src/cable/btle.rs`: Changed `Scanner::scan`'s background loop to `tokio::select!` on
  `tx.closed()` alongside `events.next()`, so dropping the receiver stops BlueZ scanning
  even when no new advertisement arrives.
- `src/cable/tunnel.rs`: Redacted the tunnel WebSocket connection error log to emit only
  the tunnel host rather than the raw URI or debug error payload.

## Packaging cleanup

- `Cargo.toml`: Removed `[[example]]` targets whose example files are not vendored.
