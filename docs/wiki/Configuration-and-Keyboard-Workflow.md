# Configuration & Keyboard Workflow

Cavatina works out of the box with zero configuration, or you can press `Ctrl+,` for common settings or edit `~/.config/cavatina/config.toml` (copy [`config.example.toml`](../../config.example.toml)).

## `config.toml` Reference

| Key | Default | Description |
| --- | --- | --- |
| `homepage` | `"cavatina://speeddial"` | Initial URL opened in new windows or when submitting an empty omnibox. |
| `default_search_url` | `"https://duckduckgo.com/?q={}"` | Default search template (`{}` is replaced with the percent-encoded query). |
| `hibernation_timeout_secs` | `900` | Inactivity duration (seconds) before idle background tabs hibernate (`0` disables). |
| `restore_session` | `true` | Reopen tabs from your previous normal session on startup. |
| `color_scheme` | `"system"` | UI appearance: `"system"`, `"light"`, or `"dark"`. |
| `disable_dmabuf` | `false` | If `true`, logs a reminder to launch with `WEBKIT_DISABLE_DMABUF_RENDERER=1` for misbehaving GPU drivers. |
| `adblock_enabled` | `true` | Enables built-in binary WebKit content blocking. |
| `adblock_list_urls` | EasyList + EasyPrivacy | HTTPS Adblock Plus filter list URLs refreshed automatically every 24 hours. |
| `[bangs]` | `g`, `gh`, `rs`, `crates`, `mdn`, `ddg` | Classic-Opera keyword search templates (e.g. `rs tokio` or `gh libadwaita`). |

## `Ctrl+K` Quick Switcher & Commands

Press `Ctrl+K` to fuzzy-search Open Tabs, Bookmarks, History (omitted in Private windows), or run commands prefixed with `>`:

- `>new` — Open a new Normal window
- `>priv` — Open a new Private (ephemeral) window
- `>reopen` — Reopen last saved normal session (hidden in Private windows)
- `>print` — Print / Save page as PDF
- `>copy` — Copy current page URL
- `>hiber` — Hibernate idle background tabs immediately
- `>adblock` — Toggle global ad & tracker blocker
- `>refresh` — Trigger background filter list refresh
- `>overview` — Toggle Tab Overview grid
- `>dev` — Open WebKit Developer Tools

## Full Keyboard Shortcuts

| Shortcut | Action |
| --- | --- |
| `Ctrl+L` | Focus omnibox |
| `Ctrl+K` | Quick Switcher |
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
| `Ctrl+,` | Open Preferences |
| `Ctrl+Q` | Quit Cavatina |
| `F12` | Open Developer Tools |
| `Esc` | Layered close & focus restore: Find bar → Side panel → Omnibox dropdown → Omnibox reset & WebView focus |

## Safe Upgrades & Isolated Profiles

- **Atomic upgrade:** Run `just install-desktop` to replace `~/.local/bin/cavatina` atomically without touching cookies, cache, `browser.db`, or `config.toml`.
- **Isolated test profile:** Never test experimental builds against your daily profile. Override XDG paths:
  ```bash
  TMP_XDG=$(mktemp -d)
  XDG_DATA_HOME="$TMP_XDG/data" XDG_CONFIG_HOME="$TMP_XDG/config" XDG_CACHE_HOME="$TMP_XDG/cache" \
    cargo run --locked -p shell-gtk --bin cavatina
  ```
- **Single-instance launch flags:** `cavatina https://example.com` opens in an existing Normal window; `cavatina --private [URL...]` always opens in a Private window and never silently enters Normal browsing.
