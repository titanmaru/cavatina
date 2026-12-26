---
name: cavatina-shell-ui
description: >-
  Work on Cavatina's GTK4 + libadwaita + WebKitGTK 6.0 shell (`crates/shell-gtk`) while preserving
  its calm Apple/Material matte UI, strict Private window isolation, multi-window SessionCoordinator,
  Pango markup safety, and Ubuntu 26.04 Wayland/WebKitGTK 2.52 rendering fixes.
---

# Cavatina GTK4 / WebKitGTK Shell UI

Use this skill whenever editing `crates/shell-gtk/src/` (windows, tabs, menus, omnibox autocomplete, side panel, recovery page, preferences, downloads, permissions, or WebKitGTK settings).

## 1. Visual & UX Restraint
- **Calm header bar:** Keep top-right chrome minimal (Shield, transient Downloads hidden when empty, Tab Overview, `≡` Menu; `+` lives on `AdwTabBar`). New features belong in `≡`, `Ctrl+K`, `F4`, or `Ctrl+,` — do not add persistent toolbar clutter.
- **Native widgets over JS bridges:** Prefer native GTK4/`libadwaita` views (`session_restore_page.rs`, `prefs_ui.rs`, `quick_switcher.rs`, `side_panel.rs`) over internal HTML pages with JS callbacks whenever user actions mutate browser state.
- **Matte Adwaita surfaces:** Style with `@window_bg_color`, `@view_bg_color`, `@sidebar_bg_color`, `@window_fg_color`, and `@accent_color` in `style.css`. Never use unsupported GTK4 CSS (`backdrop-filter`, `gap`, `cursor`, `user-select`, `@media`).

## 2. WebKitGTK 2.52 & GTK 4.22 Invariants (Do Not Regress)
- **Renderer (`main.rs`):** Keep the zero-`unsafe` one-shot `CommandExt::exec` defaulting `GSK_RENDERER=gl` on Linux unless explicitly set in env (avoids Mesa ANV + WebKitGTK Vulkan DMA-BUF black-triangle corruption on Intel Meteor Lake/Arc).
- **Persistent Normal cookies (`window/webview.rs`):** WebKitGTK 6.0 keeps `WebKitCookieManager` in-memory unless configured; call `configure_normal_cookie_storage_once(is_private)` so Normal windows persist to `<data_dir>/cookies/cookies.sqlite` (`0700` dir) while Private-only launches stay ephemeral and never create the `cookies/` directory.
- **Sticky/fixed scroll smoothness (`window/webview.rs`):** In `configure_webview_settings`, keep `HardwareAccelerationPolicy::Always`, `enable_smooth_scrolling(true)`, `AcceleratedCompositingForFixedPosition = true`, and `ThreadedScrolling = false` (eliminates WebKitGTK 2.52 `ScrollingTreeCoordinated` sticky-header flicker under Wayland fractional scaling).
- **Memory pressure order (`window/webview.rs`):** Always call `set_strict_threshold(0.85)` **before** `set_conservative_threshold(0.6)` (default strict is `0.5`, which triggers a GLib `CRITICAL` assertion if conservative is set first).
- **Clean WebView teardown (`window/tabs.rs` & `window/lifecycle.rs`):** On `connect_close_page`, hibernation, and window `connect_destroy`, clear `entry.webview`, drop `session_state` on close, disconnect global signal handlers, and remove box children so GPU DMA-BUF textures release cleanly.
- **Pango markup safety:** Always set `.use_markup(false)` on `AdwActionRow` displaying dynamic titles, URLs, or file paths; escape `&amp;` in static markup titles (`AdwPreferencesGroup`).
- **BiDi / control stripping:** Strip `char::is_control()` and Unicode BiDi/BOM chars (`\u{202A}..=\u{202E}`, `\u{2066}..=\u{2069}`, `\u{200E}`, `\u{200F}`, `\u{061C}`, `\u{FEFF}`) before displaying untrusted page titles, URLs, filenames, or permission origins.

## 3. Multi-Window, Recovery & Private Mode Rules
- **`SessionCoordinator` (`window/session.rs` + `lib.rs`):**
  - `ensure_initialized_on_startup()` runs lazily on the first Normal launch (pure `--private` launches never mutate `app_state.clean_exit` or `last_session`); `mark_clean_shutdown()` runs in `app.connect_shutdown` and `quit_application()` only when initialized.
  - Route external `GApplication::open` URLs via `session_coord.open_url_in_normal_window()` — never cache a single `primary_opener` that leaks closed windows.
  - Filter `is_recovery == true` tabs out of `save_normal_windows_snapshot()` via `workspace_without_recovery_tabs()`.
  - Never overwrite `sessions` while `recovery_pending` is `true`.
- **Private window checklist (verify every new UI surface):**
  - Ephemeral `WebKitNetworkSession::new_ephemeral()` + `set_itp_enabled(true)`.
  - Zero history writes (`should_record_history(true, _) == false`).
  - Zero history reads in `omnibox_popup.rs`, `side_panel.rs`, and `quick_switcher.rs`.
  - Zero session writes and hide *Reopen Last Session* from Private `≡` menu and `Ctrl+K`.
  - Zero per-site zoom writes to `site_prefs`.
- **History deletion sync:**
  - Clearing all history (from `prefs_ui.rs`, `side_panel.rs`, or `omnibox_popup.rs`) must call `SessionCoordinator::clear_browsing_history()` (`Storage::clear_history_and_sessions()`).
  - Deleting a single history item must delete by exact SQLite `id` (`delete_history_entry(id)`), not sanitized display URL.

## 4. GTK4 `RefCell` & Signal Safety
- Drop all `state.borrow_mut()` guards **before** calling `tab_view.append`, `tab_view.close_page`, `tab_view.close_page_finish`, or `tab_view.set_selected_page`.
- In `SessionCoordinator::save_normal_windows_snapshot()`, clone live `(window, state)` records before iterating and use `state.try_borrow()` to prevent re-entrant borrow panics.
- Unparent child popovers (`omnibox_popup.rs`) on `connect_destroy` to avoid GTK dispose warnings.

## 5. Verification
```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test --workspace
just install-desktop
```
