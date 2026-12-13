# Contributing to Cavatina

Thanks for your interest in contributing to Cavatina. Keep changes focused, minimal, and aligned with the architecture and lint rules below.

## Crate Boundaries

- **`crates/browser-core`** must remain pure Rust and **must never** depend on GTK, `libadwaita`, WebKitGTK, or any UI/engine crate. Put config, storage, workspace/tab state, and omnibox logic here.
- **`crates/shell-gtk`** should stay a thin GTK4 / `libadwaita` / WebKitGTK presentation shell over `browser-core`.

## Rust & SQLite Standards

- **Rust edition 2024** with workspace lints enforced across all targets:
  - `unsafe_code = "forbid"`
  - `clippy::unwrap_used = "deny"`
  - `clippy::expect_used = "deny"`
- Propagate errors explicitly using `?` and `CoreError` / `Result` in production code. In tests, prefer returning `Result<(), Box<dyn std::error::Error>>` instead of calling `.unwrap()` or `.expect()`.
- **SQLite queries** in `browser-core` must always use parameterized queries (`rusqlite::params![]`) and idempotent schema migrations (`CREATE TABLE IF NOT EXISTS`).

## Verification Before Opening a PR

Run formatting, clippy, and tests across the workspace:

```bash
cargo fmt --all -- --check
just check
```

If you do not have `just` or `cargo-nextest` installed:

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
```

For `browser-core`-only changes on machines without GTK/WebKit headers:

```bash
just check-core
# or:
cargo clippy -p browser-core --all-targets -- -D warnings
cargo test -p browser-core
```
