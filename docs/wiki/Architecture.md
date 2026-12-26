# Architecture

Cavatina is split into three workspace crates with strict dependency boundaries so core logic and passkey authentication remain decoupled from GTK4 and WebKitGTK.

```mermaid
flowchart LR
    shell["crates/shell-gtk\n(GTK4 · libadwaita · WebKitGTK 6.0)"]
    core["crates/browser-core\n(Pure Rust: config, SQLite, sessions, omnibox, adblock)"]
    passkey["crates/passkey-bridge\n(Pure Rust: caBLEv2, BlueZ BLE, Noise P-256, PSL rpId)"]
    vendor["vendor/webauthn-authenticator-rs\n(Minimal MPL-2.0 CTAP2 patch)"]

    shell --> core
    shell --> passkey
    passkey --> vendor
```

## Crate Boundaries

### `crates/browser-core` (Pure Rust)
Zero GTK, `libadwaita`, WebKitGTK, or CEF dependencies (can be checked with `just check-core` on headless machines).

- `config.rs` — TOML config (`~/.config/cavatina/config.toml`) persisted atomically via `O_CREAT | O_EXCL` (`0600`) temp file + `fsync` + `rename` + parent dir `fsync`.
- `storage.rs` — Bundled SQLite WAL DB (`~/.local/share/cavatina/browser.db`, `0700`/`0600` Unix perms) with idempotent migrations for `bookmarks`, `history`, `site_prefs`, `sessions` (live), `last_session`, `app_state` (`clean_exit`), and `adblock_allowlist`.
- `session.rs` — Multi-window v2 session snapshots (`MultiWindowSessionSnapshot`, backward-compatible with legacy v1) with strict URL allowlists, BiDi stripping, and tab/window caps.
- `workspace.rs` — Workspaces, pinning, closed-tab reopen stack, and idle hibernation eligibility.
- `omnibox.rs` — URL/domain/bang resolver and fuzzy suggestion ranking.
- `redact.rs` — Centralized privacy-safe diagnostic redaction (`redact_uri_for_log`, `redact_host_for_log`, `redact_error_for_log`).
- `adblock.rs` — `adblock-rust` to sharded WebKit Content Blocking JSON compiler (`MAX_ADBLOCK_SHARDS = 32`) + `ureq` (`TlsProvider::NativeTls`) HTTPS list refresher with hop-by-hop SSRF redirect validation and 32 MiB combined budget.

### `crates/passkey-bridge` (Pure Rust)
Zero GUI dependencies. Handles WebAuthn hybrid transport (`caBLEv2`):
- `protocol.rs` — Authoritative origin checks (`https://` or `http://localhost`), W3C `clientDataJSON` origin serialization, Public Suffix List (`psl`) `rpId` validation, and JSON parsing.
- `cable.rs` — BlueZ BLE proximity advert, Noise P-256 WebSocket tunnel, transport-level cancellation/deadlines (`CancellableToken`), CTAP2 registration/assertion normalization (including discoverable `userHandle` key `0x04`), QR matrix encoding, and mock-backend E2E tests.

### `crates/shell-gtk` (Native Linux Shell)
Thin GTK4 + `libadwaita` + WebKitGTK 6.0 presentation layer:
- `src/main.rs` — Thin launcher with zero-`unsafe` one-shot `CommandExt::exec` defaulting `GSK_RENDERER=gl` on Linux.
- `src/lib.rs` — `GApplication` single-instance lifecycle (`HANDLES_COMMAND_LINE`, `--private`), startup crash detection, clean shutdown marking, and `run_gtk_window_lifecycle_check`.
- `src/window/` — Decomposed browser window modules:
  - `mod.rs` — Core types (`WindowMode`, `WindowUrlOpener`, `WindowWeak`, `UiRefs`, `TabEntry`, `BrowserState`), window assembly, shared helpers, and `pub use` re-exports.
  - `session.rs` — `SessionCoordinator`, multi-window tracking, live session snapshots, crash recovery, atomic clear-history hooks, and external URL routing.
  - `webview.rs` — WebKit runtime/settings, persistent Normal SQLite cookie storage (`<data_dir>/cookies/cookies.sqlite` in `0700` dir; Private-only launches remain ephemeral), `cavatina://` scheme (`speeddial.html`), zoom, navigation & download policy, and WebView signals.
  - `tabs.rs` — Tab context menu, `AdwTabView` wiring, hibernation/wake, tab switching, and navigation.
  - `actions.rs` — Shield popover, nav controls, app menu, shortcuts, quick switcher, preferences/window spawning, URL copy, and print.
  - `lifecycle.rs` — Hibernation sweep timer, deterministic `connect_destroy` teardown (unsubscribing timers, `StyleManager`, `AdblockManager`, and global controllers), and `run_gtk_window_lifecycle_check`.
- Supporting native modules: `adblock_ui.rs`, `bookmarks_ui.rs`, `downloads.rs`, `find_bar.rs`, `hover_pill.rs`, `omnibox_popup.rs`, `permissions.rs`, `prefs_ui.rs`, `quick_switcher.rs`, `session_restore_page.rs`, `side_panel.rs`, `tab_crash.rs`, `tls_error.rs`, `webauthn.rs`, `webauthn_shim.js`.
- `tests/gtk_lifecycle.rs` — Harness-free OS-main-thread window create/destroy leak check (gated by `CAVATINA_RUN_GTK_LIFECYCLE=1` with isolated `XDG_*` dirs).

## Ubuntu 26.04 Wayland & WebKitGTK 2.52 Notes

These invariants were discovered through real hardware testing on Intel Meteor Lake (Wayland / GNOME):

- **`GSK_RENDERER=gl` default** — Avoids Mesa ANV + WebKitGTK Vulkan DMA-BUF diagonal black-triangle corruption on Intel Meteor Lake/Arc GPUs.
- **Sticky/fixed scroll smoothness** — `HardwareAccelerationPolicy::Always`, `enable_smooth_scrolling(true)`, `AcceleratedCompositingForFixedPosition = true`, and `ThreadedScrolling = false` eliminate `ScrollingTreeCoordinated` sticky-header flicker under Wayland fractional scaling.
- **Memory pressure threshold order** — Always call `set_strict_threshold(0.85)` **before** `set_conservative_threshold(0.6)` (WebKit's default strict threshold is `0.5`, which triggers a GLib `CRITICAL` assertion if conservative is set first).
- **Tokio runtime inside `rt.enter()`** — Libraries that internally call `futures::executor::block_on` on Tokio I/O sockets need `Builder::new_multi_thread().worker_threads(1)` rather than `new_current_thread()`.
- **Deterministic GTK teardown** — `UiRefs` does not derive `Clone` and stores `window` as a `WeakRef`. All widget, timer, and signal closures capture `WindowWeak`; `connect_destroy` owns the sole strong lifetime slot and disconnects global signal handlers so repeated Normal + Private window cycles retain zero windows.

## Hibernation & Atomic Adblock Generations

- **Auto-hibernation:** Every 30 seconds, Cavatina snapshots in-RAM `WebViewSessionState` and drops inactive background `WebView`s (skipping active, pinned, audible, recovery, and crashed tabs). Switching back auto-wakes the tab with Back/Forward history and scroll position restored.
- **Atomic adblock updates:** Compiled WebKit binary DFAs are stored under versioned `gen-<id>/` shards pointed to by an atomic `active-generation` manifest. Writers are strictly serialized; partial compile failures roll back and preserve the last known-good generation. Live windows subscribe via `subscribe_status` / `unsubscribe_status` so the Shield icon, tooltip, accessible name, and open popover caption stay accurate without navigation.
