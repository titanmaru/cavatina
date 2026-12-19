<div align="center">
  <img src="assets/dev.titanmaru.Cavatina.svg" alt="Cavatina logo" width="88" height="88" />
  <h1>Cavatina</h1>
  <p><strong>A fast, minimal, keyboard-first Rust web browser for Linux (Wayland / GNOME).</strong></p>
  <p>
    <a href="https://github.com/titanmaru/cavatina/actions/workflows/ci.yml"><img src="https://github.com/titanmaru/cavatina/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-blue.svg" alt="MIT License" /></a>
    <img src="https://img.shields.io/badge/rust-edition%202024-orange.svg" alt="Rust Edition 2024" />
    <img src="https://img.shields.io/badge/platform-Linux%20%C2%B7%20Wayland%20%C2%B7%20GTK4%20%C2%B7%20WebKitGTK%206.0-3584e4.svg" alt="Linux Wayland GTK4 WebKitGTK 6.0" />
  </p>
</div>

---

Cavatina is a classic Opera / Netscape restomod for 2026: calm native `libadwaita` chrome, pure-Rust iPhone Face ID passkeys (`caBLEv2`), compiled binary adblocking, strict Private window isolation, and zero AI sidebars, crypto wallets, telemetry, or account nags.

## Screenshots

| Speed Dial & Matte Chrome | `Ctrl+K` Quick Switcher |
| --- | --- |
| ![Cavatina Speed Dial and matte libadwaita chrome](docs/screenshots/speed-dial.png) | ![Cavatina Ctrl+K Quick Switcher](docs/screenshots/quick-switcher.png) |

| Native iPhone Passkey QR (`caBLEv2`) | Phone Confirmation Modal |
| --- | --- |
| ![Cavatina caBLEv2 passkey QR modal on webauthn.io](docs/screenshots/passkey-qr.png) | ![Cavatina waiting for phone confirmation modal](docs/screenshots/passkey-confirm.png) |

## Why Cavatina?

- **Native speed & restraint** — Thin-LTO, symbol-stripped release binary (`~10 MiB`) built directly on GTK4 + `libadwaita` + WebKitGTK 6.0. No bundled Chromium/Electron runtime.
- **iPhone / mobile passkeys on Linux — zero daemons** — Built-in pure-Rust `caBLEv2` WebAuthn hybrid transport (BlueZ BLE proximity + Noise P-256 WebSocket + CTAP2 `userHandle` `0x04`). Zero `/dev/uhid`, zero `sudo`, zero external helper process. Verified live on `webauthn.io`, `github.com`, and `dash.cloudflare.com`.
- **Native binary content blocking** — `adblock-rust` compiles EasyList/EasyPrivacy into WebKit's `WebKitUserContentFilterStore` (`<2ms` warm mmap load, 24h SSRF-safe HTTPS background refresh, live Shield status & per-site allowlist) alongside WebKit ITP.
- **Opinionated privacy & ergonomics** — Strictly isolated Private windows (`Ctrl+Shift+N`), `Ctrl+K` Quick Switcher, classic-Opera `F4` Side Panel, custom keyword bangs, automatic idle tab hibernation, and native crash recovery.

## Non-Goals & Trade-offs

| Area | Status | Why |
| --- | --- | --- |
| **Widevine DRM** (Netflix, Spotify web) | Not supported | WebKitGTK does not ship proprietary Widevine CDM. Out of scope unless an optional `shell-cef` backend is ever built. |
| **Chrome / Firefox extensions** | Not supported | Intentionally omitted to stay lean and avoid extension security surface. Adblocking, bangs, and side panel are built in. |
| **Windows / macOS builds** | Not planned | Intentionally Linux Wayland / GNOME-first (Ubuntu 26.04 LTS baseline) to ship native `libadwaita` polish. |
| **Figma / heavy proprietary canvas apps** | Best effort | WebKitGTK handles everyday web apps well, but full Chromium canvas/WebRTC parity is not the primary goal. |

## Architecture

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

- **`crates/browser-core`** — Pure Rust with zero GUI or browser-engine dependencies: TOML config (atomic `0600` writes), bundled SQLite WAL DB (`0700`/`0600`), multi-window v2 session snapshots, workspace/hibernation state machine, omnibox bangs & fuzzy ranking, diagnostic redaction (`redact.rs`), and sharded `adblock-rust` compiler with SSRF-validated HTTPS refresh.
- **`crates/passkey-bridge`** — Pure-Rust WebAuthn hybrid transport (`caBLEv2`) engine using BlueZ BLE proximity, encrypted Noise P-256 WebSocket tunnel, W3C origin & Public Suffix List (`psl`) `rpId` validation, CTAP2 `userHandle` (`0x04`) discoverable passkey support, transport-level cancellation/deadlines, and QR matrix encoding.
- **`crates/shell-gtk`** — Thin native GTK4 + `libadwaita` + WebKitGTK 6.0 shell with decomposed `src/window/` modules (`mod.rs`, `session.rs`, `webview.rs`, `tabs.rs`, `actions.rs`, `lifecycle.rs`), authenticated WebAuthn JS bridge (`webauthn_shim.js`), native `AdwDialog` QR modal, and deterministic window-lifecycle teardown (`tests/gtk_lifecycle.rs`). Keeping `browser-core` and `passkey-bridge` decoupled leaves room for alternative UI/engine shells in the future.

## Documentation & Wiki

Full technical guides live on the **[GitHub Wiki](https://github.com/titanmaru/cavatina/wiki)** (source tracked in [`docs/wiki/`](docs/wiki/Home.md)):

- **[Home](docs/wiki/Home.md)** — Quick overview & getting started
- **[Architecture](docs/wiki/Architecture.md)** — Crate boundaries, `window/` split, Wayland/WebKitGTK 2.52 notes & hibernation
- **[Passkeys (caBLEv2)](docs/wiki/Passkeys-caBLEv2.md)** — Pure-Rust iPhone Face ID passkey deep-dive & sequence diagram
- **[Security & Privacy](docs/wiki/Security-and-Privacy.md)** — Private window isolation matrix, `BRIDGE_TOKEN` defense & update hygiene
- **[Configuration & Keyboard Workflow](docs/wiki/Configuration-and-Keyboard-Workflow.md)** — `config.toml` reference, Opera bangs, `Ctrl+K` commands & shortcuts
- **[FAQ & Comparisons](docs/wiki/FAQ-and-Comparisons.md)** — Honest comparison vs GNOME Web, Firefox, Chromium & Servo

## Features (v0.1 — M0 through M4 + Stabilization Complete)

### Native Chrome & Ergonomics
- **Restrained `libadwaita` UI** — `AdwTabBar` with drag-to-reorder, loading spinners, live audio speaker click-to-mute indicators, right-click tab context menu (Pin, Mute, Duplicate, Close Other Tabs), Safari-style `AdwTabOverview` grid, centered pill omnibox with embedded bookmark star, progressive-disclosure Downloads button, GNOME light/dark + accent sync, High Contrast & Reduced Motion support, and screen-reader accessible labels
- **Address Bar Autocomplete & History Management** — Non-intrusive omnibox dropdown of visited URLs & bookmarks (`↑`/`↓`/`Enter`/`Esc`) with inline per-item `×` deletion, `Manage History`, and `Clear History` with native `AdwAlertDialog` confirmation (completely disabled in Private windows)
- **Instant Local Speed Dial** (`cavatina://speeddial`) backed by SQLite with 1-click bookmarking & Speed Dial pinning (`Ctrl+D`)
- **`Ctrl+K` Quick Switcher** — Instant in-memory fuzzy search across Open Tabs, Bookmarks, History, and `>` commands (`>new`, `>priv`, `>reopen`, `>print`, `>copy`, `>hiber`, `>adblock`, `>refresh`, `>overview`, `>dev`) with focus restoration
- **Classic-Opera `F4` Side Panel** — Hidden-by-default collapsible drawer (`AdwOverlaySplitView`) for Bookmarks & History with live filter search, per-item deletion, and confirmed bulk Clear All History
- **Classic-Opera Keyword Bangs** (`g`, `gh`, `rs`, `crates`, `mdn`, `ddg`) customizable via TOML
- **Everyday Polish** — Two-finger trackpad Back/Forward swipe gestures, bottom-left hover URL preview pill, `target="_blank"` & middle-click new tabs, right-click *Open Link in New Private Window*, Find-in-Page (`Ctrl+F`), Print / Save to PDF (`Ctrl+P`), Copy Current URL (`Ctrl+Shift+C`), per-site zoom (`Ctrl++` / `Ctrl+-` / `Ctrl+0`), native crashed-tab recovery view, compact Downloads popover (size, speed, ETA, auto-close blank download tabs, Open Folder, active-window guard), and a 1-page `Ctrl+,` Preferences dialog

### Passkeys, Privacy & Performance
- **Native iPhone / Mobile Passkeys (`caBLEv2`)** — Built-in WebAuthn QR modal + BlueZ BLE proximity + Face ID confirmation, including discoverable passkeys (`userHandle` CTAP2 `0x04`) verified live on `webauthn.io`, `github.com`, and `dash.cloudflare.com`
- **Built-in Ad & Tracker Blocker** — `adblock-rust` compiles EasyList/EasyPrivacy into WebKit's native binary `WebKitUserContentFilterStore` (`<2ms` warm mmap load, automatic 24h background refresh, atomic generation swap with rollback, live Shield icon/caption reflecting actual loaded shard state) + WebKit Intelligent Tracking Prevention (ITP)
- **Private / Incognito Windows (`Ctrl+Shift+N`)** — Subtle header/omnibox tint, isolated `WebKitNetworkSession::new_ephemeral()` with ITP enabled, isolated downloads, zero history/zoom/session persistence, ignored Normal adblock allowlist, and redacted `[private]` logs
- **Multi-Window Sessions, Crash Recovery Page & Tab Hibernation** — Multi-window (`Ctrl+N`) session persistence, native GTK4/`libadwaita` **Session Recovery** main page on unexpected quit, Safari-style **`≡ → Reopen Last Session`**, and an automatic 30-second idle sweep that drops inactive background `WebView`s while snapshotting in-RAM `WebViewSessionState`
- **Fail-Closed Per-Origin Permissions & TLS Interstitial** — Quiet slide-down Allow/Deny banner (HTTPS/`localhost` only, respecting Reduced Motion), plus a strict CSP matte TLS certificate error page
- **Tuned WebKitGTK 6.0 + LTO Release Binary** — `CacheModel::WebBrowser`, GPU 2D Canvas/WebGL, bfcache, memory pressure bounds, composited fixed/sticky scrolling (`AcceleratedCompositingForFixedPosition` + synchronized frame scroll to prevent sticky-header flicker under Wayland fractional scaling), thin LTO + symbol stripping (`~10 MiB`), and Mesa `gl` renderer default on Linux
- **Desktop Integration & Atomic Upgrades** — Custom SVG logo, freedesktop `.desktop` launcher, `GApplication` single-instance URL handling (`cavatina https://...` / `--private`), `just install-desktop` (atomically upgrades `~/.local/bin/cavatina` while preserving cookies, cache, bookmarks, and config), and `cargo-deb` packaging metadata

## Security Highlights

- **Strict Rust Lints** — Edition 2024 with `forbid(unsafe_code)` and `deny(clippy::unwrap_used, clippy::expect_used)` across all workspace crates (including tests)
- **Hardened WebAuthn JS Bridge** — Fresh 256-bit CSPRNG per-WebView token injected strictly into `TopFrame` at document start without passing through `JSON.stringify`, verified in constant time, single-flight ceremony lock, 64 KiB payload cap, PSL `rpId` checks, and auto-cancel on cross-origin navigation or destroy
- **Scheme & Navigation Isolation** — `cavatina://` registered `display_isolated` + `no_access`, strict `decide-policy` scheme allowlist, `is_user_gesture()` popup guard, and `default-src 'none'` CSP on internal HTML pages
- **Hygiene & Privacy** — Unicode BiDi/RTLO stripping, redacted logs (`redact.rs`), non-overwriting downloads capped at 6 concurrent transfers, SSRF-validated HTTPS adblock refreshes, atomic `0600` config writes, `deny.toml` license/source policy, and weekly Dependabot checks

See [`SECURITY.md`](SECURITY.md) for vulnerability reporting and WebKitGTK security-update monitoring.

## Prerequisites

On Ubuntu 26.04 or compatible Debian-based distributions:

```bash
sudo apt install -y libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev libdbus-1-dev libssl-dev gstreamer1.0-plugins-bad nodejs desktop-file-utils
```

Ensure a Rust toolchain (edition 2024) is installed via [rustup](https://rustup.rs/). `nodejs` and `desktop-file-utils` (`desktop-file-validate`) are used by `just check`. [`just`](https://github.com/casey/just) and [`cargo-nextest`](https://nexte.st/) are optional task-runner conveniences; dependency hygiene tools (`cargo-audit`, `cargo-deny`, `cargo-machete`) can be installed via [`mise`](https://mise.jdx.dev/) (`mise use -g cargo-audit cargo-deny "cargo:cargo-machete"`).

## Build, Run & Install

Using `just`:

```bash
# Run fmt, JS syntax, desktop-file validation, locked clippy, and nextest across the workspace
just check

# Run Rust advisory, license, ban, and unused-dependency checks (cargo audit/deny/machete)
just check-hygiene

# Inspect installed GTK4/libadwaita/WebKitGTK versions and pending Ubuntu apt updates
just check-webkit-security

# Build and launch the optimized release binary
just run

# Build and launch an unoptimized debug build for fast iteration
just dev

# Check and test only browser-core (no GTK/WebKit dev headers required)
just check-core

# Install or atomically upgrade release binary, .desktop launcher, and SVG icon into ~/.local
just install-desktop

# Uninstall user-level launcher and binary from ~/.local
just uninstall-desktop
```

See [`CONTRIBUTING.md`](CONTRIBUTING.md) for full contributor checks.

Without `just` (plain `cargo`):

```bash
# Full workspace check & test (locked)
cargo fmt --all -- --check
node --check crates/shell-gtk/src/webauthn_shim.js
desktop-file-validate assets/dev.titanmaru.Cavatina.desktop
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --workspace

# Release run
RUST_LOG=info cargo run --locked --release -p shell-gtk --bin cavatina

# Optional: build a .deb package (requires cargo-deb)
cargo deb -p shell-gtk
```

## Configuration

Cavatina reads configuration from `~/.config/cavatina/config.toml` (falling back to built-in defaults if the file is absent), or press `Ctrl+,` inside the browser for common settings. Copy [`config.example.toml`](config.example.toml) to customize bangs or filter lists:

```bash
mkdir -p ~/.config/cavatina
cp config.example.toml ~/.config/cavatina/config.toml
```

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+L` | Focus omnibox |
| `Ctrl+K` | Quick Switcher (tabs, bookmarks, history, `>` commands) |
| `Ctrl+D` | Bookmark page / pin to Speed Dial |
| `Ctrl+F` | Find in page (`Ctrl+G`/`F3` next, `Ctrl+Shift+G`/`Shift+F3` previous, `Esc` close) |
| `F4` | Toggle Bookmarks & History side panel |
| `Ctrl+T` | New tab (Speed Dial) |
| `Ctrl+W` | Close current tab |
| `Ctrl+Shift+T` | Reopen last closed tab |
| `Ctrl+1`–`Ctrl+8` / `Ctrl+9` | Switch to tab 1–8 / last tab |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Next / previous tab (`Ctrl+PageDown` / `Ctrl+PageUp` also work) |
| `Ctrl+N` | New browser window |
| `Ctrl+Shift+N` | New Private (ephemeral) window |
| `Ctrl+Shift+O` | Toggle Tab Overview grid |
| `Ctrl+P` | Print / Save page as PDF |
| `Ctrl+Shift+C` | Copy current page URL |
| `Ctrl++` / `Ctrl+-` / `Ctrl+0` | Zoom in / Zoom out / Reset zoom (saved per site) |
| `Ctrl+R` / `F5` | Reload page |
| `Alt+Left` / `Alt+Right` | Back / Forward (also two-finger trackpad swipe) |
| `Ctrl+,` | Open Preferences & Clear Browsing Data |

## License

Cavatina is licensed under the [MIT License](LICENSE). The minimally patched vendored copy of `webauthn-authenticator-rs` under `vendor/webauthn-authenticator-rs/` remains under **MPL-2.0** (see `vendor/webauthn-authenticator-rs/PATCHES.md`).
