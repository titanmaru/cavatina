# Security Policy

## Supported Platform

Cavatina currently targets **Ubuntu 26.04 LTS (Wayland / GNOME)** with system-provided `webkitgtk-6.0` (2.52+), `gtk4` (4.18+), and `libadwaita-1` (1.9+).

## Reporting a Vulnerability

Please report security issues privately rather than opening a public issue:
- Use GitHub **Private Vulnerability Reporting** on this repository (once public), or contact the maintainer (`titanmaru`) directly.
- Include reproduction steps, affected commit SHA, and whether the issue involves Normal mode, Private mode, `caBLEv2` passkeys, adblock fetching, or local SQLite storage.

## Key Security Boundaries

- **Rust workspace lints:** `unsafe_code = "forbid"`, `clippy::unwrap_used = "deny"`, `clippy::expect_used = "deny"`.
- **Private window isolation:** Ephemeral `WebKitNetworkSession` with ITP enabled, no history/session/zoom persistence, isolated adblock pause set, and redacted diagnostic logs (`[private]`).
- **WebAuthn JS bridge:** Per-WebView 256-bit `BRIDGE_TOKEN`, constant-time verification, 64 KiB payload cap, top-frame-only check, single-flight ceremony gate, and Public Suffix List `rpId` validation.
- **Internal scheme & HTML:** `cavatina://` registered `display_isolated` + `no_access` with `default-src 'none'` CSP and HTML/BiDi sanitization.
- **Adblock list refresh:** HTTPS-only `ureq` with `TlsProvider::NativeTls`, hop-by-hop SSRF redirect validation, 32 MiB combined size cap, and atomic generation swaps.

## WebKitGTK & System Library Security Updates

Cavatina links dynamically against the host OS **WebKitGTK 6.0**, **GTK4**, and **libadwaita** libraries rather than bundling a browser engine:
- Keep Ubuntu security updates enabled (`unattended-upgrades` or regular `sudo apt update && sudo apt upgrade`).
- Monitor Ubuntu Security Notices for WebKitGTK: <https://ubuntu.com/security/notices?package=webkit2gtk>
- Run the local check anytime:
  ```bash
  just check-webkit-security
  ```

## Rust Dependency Hygiene

Install the hygiene tools via `mise` and run checks before releases or dependency updates:
```bash
mise use -g cargo-audit cargo-deny "cargo:cargo-machete"
just check-hygiene
```
Dependency policy is enforced via `deny.toml` and updated weekly via `.github/dependabot.yml`.
