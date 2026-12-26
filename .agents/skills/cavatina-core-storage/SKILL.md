---
name: cavatina-core-storage
description: >-
  Extend Cavatina's pure-Rust core crate (`crates/browser-core`): TOML config, SQLite WAL storage
  and migrations, multi-window session snapshots, omnibox/bangs, and SSRF-safe adblock-rust
  filter compilation.
---

# Cavatina Core & Local Storage (`crates/browser-core`)

Use this skill whenever editing `crates/browser-core/src/` or `config.example.toml`.

## 1. Crate Purity & Lints
- `crates/browser-core` must have **zero** GUI or browser-engine dependencies (no GTK, `libadwaita`, WebKitGTK, CEF). It must compile and pass `just check-core` on minimal headless Linux CI without system GUI headers.
- Workspace lints enforce `unsafe_code = "forbid"` and `clippy::{unwrap_used, expect_used} = "deny"` across both library code and tests. Return `TestResult = std::result::Result<(), Box<dyn std::error::Error>>` in unit tests.

## 2. SQLite Storage (`storage.rs`)
- **Schema & migrations:** Always use idempotent `CREATE TABLE IF NOT EXISTS` statements in `Storage::migrate()` with WAL mode (`PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON;`).
- **Current tables:** `bookmarks`, `history`, `site_prefs`, `sessions` (`id = 1`, live snapshot), `last_session` (`id = 1`, promoted on startup), `app_state` (`key`/`value`, tracks `clean_exit`), and `adblock_allowlist`.
- **Query safety:** Every SQL query must use `rusqlite::params![]`. Escape `\`, `%`, and `_` via `escape_like_pattern` before `LIKE ?1 ESCAPE '\'`.
- **Transactions:** Wrap multi-step state transitions (such as `begin_session_startup` and `clear_history_and_sessions`) in `TxGuard::begin_immediate(&self.conn)?` ... `tx.commit()?`.
- **File permissions:** Keep `0o700` on created data/config directories and `0o600` on SQLite DB and TOML config files (`#[cfg(unix)]`).

## 3. Multi-Window Session Schema (`session.rs`)
- Current schema is v2 (`MultiWindowSessionSnapshot` with `windows: Vec<WindowSession>`, `active_window_index`), with automatic backward-compatible upgrade from v1 (`SessionSnapshot`).
- **Sanitization invariants:**
  - Only `http://`, `https://` (non-empty host), and `cavatina://speeddial` (with optional trailing `/`) pass `is_restorable_session_url`.
  - Strip control and Unicode BiDi/BOM characters from titles.
  - Cap windows at `MAX_SESSION_WINDOWS` (16), tabs per window at `MAX_SESSION_TABS` (64), drop empty windows, and clamp dimensions (`320..=7680` x `240..=4320`, non-positive -> `None`).

## 4. Adblock Compiler & Network Safety (`adblock.rs`)
- **TLS config:** Explicitly configure `ureq 3.x` with `TlsProvider::NativeTls` + `RootCerts::PlatformVerifier` (never rely on default Rustls feature, which is disabled to keep deps lean).
- **SSRF redirect defense:** Disable automatic redirects (`.max_redirects(0)`) and validate every `https://` URL and every redirect hop against `validate_public_https_url` (rejects non-HTTPS, credentials, localhost, `.local`, private/loopback/link-local/unspecified/ULA IPs), with explicit connect/read timeouts and body size caps.
- **License boundary:** Never commit upstream EasyList/EasyPrivacy rules into the MIT repo — keep only minimal baseline domain rules in code and fetch full lists at runtime.

## 5. Config Sync (`config.rs` & `config.example.toml`)
- Whenever adding a field to `Config`, annotate with `#[serde(default = "...")]` so partial existing `config.toml` files remain valid, add a round-trip test, and document the new field in `config.example.toml`.

## 6. Verification
```bash
cargo fmt --all -- --check
cargo clippy -p browser-core --all-targets -- -D warnings
cargo test -p browser-core
```
