# Cavatina

A fast, minimal, keyboard-first web browser written in Rust for Linux (Wayland / GNOME), pairing classic-Opera ergonomics with a native `libadwaita` UI and an engine-agnostic Rust core.

## Architecture

Cavatina separates browser logic from the platform UI and rendering engine across two workspace crates:

- **`crates/browser-core`** — Pure Rust with zero GUI or browser-engine dependencies:
  - TOML configuration (`~/.config/cavatina/config.toml`)
  - Bundled SQLite storage (`~/.local/share/cavatina/browser.db`) with idempotent migrations for bookmarks, history, site preferences, and sessions
  - Multi-workspace and tab state machine (pinning, closed-tab stack, idle hibernation scheduler)
  - Omnibox URL, domain, and classic-Opera bang resolver with fuzzy suggestion ranking
- **`crates/passkey-bridge`** — Pure-Rust WebAuthn hybrid transport (`caBLEv2`) engine using BlueZ BLE proximity, encrypted P-256 Noise WebSocket tunnel, W3C origin/PSL `rpId` validation, and QR matrix encoding (zero `/dev/uhid` or external daemon required).
- **`crates/shell-gtk`** — Thin native GTK4 + `libadwaita` (`AdwTabView`, `AdwTabBar`, `AdwTabOverview`) + WebKitGTK 6.0 Wayland shell with an authenticated WebAuthn Promise bridge and native `AdwDialog` QR modal. Keeping `browser-core` and `passkey-bridge` decoupled makes it possible to add an alternative Chromium/CEF shell (`shell-cef`) in the future without rewriting core logic.

## Features (v0.1)

Implemented today:

- **Native `libadwaita` chrome** — `AdwTabBar` with drag-to-reorder and loading spinners, Safari-style `AdwTabOverview` tab grid, centered pill omnibox, and automatic GNOME light/dark + accent color sync
- **Instant local Speed Dial** (`cavatina://speeddial`) backed by SQLite
- **Classic-Opera keyword bangs** (`g`, `gh`, `rs`, `crates`, `mdn`, `ddg`) customizable via TOML
- **Developer & navigation essentials** — Built-in WebKit Developer Tools (`F12`), history recording, and keyboard shortcuts (`Ctrl+T`, `Ctrl+W`, `Ctrl+Shift+T`, `Ctrl+Shift+O`, `Ctrl+L`, `Ctrl+R` / `F5`, `Alt+Left` / `Alt+Right`)
- **Native iPhone / mobile passkeys (caBLEv2)** — Built-in WebAuthn QR modal + BlueZ BLE proximity + Face ID confirmation with per-tab cryptographic token isolation and Public Suffix List `rpId` enforcement
- **Built-in Ad & Tracker Blocker** — `adblock-rust` compiles EasyList/EasyPrivacy into WebKit's native binary `WebKitUserContentFilterStore` (zero-IPC blocking + header shield toggle)
- **Daily-driver ergonomics** — Classic bottom-left hover URL preview pill, `target="_blank"` & middle-click new tabs, Find-in-Page (`Ctrl+F` / `Ctrl+G` / `F3`), and Downloads popover with safe filename sanitization and open-folder launcher
- **Strict Rust hygiene** — Edition 2024 with `forbid(unsafe_code)` and `deny(clippy::unwrap_used, clippy::expect_used)`

## Roadmap (Planned)

- **M3**: Session restore, `Ctrl+D` bookmark/Speed Dial toggle, `Ctrl+K` quick switcher (tabs + bookmarks + history + commands), Private/Incognito window (`Ctrl+Shift+N`), and live idle tab hibernation
- **M4**: Custom logo, `.desktop` launcher & `.deb` packaging (`cargo-deb`), per-origin permissions banner, and TLS error page
- **Future**: Optional `shell-cef` backend for Widevine DRM and full Blink parity

## Prerequisites

On Ubuntu 26.04 or compatible Debian-based distributions:

```bash
sudo apt install -y libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev libdbus-1-dev libssl-dev gstreamer1.0-plugins-bad
```

Ensure a Rust toolchain (edition 2024) is installed via [rustup](https://rustup.rs/). [`just`](https://github.com/casey/just) and [`cargo-nextest`](https://nexte.st/) are optional task-runner conveniences.

## Build & Run

Using `just`:

```bash
# Run clippy and tests across the full workspace
just check

# Build and launch the optimized release binary
just run

# Build and launch an unoptimized debug build for fast iteration
just dev

# Check and test only browser-core (no GTK/WebKit dev headers required)
just check-core
```

Without `just` (plain `cargo`):

```bash
# Full workspace check & test
cargo clippy --all-targets -- -D warnings
cargo test --workspace

# Release run
RUST_LOG=info cargo run --release -p shell-gtk --bin cavatina

# Debug run
RUST_LOG=info cargo run -p shell-gtk --bin cavatina

# Core-only check & test
cargo clippy -p browser-core --all-targets -- -D warnings
cargo test -p browser-core
```

## Configuration

Cavatina reads configuration from `~/.config/cavatina/config.toml` (falling back to built-in defaults if the file is absent). Copy [`config.example.toml`](config.example.toml) to get started:

```bash
mkdir -p ~/.config/cavatina
cp config.example.toml ~/.config/cavatina/config.toml
```

## Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+L` | Focus omnibox |
| `Ctrl+F` | Find in page (`Ctrl+G`/`F3` next, `Ctrl+Shift+G`/`Shift+F3` previous, `Esc` close) |
| `Ctrl+T` | New tab (Speed Dial) |
| `Ctrl+W` | Close current tab |
| `Ctrl+Shift+T` | Reopen last closed tab |
| `Ctrl+Shift+O` | Toggle Tab Overview grid |
| `Ctrl+R` / `F5` | Reload page |
| `Alt+Left` / `Alt+Right` | Back / Forward |
| `F12` | Open WebKit Developer Tools |

## License

Licensed under the [MIT License](LICENSE).
