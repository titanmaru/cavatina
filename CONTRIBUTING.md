# Contributing to Cavatina

Thanks for your interest in contributing to Cavatina. Keep changes focused, minimal, and aligned with the architecture, security boundaries, and lint rules below.

## Crate Boundaries

- **`crates/browser-core`** must remain pure Rust and **must never** depend on GTK, `libadwaita`, WebKitGTK, or any UI/engine crate. Put config, storage, workspace/tab state, session serialization, adblock compilation, and omnibox logic here.
- **`crates/passkey-bridge`** handles WebAuthn origin/PSL `rpId` validation, caBLEv2 transport, CTAP2 normalization, and QR matrix encoding with zero GUI dependencies.
- **`crates/shell-gtk`** should stay a thin GTK4 / `libadwaita` / WebKitGTK presentation shell over `browser-core` and `passkey-bridge`.
- **`vendor/webauthn-authenticator-rs`** carries only the minimal MPL-2.0 patch documented in `vendor/webauthn-authenticator-rs/PATCHES.md`. Keep upstream patches as small as possible and document any change in `PATCHES.md`.

## Rust, Security & SQLite Standards

- **Rust edition 2024** with workspace lints enforced across all workspace crates:
  - `unsafe_code = "forbid"`
  - `clippy::unwrap_used = "deny"`
  - `clippy::expect_used = "deny"`
- Propagate errors explicitly using `?` and `CoreError` / `PasskeyError` / `Result` in production code. In tests, return `Result<(), Box<dyn std::error::Error>>` instead of calling `.unwrap()` or `.expect()`.
- **SQLite queries** in `browser-core` must always use parameterized queries (`rusqlite::params![]`) and idempotent schema migrations (`CREATE TABLE IF NOT EXISTS`).
- **Untrusted web boundaries**: Any feature touching WebView IPC, navigation policy, permissions, downloads, internal HTML, or Private windows must enforce strict origin/scheme allowlists, strip Unicode BiDi/control characters in chrome text, and include headless unit tests covering failure modes.
- **Anti-bloat rule**: Keep dependencies lean and avoid unnecessary chrome or background services.

## Verification Before Opening a PR

Run formatting, clippy, JS syntax check, and tests across the workspace:

```bash
cargo fmt --all -- --check
node --check crates/shell-gtk/src/webauthn_shim.js
desktop-file-validate assets/dev.titanmaru.Cavatina.desktop
just check
```

If you do not have `just` or `cargo-nextest` installed:

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --workspace
```

For dependency, license, advisory, and unused-dependency hygiene checks (prefer installing via `mise`):

```bash
mise use -g cargo-audit cargo-deny "cargo:cargo-machete"
just check-hygiene
```

For `browser-core`-only changes on machines without GTK/WebKit headers:

```bash
just check-core
# or:
cargo clippy -p browser-core --all-targets -- -D warnings
cargo test -p browser-core
```
