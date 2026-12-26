# Cavatina — Repository Agent Instructions

## Overview
Cavatina is a fast, minimal, Opera/Netscape-restomod web browser written in Rust for Linux (Wayland / GNOME), pairing native GTK4 + `libadwaita` chrome, pure-Rust iPhone Face ID (`caBLEv2`) passkeys, built-in `adblock-rust` WebKit content blocking, and strict security/privacy boundaries.

## Architecture & Module Map
- **`crates/browser-core`** — Pure Rust with **zero** GTK, `libadwaita`, WebKitGTK, or CEF dependencies:
  - `config.rs`: TOML config (`~/.config/cavatina/config.toml`), search templates, Opera bangs, appearance, hibernation timeout, adblock list URLs.
  - `storage.rs`: Bundled SQLite WAL DB (`~/.local/share/cavatina/browser.db`, `0700`/`0600` Unix perms) with idempotent migrations for `bookmarks`, `history`, `site_prefs`, `sessions` (live), `last_session`, `app_state` (`clean_exit`), and `adblock_allowlist`.
  - `session.rs`: Multi-window v2 session snapshots (`MultiWindowSessionSnapshot`, backward-compatible with legacy v1) with strict URL allowlist, BiDi title sanitization, and tab/window caps.
  - `workspace.rs`: Workspace, tab pinning, closed-tab reopen stack, and idle hibernation eligibility state machine.
  - `omnibox.rs`: URL/domain/bang resolver and fuzzy suggestion ranking.
  - `redact.rs`: Privacy-safe diagnostic redaction (`redact_uri_for_log`, `redact_host_for_log`, `redact_error_for_log`).
  - `adblock.rs`: `adblock-rust` -> sharded WebKit Content Blocking JSON compiler + `ureq` (`TlsProvider::NativeTls`) HTTPS list refresher with hop-by-hop SSRF redirect validation.
- **`crates/passkey-bridge`** — Pure-Rust WebAuthn hybrid transport (`caBLEv2`) with zero GUI dependencies:
  - `protocol.rs`: Authoritative origin checks (`https://` or `http://localhost`), W3C `clientDataJSON` origin (`origin().ascii_serialization()`), Public Suffix List (`psl`) `rpId` validation, and JSON parsing.
  - `cable.rs`: BlueZ BLE proximity advert, Noise P-256 WebSocket tunnel, CTAP2 registration/assertion normalization (including discoverable `userHandle` key `0x04`), QR matrix encoding, and mock-backend E2E tests.
- **`crates/shell-gtk`** — Thin native GTK4 + `libadwaita` + WebKitGTK 6.0 presentation shell:
  - `main.rs`: Thin launcher with `GSK_RENDERER=gl` safe one-shot re-exec on Linux.
  - `lib.rs`: `GApplication` single-instance lifecycle (`HANDLES_COMMAND_LINE`, `--private`), startup crash detection, clean shutdown marking, and `run_gtk_window_lifecycle_check` re-export.
  - `window/`: Decomposed browser window modules:
    - `window/mod.rs`: Core types (`WindowMode`, `WindowUrlOpener`, `WindowWeak`, `UiRefs`, `TabEntry`, `BrowserState`), window assembly, shared helpers, and `pub use` re-exports.
    - `window/session.rs`: `SessionCoordinator` (multi-window tracking, live session snapshots, crash recovery, atomic clear-history hooks, external URL routing).
    - `window/webview.rs`: WebKit runtime/settings, persistent Normal SQLite cookie storage (`<data_dir>/cookies/cookies.sqlite` in `0700` dir), `cavatina://` scheme (`speeddial.html`), zoom, navigation & download policy, WebView signals.
    - `window/tabs.rs`: Tab context menu, `AdwTabView` wiring, hibernation/wake, tab switching & navigation.
    - `window/actions.rs`: Shield popover, nav controls, app menu, shortcuts, quick switcher, preferences/window spawning, URL copy, print.
    - `window/lifecycle.rs`: Hibernation sweep timer, window close/destroy teardown, `run_gtk_window_lifecycle_check`.
  - `tests/gtk_lifecycle.rs`: Harness-free OS-main-thread window create/destroy leak check (gated by `CAVATINA_RUN_GTK_LIFECYCLE=1` with isolated `XDG_*` dirs).
  - `session_restore_page.rs`: Native GTK4/`libadwaita` crash-recovery main page (zero WebView, zero JS bridge).
  - `omnibox_popup.rs`: Non-intrusive address-bar autocomplete dropdown (disabled in Private windows, exact row-ID history deletion).
  - `webauthn.rs` + `webauthn_shim.js`: Per-WebView 256-bit `BRIDGE_TOKEN` top-frame JS bridge and native `AdwDialog` QR modal.
  - `adblock_ui.rs`, `bookmarks_ui.rs`, `downloads.rs`, `find_bar.rs`, `hover_pill.rs`, `permissions.rs`, `prefs_ui.rs`, `quick_switcher.rs`, `side_panel.rs`, `tab_crash.rs`, `tls_error.rs`, `speeddial.html`, `style.css`.
- **`vendor/webauthn-authenticator-rs`** — Minimally patched MPL-2.0 copy of `webauthn-authenticator-rs` v0.6.3 (CTAP2 key `0x04` `userHandle`). Document any change in `vendor/webauthn-authenticator-rs/PATCHES.md`.
- **`docs/wiki/`** — Source-of-truth pages for the GitHub Wiki (`Home.md`, `_Sidebar.md`, `Architecture.md`, `Passkeys-caBLEv2.md`, `Security-and-Privacy.md`, `Configuration-and-Keyboard-Workflow.md`, `FAQ-and-Comparisons.md`).

## Non-Negotiable Engineering & Security Standards
- **Rust edition 2024 & workspace lints**:
  - `unsafe_code = "forbid"`
  - `clippy::unwrap_used = "deny"`
  - `clippy::expect_used = "deny"`
  - Applies everywhere, **including unit tests** (return `Result<(), Box<dyn std::error::Error>>` in tests).
- **Private window isolation**:
  - **Strictly isolated:** Ephemeral `WebKitNetworkSession::new_ephemeral()` (cookies/cache/ITP/downloads), zero history writes/reads (omnibox, side panel, quick switcher), zero `site_prefs` zoom reads/writes, zero `sessions`/`last_session` writes, *Reopen Last Session* hidden, per-window `PermissionBar` state, ignored Normal `adblock_allowlist` (ephemeral per-window pause only), Private Preferences *Clear Cookies & Cache* scoped strictly to that Private session (and *Clear Browsing History* hidden), and all Private URIs/hosts/RP IDs redacted to `"[private]"` in diagnostic logs.
  - **Intentionally shared (read-only / global browser UX):** General `config.toml` preferences (search engine, Opera bangs, appearance theme, hibernation timeout, global adblock on/off toggle) and user bookmarks / Speed Dial entries.
- **History & session hygiene**:
  - Wiping browsing history must always go through `SessionCoordinator::clear_browsing_history()` (`Storage::clear_history_and_sessions()`), atomically wiping `history`, `last_session`, and `sessions` while preserving open tabs and pausing session re-persistence until post-clear browsing activity.
  - Recovery placeholder tabs (`is_recovery == true`) must never be serialized into `sessions`.
  - All SQLite queries must use `rusqlite::params![]`, escape `LIKE` wildcards, and keep migrations idempotent.
- **WebAuthn & WebView boundaries**:
  - Never pass `BRIDGE_TOKEN` through `JSON.stringify` or place it on an object inheriting `Object.prototype`.
  - Verify tokens with constant-time comparison, enforce 64 KiB payload cap, single-flight ceremony lock, PSL `rpId` checks, and auto-cancel on navigation/destroy.
  - Keep `cavatina://` registered `display_isolated` + `no_access`, enforce `default-src 'none'` CSP on internal HTML, and strip control/BiDi characters from untrusted chrome text.
- **GTK4 / WebKitGTK 2.52 stability (Ubuntu 26.04 Wayland)**:
  - Keep `GSK_RENDERER=gl` default in `main.rs` (prevents Intel Meteor Lake Vulkan DMA-BUF diagonal black-triangle corruption).
  - Keep `AcceleratedCompositingForFixedPosition = true` with `ThreadedScrolling = false` (prevents `ScrollingTreeCoordinated` sticky-header flicker under Wayland fractional scaling).
  - Always set `set_strict_threshold(0.85)` before `set_conservative_threshold(0.6)` on `WebKitMemoryPressureSettings`.
  - Set `.use_markup(false)` on any `AdwActionRow` displaying dynamic titles/URLs/paths (or escape `&amp;` in static markup titles).
  - Drop `RefCell` borrows before calling GTK mutators that emit synchronous signals.

## Repo-Specific Skills
Load the relevant skill under `.agents/skills/` before making non-trivial edits in that domain:
- `.agents/skills/cavatina-shell-ui/SKILL.md` — GTK4/`libadwaita`/WebKitGTK chrome, multi-window sessions, Private isolation, and rendering/scrolling invariants.
- `.agents/skills/cavatina-passkey-bridge/SKILL.md` — Pure-Rust `caBLEv2` passkey flow, JS bridge hardening, vendored CTAP2 patch, and E2E tests.
- `.agents/skills/cavatina-core-storage/SKILL.md` — Pure-Rust `browser-core`, SQLite migrations, multi-window session schema, and SSRF-safe adblock compiler.

## Verification & Safe Local Upgrade
Run after edits before reporting completion:
```bash
cargo fmt --all -- --check
node --check crates/shell-gtk/src/webauthn_shim.js
desktop-file-validate assets/dev.titanmaru.Cavatina.desktop
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --workspace
just check-hygiene
```
For `browser-core`-only checks: `just check-core`.
To build and atomically upgrade the local desktop installation (preserves cookies, cache, `browser.db`, and `config.toml`):
```bash
just install-desktop
```

## Orchestration Convention
- Lead agent plans architecture, defines module/trait contracts, reviews diffs, audits security boundaries, and runs verification.
- Delegate bounded module implementations and unit tests to `flash` subagents with disjoint file ownership; keep edits within the same `window/*.rs` submodule serialized to avoid conflicts.
