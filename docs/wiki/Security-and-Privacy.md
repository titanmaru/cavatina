# Security & Privacy

Cavatina enforces defense-in-depth at compile time, at the WebView boundary, on disk, and in diagnostic logs.

## Compile-Time Lints (All Workspace Crates)

Defined in the root `Cargo.toml` and applied everywhere (including unit tests):

- `unsafe_code = "forbid"`
- `clippy::unwrap_used = "deny"`
- `clippy::expect_used = "deny"`

## Private Window Isolation Matrix

| Data / Surface | Normal Window | Private Window (`Ctrl+Shift+N`) |
| --- | --- | --- |
| Cookies, cache, site storage, ITP | Persistent default `WebKitNetworkSession` (`<data_dir>/cookies/cookies.sqlite` in `0700` dir) | Ephemeral `WebKitNetworkSession::new_ephemeral()` with ITP enabled (never creates Normal `cookies/` dir) |
| Downloads | Process-wide `NormalDownloadRouter` (single destination decision) | Isolated per-window ephemeral session; cancelled on close |
| Browsing history writes | Recorded (`http`/`https`) | Never written |
| Omnibox autocomplete / Side Panel / `Ctrl+K` history | Enabled | Disabled / omitted |
| Per-site zoom (`site_prefs`) | Read & persisted | Neither read nor written |
| Session snapshots (`sessions` / `last_session`) | Persisted across restarts | Never written; *Reopen Last Session* hidden |
| Permission banner state | Per-window | Per-window (fail-closed on disallowed origins) |
| Adblock allowlist | Persistent `adblock_allowlist` table | Ignored; ephemeral per-window pause only |
| Preferences *Clear Cookies & Cache* | Default session | Scoped strictly to that Private session (with `AdwAlertDialog` confirm) |
| Preferences *Clear Browsing History* | Shown (with `AdwAlertDialog` confirm) | Hidden |
| Diagnostic logs | URLs/hosts/errors redacted (`redact.rs`) | All Private identifiers redacted to `"[private]"` |
| General `config.toml` preferences | Read/write | Intentionally shared (search engine, bangs, theme, hibernation timeout, global adblock toggle) |
| Bookmarks & Speed Dial | Read/write | Intentionally shared (read-only/user-managed) |

## Atomic History & Session Clearing

Clearing browsing history always runs through `SessionCoordinator::clear_browsing_history()` (`Storage::clear_history_and_sessions()`), which atomically wipes `history`, `last_session`, and `sessions` in one SQLite transaction, dismisses any visible crash-recovery placeholders, preserves ordinary open tabs, and pauses session re-persistence until post-clear browsing activity — preventing cleared URLs from resurrecting across restarts or unexpected exits.

## WebView & Navigation Boundaries

- **Internal scheme (`cavatina://`):** Registered `display_isolated` + `no_access`. All internal HTML pages (Speed Dial, TLS certificate error page, 404) enforce `default-src 'none'` CSP and HTML-escape untrusted data.
- **Navigation policy:** Strict `decide-policy` scheme allowlist (`http`, `https`, `blob`, `about:blank`, `about:srcdoc`) and `is_user_gesture()` popup guard. External desktop URL opens (`GApplication::open`) accept only `http`/`https` with a non-empty host.
- **Display sanitization:** Control characters and Unicode BiDi/BOM overrides (`\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`, `\u{200E}`, `\u{200F}`, `\u{061C}`, `\u{FEFF}`) are stripped from untrusted titles, URLs, filenames, hover previews, and permission origins.
- **Permissions:** Fail-closed per-origin banner allowing requests only from `https://` or `http://localhost` domains.

## Storage, Downloads & Network Hygiene

- **Unix permissions:** Local config, SQLite DB, and cache directories enforce `0700`/`0600`.
- **Atomic config persistence:** `config.toml` writes go to an `O_CREAT | O_EXCL` (`0600`) sibling temp file, `fsync`, atomic `rename`, and parent-dir `fsync`, cleaning up on error.
- **Downloads:** Server-suggested filenames are sanitized against path traversal and dotfiles, never overwrite existing files (` (n)` suffixing), and are capped at 6 concurrent transfers.
- **Adblock list refresh:** HTTPS-only via `ureq` (`TlsProvider::NativeTls`) with hop-by-hop redirect SSRF validation blocking loopback, localhost, private, and link-local addresses, plus a 32 MiB combined download cap.
- **SQLite safety:** Parameterized queries (`rusqlite::params![]`), escaped `LIKE` wildcards, and idempotent migrations.

## Supply Chain & WebKitGTK Security Updates

Because Cavatina dynamically links against Ubuntu's system **WebKitGTK 6.0**, **GTK4**, and **libadwaita** rather than bundling a browser engine:

- Keep OS security updates active (`unattended-upgrades` or `sudo apt update && sudo apt upgrade`).
- Track WebKitGTK advisories: <https://ubuntu.com/security/notices?package=webkit2gtk>
- Run local checks anytime:
  ```bash
  just check-webkit-security
  just check-hygiene
  ```

Rust dependencies are governed by `deny.toml` (`cargo deny check`), audited with `cargo audit`, checked for unused workspace crates with `cargo machete crates`, and monitored weekly via `.github/dependabot.yml`. See [`SECURITY.md`](../../SECURITY.md) for vulnerability reporting.
