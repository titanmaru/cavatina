# Cavatina

A fast, minimal, keyboard-first web browser written in Rust for Linux (Wayland / GNOME) — a classic Opera / Netscape restomod for 2026 pairing native `libadwaita` chrome, pure-Rust iPhone Face ID passkeys, built-in binary adblocking, and zero telemetry/AI/crypto bloat.

## Architecture

Cavatina separates browser core logic, passkey authentication, and platform UI across three workspace crates:

- **`crates/browser-core`** — Pure Rust with zero GUI or browser-engine dependencies:
  - TOML configuration (`~/.config/cavatina/config.toml`)
  - Bundled SQLite storage (`~/.local/share/cavatina/browser.db`) with idempotent migrations for bookmarks, history, per-site zoom preferences, and session snapshots
  - Multi-workspace and tab state machine (pinning, closed-tab stack, idle hibernation scheduler)
  - Omnibox URL, domain, and classic-Opera bang resolver with fuzzy suggestion ranking
  - `adblock-rust` compiler converting Adblock Plus lists into sharded WebKit Content Blocking JSON with SSRF-validated HTTPS refresh
- **`crates/passkey-bridge`** — Pure-Rust WebAuthn hybrid transport (`caBLEv2`) engine using BlueZ BLE proximity, encrypted P-256 Noise WebSocket tunnel, W3C origin & Public Suffix List (`psl`) `rpId` validation, CTAP2 `userHandle` (`0x04`) discoverable passkey support, and QR matrix encoding (zero `/dev/uhid`, zero `sudo`, zero external daemon required).
- **`crates/shell-gtk`** — Thin native GTK4 + `libadwaita` (`AdwTabView`, `AdwTabBar`, `AdwTabOverview`, `AdwOverlaySplitView`) + WebKitGTK 6.0 Wayland shell with an authenticated WebAuthn Promise bridge and native `AdwDialog` QR modal. Keeping `browser-core` and `passkey-bridge` decoupled makes it possible to add an alternative Chromium/CEF shell (`shell-cef`) in the future without rewriting core logic.

## Features (v0.1 — M0 through M4 Complete)

### Native Chrome & Ergonomics
- **Restrained `libadwaita` UI** — `AdwTabBar` with drag-to-reorder, loading spinners, live audio speaker click-to-mute indicators, right-click tab context menu (Pin, Mute, Duplicate, Close Other Tabs), Safari-style `AdwTabOverview` grid, centered pill omnibox with embedded bookmark star, progressive-disclosure Downloads button, and GNOME light/dark + accent sync
- **Address Bar Autocomplete & History Management** — Non-intrusive omnibox dropdown of previously visited URLs & bookmarks (`↑`/`↓`/`Enter`/`Esc`) with inline per-item `×` deletion, `Manage History`, and `Clear History` (completely disabled in Private windows)
- **Instant Local Speed Dial** (`cavatina://speeddial`) backed by SQLite with 1-click bookmarking & Speed Dial pinning (`Ctrl+D`)
- **`Ctrl+K` Quick Switcher** — Instant in-memory fuzzy search across Open Tabs, Bookmarks, History, and `>` commands (`>new`, `>priv`, `>reopen`, `>print`, `>copy`, `>hiber`, `>adblock`, `>refresh`, `>overview`, `>dev`)
- **Classic-Opera `F4` Side Panel** — Hidden-by-default collapsible drawer (`AdwOverlaySplitView`) for Bookmarks & History with live filter search, per-item deletion, and bulk Clear All History
- **Classic-Opera Keyword Bangs** (`g`, `gh`, `rs`, `crates`, `mdn`, `ddg`) customizable via TOML
- **Everyday Polish** — Two-finger trackpad Back/Forward swipe gestures, bottom-left hover URL preview pill, `target="_blank"` & middle-click new tabs, right-click *Open Link in New Private Window*, Find-in-Page (`Ctrl+F`), Print / Save to PDF (`Ctrl+P`), Copy Current URL (`Ctrl+Shift+C`), per-site zoom (`Ctrl++` / `Ctrl+-` / `Ctrl+0`), native crashed-tab recovery view, compact Downloads popover (size, speed, ETA, auto-close blank download tabs, Open Folder), and a 1-page `Ctrl+,` Preferences dialog (Search Engine, Session Restore, Auto-Hibernate, Appearance, Clear History & Last Session, Clear Cookies & Cache)

### Passkeys, Privacy & Performance
- **Native iPhone / Mobile Passkeys (`caBLEv2`)** — Built-in WebAuthn QR modal + BlueZ BLE proximity + Face ID confirmation, including discoverable passkeys (`userHandle` CTAP2 `0x04`) verified live on `webauthn.io`, `github.com`, and `dash.cloudflare.com`
- **Built-in Ad & Tracker Blocker** — `adblock-rust` compiles EasyList/EasyPrivacy into WebKit's native binary `WebKitUserContentFilterStore` (`<2ms` warm mmap load, automatic 24h background refresh, live header Shield popover with global toggle & per-site allowlist) + WebKit Intelligent Tracking Prevention (ITP)
- **Private / Incognito Windows (`Ctrl+Shift+N`)** — Isolated `WebKitNetworkSession::new_ephemeral()` with ITP enabled, isolated downloads, zero history recording, zero omnibox autocomplete queries, and zero session persistence
- **Multi-Window Sessions, Crash Recovery Page & Tab Hibernation** — Multi-window (`Ctrl+N`) session persistence, native GTK4/`libadwaita` **Session Recovery** main page on unexpected quit (replacing Speed Dial so you choose *Restore Previous Session* or *Start New Session*), Safari-style **`≡ → Reopen Last Session`** on demand, and an automatic 30-second idle sweep that drops inactive background `WebView`s (skipping active, pinned, and audible tabs) while snapshotting in-RAM `WebViewSessionState` so auto-wake restores Back/Forward history and scroll position
- **Fail-Closed Per-Origin Permissions & TLS Interstitial** — Quiet slide-down Allow/Deny banner for Mic, Camera, Screen Share, Notifications, Clipboard, Location, and Pointer Lock (HTTPS/`localhost` only), plus a strict CSP matte TLS certificate error page
- **Tuned WebKitGTK 6.0 + LTO Release Binary** — `CacheModel::WebBrowser`, GPU 2D Canvas/WebGL, bfcache, memory pressure bounds, composited fixed/sticky scrolling (`AcceleratedCompositingForFixedPosition` + synchronized frame scroll to eliminate sticky-header flicker under Wayland fractional scaling), thin LTO + symbol stripping (`~10M` release binary), and Mesa `gl` renderer default on Linux to prevent Intel Meteor Lake Vulkan DMA-BUF glitches
- **Desktop Integration & Atomic Upgrades** — Custom SVG logo, freedesktop `.desktop` launcher, `GApplication` single-instance URL handling (`cavatina https://...` / `--private`), `just install-desktop` (atomically upgrades `~/.local/bin/cavatina` while preserving all cookies, cache, bookmarks, and config), and `cargo-deb` packaging metadata

## Security Architecture

- **Strict Rust Lints** — Edition 2024 with `forbid(unsafe_code)` and `deny(clippy::unwrap_used, clippy::expect_used)` across all workspace crates (including tests)
- **Hardened WebAuthn JS Bridge** — Fresh 256-bit CSPRNG per-WebView token injected strictly into `TopFrame` at document start, assembled without passing the token through `JSON.stringify` (defeating `Object.prototype.toJSON` / `String.prototype.toJSON` exfiltration), verified in constant time in Rust, single-flight ceremony lock, 64 KiB payload cap, PSL `rpId` verification, and automatic cancel on cross-origin navigation or tab close
- **Scheme & Navigation Isolation** — `cavatina://` registered `display_isolated` + `no_access`, strict `decide-policy` scheme allowlist, `is_user_gesture()` popup guard, and `default-src 'none'` CSP on all internal HTML pages (Speed Dial, TLS error, 404)
- **Download & SSRF Hygiene** — Unicode BiDi/RTLO & control-char stripping across filenames, hover URLs, titles, and permission origins; non-overwriting downloads capped at 6 concurrent transfers; hop-by-hop HTTPS redirect SSRF validation blocking loopback/localhost/private/link-local targets on adblock refreshes; `0700`/`0600` Unix permissions on local config, SQLite DB, and cache directories

## Roadmap (Future / Optional)

- **Optional `crates/shell-cef` (Chromium / Blink backend)** — Only if Widevine DRM or 100% Figma/WebRTC parity is needed; reuses `browser-core` and `passkey-bridge` unchanged
- **Optional USB FIDO2 coexistence** — Physical YubiKey / security key support alongside iPhone `caBLEv2` via `fido-hid-rs`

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

# Install release binary, .desktop launcher, and SVG icon into ~/.local
just install-desktop

# Uninstall user-level launcher and binary from ~/.local
just uninstall-desktop
```

See [`SECURITY.md`](SECURITY.md) for WebKitGTK security-update monitoring and [`CONTRIBUTING.md`](CONTRIBUTING.md) for full contributor checks.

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
| `F12` | Open WebKit Developer Tools |
| `Ctrl+Q` | Quit Cavatina (snapshots all open normal windows cleanly) |

## License & Third-Party Notices

- Cavatina source code is licensed under the [MIT License](LICENSE).
- `vendor/webauthn-authenticator-rs` is a minimally patched copy of [`webauthn-authenticator-rs`](https://github.com/kanidm/webauthn-rs) v0.6.3 under the **MPL-2.0** license (see [`vendor/webauthn-authenticator-rs/PATCHES.md`](vendor/webauthn-authenticator-rs/PATCHES.md) for the 3-file CTAP2 `userHandle` modification).
- Default adblock filter lists (EasyList / EasyPrivacy) are fetched from their upstream HTTPS URLs at runtime and are not bundled in this repository.
