# Cavatina Wiki

Welcome to the **Cavatina** documentation — a fast, minimal, keyboard-first Rust web browser for Linux (Wayland / GNOME).

Cavatina pairs native GTK4 + `libadwaita` chrome with WebKitGTK 6.0, pure-Rust iPhone Face ID passkeys (`caBLEv2`), compiled binary adblocking (`adblock-rust` + `WebKitUserContentFilterStore`), and strict Private window isolation.

| Speed Dial & Matte Chrome | `Ctrl+K` Quick Switcher |
| --- | --- |
| ![Cavatina Speed Dial and matte libadwaita chrome](../screenshots/speed-dial.png) | ![Cavatina Ctrl+K Quick Switcher](../screenshots/quick-switcher.png) |

## What Makes Cavatina Different

- **Native Linux desktop citizenship** — ~10 MiB thin-LTO release binary using native `libadwaita` widgets (`AdwTabBar`, `AdwTabOverview`, `AdwOverlaySplitView`, `AdwPreferencesDialog`, `AdwAlertDialog`).
- **Built-in iPhone / mobile passkeys (`caBLEv2`)** — Works natively in Rust via BlueZ BLE + Noise P-256 WebSocket without `/dev/uhid`, `sudo`, or external daemons.
- **Fast binary adblocking** — Warm mmap filter loading (`<2ms`) with SSRF-safe HTTPS background updates and atomic generation swaps.
- **Calm, opinionated UX** — Zero AI sidebars, crypto wallets, telemetry, or toolbar clutter.

## Quick Start (Ubuntu 26.04 LTS)

```bash
sudo apt install -y libgtk-4-dev libadwaita-1-dev libwebkitgtk-6.0-dev libdbus-1-dev libssl-dev gstreamer1.0-plugins-bad nodejs desktop-file-utils
just install-desktop
```

`just install-desktop` atomically installs/upgrades `~/.local/bin/cavatina`, the `.desktop` launcher, and SVG icon while preserving your cookies, cache, bookmarks, history, and `config.toml`.

## Guides

- **[Architecture](Architecture.md)** — Crate boundaries, `window/` decomposition, Wayland/WebKitGTK 2.52 invariants, hibernation, and atomic adblock generations
- **[Passkeys (caBLEv2)](Passkeys-caBLEv2.md)** — How pure-Rust iPhone Face ID passkeys work on Linux end to end
- **[Security & Privacy](Security-and-Privacy.md)** — Private window isolation matrix, WebAuthn JS bridge hardening, redaction, and update hygiene
- **[Configuration & Keyboard Workflow](Configuration-and-Keyboard-Workflow.md)** — `config.toml` reference, Opera bangs, `Ctrl+K` commands, shortcuts, and isolated testing
- **[FAQ & Comparisons](FAQ-and-Comparisons.md)** — How Cavatina compares to GNOME Web, Firefox, Chromium, and Servo
