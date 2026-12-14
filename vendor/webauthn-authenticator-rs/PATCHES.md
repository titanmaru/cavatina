# Local Modifications to `webauthn-authenticator-rs` 0.6.3

This vendored copy of `webauthn-authenticator-rs` v0.6.3 (licensed under MPL-2.0,
upstream: <https://github.com/kanidm/webauthn-rs>) includes a minimal patch for
discoverable passkey sign-in (`userHandle` / CTAP2 response key `0x04`):

- `src/ctap2/commands/get_assertion.rs`: Added `user_handle: Option<Vec<u8>>` to
  `GetAssertionResponse` and parsed/serialized CTAP2 CBOR key `0x04` (`{ "id": bstr }`).
- `src/ctap2/ctap20.rs`: Propagated `ret.user_handle` into
  `AuthenticatorAssertionResponseRaw::user_handle` in `perform_auth`.
- `src/authenticator_hashed.rs`: Propagated `cred.response.user_handle` in
  `perform_auth_with_request`.
- `Cargo.toml`: Removed `[[example]]` targets whose example files are not vendored.
