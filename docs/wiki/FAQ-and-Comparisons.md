# FAQ & Comparisons

## How Cavatina Compares

| Browser | Engine | Native GNOME/libadwaita | Binary / Install Footprint | Linux iPhone Passkeys (`caBLEv2`) | Built-in Binary Adblock | Extensions & Widevine DRM |
| --- | --- | --- | --- | --- | --- | --- |
| **Cavatina** | WebKitGTK 6.0 (system) | Yes (`libadwaita` 1.9+) | ~10 MiB (uses system WebKit) | **Built-in pure Rust** (zero `/dev/uhid`, zero `sudo`) | Yes (`adblock-rust` → WebKit binary store) | No (by design) |
| **GNOME Web (Epiphany)** | WebKitGTK 6.0 (system) | Yes | Small (uses system WebKit) | No native `caBLEv2` | Yes (WebKit filters) | Limited / No DRM |
| **Firefox** | Gecko | GTK3/CSD (not `libadwaita`) | Large (bundled engine) | Limited/platform-dependent | Via uBlock Origin extension | Yes |
| **Chromium / Brave** | Blink | GTK/custom chrome | Very large (bundled engine) | Yes (bundled hybrid stack) | Brave Shields / extensions | Yes |
| **Ladybird / Servo** | Custom (in progress) | Custom / experimental | Medium–large (bundled) | Not generally available | Early / partial | Early / No DRM |

*Comparison focuses on Linux desktop trade-offs as of Cavatina v0.1.*

## Frequently Asked Questions

### Why WebKitGTK 6.0 instead of Chromium / CEF?
Using the host OS WebKitGTK keeps Cavatina's binary around ~10 MiB, avoids bundling a 150+ MiB browser engine, inherits Ubuntu's `unattended-upgrades` security patching, and integrates cleanly with GTK4 + `libadwaita` on Wayland. Because `browser-core` and `passkey-bridge` have zero WebKit/GTK dependencies, an optional Chromium/CEF shell remains architecturally possible if ever desired.

### What about Widevine DRM (Netflix, Spotify web) and Figma?
WebKitGTK does not ship Google's proprietary Widevine CDM, so DRM-protected streaming sites require Firefox or Chromium. Canvas-heavy proprietary apps like Figma work best-effort under WebKitGTK, not at 100% Chromium parity. Cavatina is upfront about these trade-offs rather than hiding them behind bloated workarounds.

### Why are there no Chrome or Firefox extensions?
Extension APIs add massive API maintenance and security surface area. Cavatina ships the essentials most users install extensions for directly in Rust: compiled ad/tracker blocking with per-site allowlist, keyword bangs, Speed Dial, Side Panel, Quick Switcher, and tab hibernation.

### Does Cavatina work on non-Ubuntu Linux distros?
Ubuntu 26.04 LTS (Wayland / GNOME) is the tested baseline, especially for WebKitGTK 2.52 + GTK 4.22 + `libadwaita` 1.9. Any Linux distro packaging compatible versions of `gtk4`, `libadwaita-1`, `webkitgtk-6.0`, `dbus`, and `openssl` dev headers should build and run Cavatina. Note that `caBLEv2` passkeys also require a Bluetooth adapter running BlueZ.

### Why is `webauthn-authenticator-rs` vendored?
`vendor/webauthn-authenticator-rs/` carries a minimal MPL-2.0 patch on top of v0.6.3 for discoverable passkey `userHandle` (CTAP2 map key `0x04`) and transport-level cancellation hooks (`connect_cable_tunnel`, `Tunnel::into_authenticator_with`). Every patch is documented in `vendor/webauthn-authenticator-rs/PATCHES.md`.

### How do I upgrade without losing my data?
Run `just install-desktop`. It builds the release binary and atomically replaces `~/.local/bin/cavatina`, the `.desktop` entry, and the SVG icon. Your `~/.config/cavatina/config.toml`, `~/.local/share/cavatina/browser.db`, cookies, and WebKit cache are untouched.
