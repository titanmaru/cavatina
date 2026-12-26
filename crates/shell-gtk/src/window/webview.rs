use super::actions::open_private_window_at;
use super::session::persist_session_if_normal;
use super::tabs::{open_new_tab, sync_tab_indicator_icon, wake_tab_if_needed};
use super::*;

const SPEED_DIAL_TEMPLATE: &str = include_str!("../speeddial.html");

thread_local! {
    static WEBKIT_RUNTIME_INITIALIZED: Cell<bool> = const { Cell::new(false) };
    static NORMAL_COOKIES_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

fn should_configure_persistent_cookies(is_private: bool) -> bool {
    !is_private
}

pub(super) fn prepare_normal_cookie_storage_path(
    data_dir: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    std::fs::create_dir_all(data_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(data_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let cookie_dir = data_dir.join("cookies");
    std::fs::create_dir_all(&cookie_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&cookie_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(cookie_dir.join("cookies.sqlite"))
}

pub(super) fn configure_normal_cookie_storage_once(is_private: bool) {
    if !should_configure_persistent_cookies(is_private) {
        return;
    }
    if NORMAL_COOKIES_INITIALIZED.with(Cell::get) {
        return;
    }

    let data_dir = match Config::default_data_dir() {
        Ok(dir) => dir,
        Err(err) => {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to resolve data directory for cookie storage");
            return;
        }
    };
    let cookie_path = match prepare_normal_cookie_storage_path(&data_dir) {
        Ok(path) => path,
        Err(err) => {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to prepare persistent cookie directory");
            return;
        }
    };
    let Some(session) = webkit6::NetworkSession::default() else {
        tracing::warn!("default WebKit NetworkSession unavailable for persistent cookie storage");
        return;
    };
    let Some(cookie_mgr) = session.cookie_manager() else {
        tracing::warn!("WebKit CookieManager unavailable for persistent cookie storage");
        return;
    };

    let Some(cookie_path_str) = cookie_path.to_str() else {
        tracing::warn!("persistent cookie storage path is not valid UTF-8; skipping setup");
        return;
    };

    cookie_mgr.set_persistent_storage(cookie_path_str, webkit6::CookiePersistentStorage::Sqlite);
    NORMAL_COOKIES_INITIALIZED.with(|flag| flag.set(true));
    tracing::info!("configured persistent WebKit SQLite cookie storage");
}

pub(super) fn init_webkit_once(storage: &Rc<Storage>) {
    let already = WEBKIT_RUNTIME_INITIALIZED.with(|flag| {
        if flag.get() {
            true
        } else {
            flag.set(true);
            false
        }
    });
    if already {
        return;
    }

    configure_webkit_runtime();
    register_cavatina_scheme(storage);
}

fn configure_webkit_runtime() {
    let mut mem = webkit6::MemoryPressureSettings::new();
    mem.set_memory_limit(1536);
    mem.set_strict_threshold(0.85);
    mem.set_conservative_threshold(0.6);
    mem.set_poll_interval(5.0);
    webkit6::NetworkSession::set_memory_pressure_settings(&mut mem);

    if let Some(session) = webkit6::NetworkSession::default() {
        session.set_itp_enabled(true);
    }

    if let Some(context) = webkit6::WebContext::default() {
        context.set_cache_model(webkit6::CacheModel::WebBrowser);
    }
}

pub(super) fn configure_webview_settings(settings: &webkit6::Settings) {
    settings.set_hardware_acceleration_policy(webkit6::HardwareAccelerationPolicy::Always);
    settings.set_enable_2d_canvas_acceleration(true);
    settings.set_enable_webgl(true);
    settings.set_enable_page_cache(true);

    settings.set_enable_media(true);
    settings.set_enable_mediasource(true);
    settings.set_enable_media_capabilities(true);
    settings.set_enable_webaudio(true);
    settings.set_enable_media_stream(true);
    settings.set_enable_webrtc(true);
    settings.set_enable_site_specific_quirks(true);

    settings.set_enable_smooth_scrolling(true);
    settings.set_enable_back_forward_navigation_gestures(true);
    settings.set_enable_developer_extras(true);
    settings.set_javascript_can_open_windows_automatically(false);
    settings.set_enable_write_console_messages_to_stdout(false);

    // Promote fixed/sticky viewport-constrained elements into composited layers and disable
    // ThreadedScrolling to eliminate WebKitGTK 2.52 ScrollingTreeCoordinated sticky-header
    // flicker under Wayland fractional scaling (e.g. MDN) with minimal impact.
    let _ = set_webkit_feature(settings, "AcceleratedCompositingForFixedPosition", true);
    let _ = set_webkit_feature(settings, "ThreadedScrolling", false);
}

fn set_webkit_feature(settings: &webkit6::Settings, identifier: &str, enabled: bool) -> bool {
    let Some(features) = webkit6::Settings::all_features() else {
        return false;
    };
    for idx in 0..features.length() {
        if let Some(feature) = features.get(idx)
            && feature.identifier().as_deref() == Some(identifier)
        {
            settings.set_feature_enabled(&feature, enabled);
            return true;
        }
    }
    false
}

fn register_cavatina_scheme(storage: &Rc<Storage>) {
    let Some(context) = webkit6::WebContext::default() else {
        tracing::warn!("no default WebContext available; skipping cavatina:// URI scheme");
        return;
    };

    if let Some(sec) = context.security_manager() {
        sec.register_uri_scheme_as_display_isolated("cavatina");
        sec.register_uri_scheme_as_no_access("cavatina");
    }

    let storage = Rc::clone(storage);
    context.register_uri_scheme("cavatina", move |request| {
        let uri = request.uri().map(|u| u.to_string()).unwrap_or_default();

        let html = if uri == SPEED_DIAL_URL || uri == format!("{SPEED_DIAL_URL}/") {
            render_speed_dial_html(&storage)
        } else {
            render_not_found_html(&uri)
        };

        let bytes = webkit6::glib::Bytes::from_owned(html.into_bytes());
        let len = i64::try_from(bytes.len()).unwrap_or(-1);
        let stream = webkit6::gio::MemoryInputStream::from_bytes(&bytes);
        request.finish(&stream, len, Some("text/html; charset=utf-8"));
    });
}

fn render_speed_dial_html(storage: &Storage) -> String {
    let bookmarks = match storage.list_speed_dial() {
        Ok(list) => list,
        Err(err) => {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to load speed dial bookmarks");
            Vec::new()
        }
    };

    let mut out = String::new();
    for bookmark in bookmarks {
        let Ok(parsed) = url::Url::parse(&bookmark.url) else {
            continue;
        };
        if !matches!(parsed.scheme(), "http" | "https") {
            continue;
        }
        let escaped_url = escape_html(&bookmark.url);
        let cleaned_title = strip_unsafe_display_chars(&bookmark.title);
        let cleaned_domain = strip_unsafe_display_chars(extract_domain(&bookmark.url));
        let title_source = if cleaned_title.trim().is_empty() {
            cleaned_domain.as_str()
        } else {
            cleaned_title.trim()
        };
        let escaped_title = escape_html(title_source);
        let escaped_domain = escape_html(&cleaned_domain);
        out.push_str("<a class=\"card\" href=\"");
        out.push_str(&escaped_url);
        out.push_str("\"><div class=\"card-title\">");
        out.push_str(&escaped_title);
        out.push_str("</div><div class=\"card-domain\">");
        out.push_str(&escaped_domain);
        out.push_str("</div></a>");
    }

    let cards = if out.is_empty() {
        String::from("<p class=\"empty\">No speed dial bookmarks yet.</p>")
    } else {
        out
    };

    SPEED_DIAL_TEMPLATE.replace("{{CARDS}}", &cards)
}

fn render_not_found_html(uri: &str) -> String {
    let escaped = escape_html(uri);
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\">\
         <meta http-equiv=\"Content-Security-Policy\" content=\"default-src 'none'; style-src 'unsafe-inline';\">\
         <title>Not Found</title></head>\
         <body style=\"font-family:sans-serif;padding:2rem;\">\
         <h1>Unknown internal page</h1><p><code>{escaped}</code></p></body></html>"
    )
}
fn extract_zoom_origin(uri: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    parsed.host_str().filter(|h| !h.is_empty())?;
    Some(parsed.origin().ascii_serialization())
}

fn step_zoom_level(current: f64, delta: f64) -> f64 {
    let next = ((current + delta) * 100.0).round() / 100.0;
    next.clamp(MIN_ZOOM, MAX_ZOOM)
}

pub(super) fn adjust_active_zoom(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    new_level: Option<f64>,
    delta: f64,
) {
    let Some(view) = active_webview(state, ui) else {
        return;
    };
    let target = new_level
        .unwrap_or_else(|| step_zoom_level(view.zoom_level(), delta))
        .clamp(MIN_ZOOM, MAX_ZOOM);
    view.set_zoom_level(target);

    if !ui.is_private
        && let Some(uri) = view.uri()
        && let Some(origin) = extract_zoom_origin(uri.as_str())
        && let Err(err) = ui.storage.set_site_zoom(&origin, target)
    {
        let safe_origin = redact_uri_for_log(&origin, false);
        let safe_err = redact_error_for_log(&err.to_string(), false);
        tracing::warn!(err = %safe_err, origin = %safe_origin, "failed to save per-site zoom");
    }
}

fn should_apply_saved_site_zoom(is_private: bool) -> bool {
    !is_private
}

pub(super) fn apply_saved_site_zoom(view: &webkit6::WebView, storage: &Storage, uri: &str) {
    let Some(origin) = extract_zoom_origin(uri) else {
        return;
    };
    match storage.get_site_prefs(&origin) {
        Ok(Some(prefs)) => {
            if (view.zoom_level() - prefs.zoom_level).abs() > 0.001 {
                view.set_zoom_level(prefs.zoom_level);
            }
        }
        Ok(None) => {
            if (view.zoom_level() - 1.0).abs() > 0.001 {
                view.set_zoom_level(1.0);
            }
        }
        Err(err) => {
            let safe_origin = redact_uri_for_log(&origin, false);
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, origin = %safe_origin, "failed to load per-site zoom");
        }
    }
}
pub(super) fn spawn_tab_webview(
    tab_id: TabId,
    tab_page: &adw::TabPage,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> webkit6::WebView {
    let committed_origin = crate::webauthn::CommittedOriginState::new();
    let webview = crate::webauthn::create_webauthn_webview(
        &ui.window,
        &ui.adblock,
        ui.network_session.as_ref(),
        ui.is_private,
        &committed_origin,
    );
    webview.set_vexpand(true);
    webview.set_hexpand(true);

    if let Some(settings) = webkit6::prelude::WebViewExt::settings(&webview) {
        configure_webview_settings(&settings);
    }

    connect_webview_signals(
        tab_id,
        tab_page,
        &webview,
        trusted_uri,
        &committed_origin,
        state,
        ui,
    );
    webview
}

pub(super) fn load_trusted_uri(
    webview: &webkit6::WebView,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    uri: &str,
) {
    *trusted_uri.borrow_mut() = Some(uri.to_owned());
    webview.load_uri(uri);
}

pub(super) fn is_allowed_web_navigation_uri(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    match parsed.scheme() {
        "http" | "https" | "blob" => true,
        "about" => {
            parsed.path().eq_ignore_ascii_case("blank")
                || parsed.path().eq_ignore_ascii_case("srcdoc")
        }
        _ => false,
    }
}

fn is_forced_download_mime(mime: &str) -> bool {
    let base = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    matches!(
        base.as_str(),
        "application/octet-stream"
            | "binary/octet-stream"
            | "application/x-debian-package"
            | "application/vnd.debian.binary-package"
            | "application/x-rpm"
            | "application/gzip"
            | "application/x-gzip"
            | "application/x-tar"
            | "application/x-xz"
            | "application/zstd"
            | "application/zip"
            | "application/x-zip-compressed"
            | "application/x-7z-compressed"
            | "application/x-apple-diskimage"
            | "application/vnd.appimage"
            | "application/x-executable"
            | "application/x-msdownload"
            | "application/x-iso9660-image"
    )
}

fn has_binary_download_extension(uri: &str) -> bool {
    let path = url::Url::parse(uri)
        .ok()
        .map(|u| u.path().to_ascii_lowercase())
        .unwrap_or_default();
    [
        ".deb",
        ".rpm",
        ".appimage",
        ".tar.gz",
        ".tgz",
        ".tar.xz",
        ".tar.zst",
        ".tar.bz2",
        ".zip",
        ".7z",
        ".dmg",
        ".pkg",
        ".exe",
        ".msi",
        ".iso",
    ]
    .iter()
    .any(|ext| path.ends_with(ext))
}

fn should_download_response(
    mime_supported: bool,
    mime_type: Option<&str>,
    content_disposition: Option<&str>,
    uri: Option<&str>,
) -> bool {
    if !mime_supported {
        return true;
    }

    if content_disposition.is_some_and(|cd| cd.to_ascii_lowercase().contains("attachment")) {
        return true;
    }

    if mime_type.is_some_and(is_forced_download_mime) {
        return true;
    }

    let is_ambiguous_plain = mime_type.is_none_or(|m| {
        let base = m.split(';').next().unwrap_or("").trim();
        base.is_empty() || base.eq_ignore_ascii_case("text/plain")
    });
    is_ambiguous_plain && uri.is_some_and(has_binary_download_extension)
}

fn should_autoclose_download_tab(
    committed_document: bool,
    can_go_back: bool,
    n_pages: i32,
) -> bool {
    !committed_document && !can_go_back && n_pages > 1
}

fn is_internal_reload_or_history(nav_type: webkit6::NavigationType, uri: &str) -> bool {
    uri.starts_with("cavatina://")
        && matches!(
            nav_type,
            webkit6::NavigationType::BackForward | webkit6::NavigationType::Reload
        )
}

pub(super) fn connect_webview_signals(
    tab_id: TabId,
    tab_page: &adw::TabPage,
    webview: &webkit6::WebView,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    committed_origin: &crate::webauthn::CommittedOriginState,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) {
    let weak = WindowWeak::new(state, ui);

    {
        let is_private = ui.is_private;
        webview.connect_load_failed_with_tls_errors(move |view, failing_uri, _cert, errors| {
            crate::tls_error::handle_tls_load_error(view, failing_uri, errors, is_private)
        });
    }

    {
        let weak = weak.clone();
        let committed_for_perm = committed_origin.clone();
        webview.connect_permission_request(move |view, request| {
            let Some(ui) = weak.ui() else {
                request.deny();
                return true;
            };
            let live_uri = view.uri().map(|u| u.to_string());
            let uri = committed_for_perm.authoritative_uri(live_uri.as_deref());
            let Some(expected_origin) = crate::permissions::extract_permission_origin(&uri) else {
                request.deny();
                return true;
            };
            let committed_for_verify = committed_for_perm.clone();
            let view_weak = view.downgrade();
            let verify: crate::permissions::OriginVerifier = Rc::new(move || {
                let Some(v) = view_weak.upgrade() else {
                    return false;
                };
                let current_live = v.uri().map(|u| u.to_string());
                let current_uri = committed_for_verify.authoritative_uri(current_live.as_deref());
                crate::permissions::extract_permission_origin(&current_uri).as_deref()
                    == Some(expected_origin.as_str())
            });
            ui.permission_bar
                .handle_request_with_verifier(tab_id, &uri, request, Some(verify))
        });
    }

    {
        let state_weak = Rc::downgrade(state);
        let tab_page_weak = tab_page.downgrade();
        webview.connect_is_playing_audio_notify(move |view| {
            let audible = view.is_playing_audio();
            if let Some(state) = state_weak.upgrade() {
                let mut st = state.borrow_mut();
                let _ = st.workspace_manager.set_audible(tab_id, audible);
            }
            if let Some(tab_page) = tab_page_weak.upgrade() {
                sync_tab_indicator_icon(&tab_page, false, view.is_muted(), audible);
            }
        });
    }

    {
        let weak = weak.clone();
        webview.connect_context_menu(move |_view, menu, hit| {
            if hit.context_is_link()
                && let Some(link_uri) = hit.link_uri()
                && is_allowed_external_open_uri(link_uri.as_str())
            {
                let action = gtk4::gio::SimpleAction::new("open-link-private", None);
                let weak_for_open = weak.clone();
                let target_url = link_uri.to_string();
                action.connect_activate(move |_, _| {
                    if let Some(ui) = weak_for_open.ui() {
                        open_private_window_at(&ui, &target_url);
                    }
                });
                let item = webkit6::ContextMenuItem::from_gaction(
                    &action,
                    "Open Link in New Private Window",
                    None,
                );
                let insert_pos = i32::try_from(menu.n_items().min(1)).unwrap_or(0);
                menu.insert(&item, insert_pos);
            }
            false
        });
    }

    {
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        webview.connect_web_process_terminated(move |view, reason| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(tab_page) = tab_page_weak.upgrade() else {
                return;
            };
            let entry_and_url = {
                let st = state.borrow();
                let entry = st.pages.get(&tab_id).cloned();
                let url = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.url.clone())
                    .unwrap_or_else(|| view.uri().map(|u| u.to_string()).unwrap_or_default());
                entry.map(|e| (e, url))
            };
            let Some((entry, url)) = entry_and_url else {
                return;
            };
            // Ignore termination notifications from an already-replaced WebView.
            let is_current = entry.webview.borrow().as_ref() == Some(view);
            if !is_current {
                return;
            }

            let safe_url = redact_uri_for_log(&url, ui.is_private);
            tracing::warn!(?reason, uri = %safe_url, "WebKit WebProcess terminated; showing recovery view");
            entry.is_crashed.set(true);
            let _dead_view = entry.webview.borrow_mut().take();
            *entry.session_state.borrow_mut() = None;
            clear_box_children(&entry.container);
            ui.permission_bar.deny_for_tab(tab_id);
            tab_page.set_loading(false);
            sync_tab_indicator_icon(&tab_page, false, false, false);

            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                ui.back_btn.set_sensitive(false);
                ui.forward_btn.set_sensitive(false);
                ui.reload_btn.set_icon_name("view-refresh-symbolic");
                ui.reload_btn.set_tooltip_text(Some("Reload (Ctrl+R)"));
            }

            let weak_reload = weak.clone();
            let entry_reload = entry.clone();
            let url_reload = url.clone();
            let crashed_widget = crate::tab_crash::build_crashed_tab_page(
                &url,
                reason,
                Rc::new(move || {
                    if let Some((state_reload, ui_reload)) = weak_reload.upgrade() {
                        entry_reload.is_crashed.set(false);
                        let wv = wake_tab_if_needed(
                            tab_id,
                            &entry_reload,
                            &url_reload,
                            &state_reload,
                            &ui_reload,
                        );
                        if ui_reload.tab_view.selected_page().as_ref()
                            == Some(&entry_reload.tab_page)
                        {
                            ui_reload.permission_bar.set_active_tab(Some(tab_id));
                        }
                        wv.grab_focus();
                        sync_nav_buttons(&wv, &ui_reload);
                    }
                }),
            );
            entry.container.append(&crashed_widget);
        });
    }

    {
        let weak = weak.clone();
        webview.connect_mouse_target_changed(move |_view, hit, _modifiers| {
            let Some(ui) = weak.ui() else {
                return;
            };
            if hit.context_is_link() {
                ui.hover_pill.set_url(hit.link_uri().as_deref());
            } else {
                ui.hover_pill.set_url(None);
            }
        });
    }

    {
        let weak = weak.clone();
        webview.connect_create(move |_view, nav_action| {
            let (state, ui) = weak.upgrade()?;
            if !nav_action.is_user_gesture() {
                tracing::warn!("blocked non-user-gesture new-window request");
                return None;
            }
            let uri = nav_action
                .request()
                .and_then(|req| req.uri())
                .map(|u| u.to_string());
            if let Some(uri) = uri
                && is_allowed_web_navigation_uri(&uri)
            {
                open_new_tab(&state, &ui, &uri, false);
            }
            None
        });
    }

    let committed_document = Rc::new(Cell::new(false));
    let last_origin: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    {
        let committed_document = Rc::clone(&committed_document);
        let committed_for_load = committed_origin.clone();
        let last_origin = Rc::clone(&last_origin);
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        webview.connect_load_changed(move |view, event| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            match event {
                webkit6::LoadEvent::Started => {
                    committed_for_load.on_load_started();
                    let uri = view.uri().map(|u| u.to_string());
                    sync_webview_adblock_for_uri(&ui, view, uri.as_deref());
                }
                webkit6::LoadEvent::Redirected => {
                    committed_for_load.on_load_redirected();
                }
                webkit6::LoadEvent::Committed => {
                    committed_document.set(true);
                    let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
                    committed_for_load.on_load_committed(&uri);

                    let current_origin = url::Url::parse(&uri)
                        .ok()
                        .map(|u| u.origin().ascii_serialization());
                    let origin_changed = {
                        let mut prev = last_origin.borrow_mut();
                        let changed = prev.is_some() && *prev != current_origin;
                        *prev = current_origin;
                        changed
                    };
                    if origin_changed {
                        ui.permission_bar.deny_for_tab(tab_id);
                    }
                    sync_webview_adblock_for_uri(&ui, view, Some(&uri));

                    if should_apply_saved_site_zoom(ui.is_private) && !uri.is_empty() {
                        apply_saved_site_zoom(view, &ui.storage, &uri);
                    }

                    let raw_title = view.title().map(|t| t.to_string()).unwrap_or_default();
                    let title = display_title_for_uri(&uri, &raw_title);
                    if let Some(tab_page) = tab_page_weak.upgrade() {
                        tab_page.set_title(&title);
                        if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                            if !ui.omnibox.has_focus() {
                                sync_omnibox_for_uri(&ui, &uri);
                            }
                            ui.bookmark_btn.sync_for_url(&uri);
                            sync_shield_button_for_uri(&ui, Some(&uri));
                            sync_nav_buttons(view, &ui);
                        }
                    }

                    let prev_uri = {
                        let mut st = state.borrow_mut();
                        let prev_uri = st
                            .workspace_manager
                            .active_workspace()
                            .tabs
                            .iter()
                            .find(|t| t.id == tab_id)
                            .map(|t| t.url.clone());
                        let _ = st.workspace_manager.update_tab(
                            tab_id,
                            Some(uri.clone()),
                            Some(title.clone()),
                        );
                        prev_uri
                    };

                    if should_resume_session_persistence_after_navigation(
                        ui.is_private,
                        prev_uri.as_deref(),
                        &uri,
                    ) {
                        ui.session_coord.resume_session_persistence();
                    }

                    if should_record_history(ui.is_private, &uri)
                        && let Err(err) = ui.storage.record_visit(&uri, &title, now_unix_secs_i64())
                    {
                        let safe_uri = redact_uri_for_log(&uri, false);
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, uri = %safe_uri, "failed to record visit");
                    }

                    persist_session_if_normal(&state, &ui);
                }
                _ => {}
            }
        });
    }

    {
        let trusted_uri = Rc::clone(trusted_uri);
        let tab_view_weak = ui.tab_view.downgrade();
        let tab_page_weak = tab_page.downgrade();
        let committed_document = Rc::clone(&committed_document);
        let is_private = ui.is_private;
        webview.connect_decide_policy(move |view, decision, decision_type| {
            if decision_type == webkit6::PolicyDecisionType::Response {
                if let Some(resp_decision) =
                    decision.downcast_ref::<webkit6::ResponsePolicyDecision>()
                {
                    let response = resp_decision.response();
                    let mime_type = response
                        .as_ref()
                        .and_then(|r| r.mime_type())
                        .map(|m| m.to_string());
                    let content_disposition = response
                        .as_ref()
                        .and_then(|r| r.http_headers())
                        .and_then(|h| h.one("Content-Disposition"))
                        .map(|cd| cd.to_string());
                    let response_uri = response
                        .as_ref()
                        .and_then(|r| r.uri())
                        .map(|u| u.to_string());

                    if should_download_response(
                        resp_decision.is_mime_type_supported(),
                        mime_type.as_deref(),
                        content_disposition.as_deref(),
                        response_uri.as_deref(),
                    ) {
                        let safe_uri =
                            redact_uri_for_log(response_uri.as_deref().unwrap_or(""), is_private);
                        tracing::info!(
                            uri = %safe_uri,
                            mime = mime_type.as_deref().unwrap_or(""),
                            "routing response to download manager"
                        );
                        decision.download();

                        if let Some(tab_view) = tab_view_weak.upgrade()
                            && should_autoclose_download_tab(
                                committed_document.get(),
                                view.can_go_back(),
                                tab_view.n_pages(),
                            )
                        {
                            let tv_weak = tab_view_weak.clone();
                            let page_weak = tab_page_weak.clone();
                            gtk4::glib::idle_add_local_once(move || {
                                if let (Some(tv), Some(page)) =
                                    (tv_weak.upgrade(), page_weak.upgrade())
                                {
                                    tv.close_page(&page);
                                }
                            });
                        }
                        return true;
                    }
                }
                return false;
            }

            if decision_type != webkit6::PolicyDecisionType::NavigationAction
                && decision_type != webkit6::PolicyDecisionType::NewWindowAction
            {
                return false;
            }

            let Some(nav_action) = decision
                .downcast_ref::<webkit6::NavigationPolicyDecision>()
                .and_then(|nav| nav.navigation_action())
            else {
                return false;
            };
            let Some(uri) = nav_action
                .request()
                .and_then(|req| req.uri())
                .map(|u| u.to_string())
            else {
                return false;
            };

            let is_trusted = {
                let mut slot = trusted_uri.borrow_mut();
                if slot.as_deref().is_some_and(|expected| {
                    expected.trim_end_matches('/') == uri.trim_end_matches('/')
                }) {
                    *slot = None;
                    true
                } else {
                    false
                }
            };
            let is_history_internal =
                is_internal_reload_or_history(nav_action.navigation_type(), &uri);

            if is_trusted || is_history_internal || is_allowed_web_navigation_uri(&uri) {
                return false;
            }

            let safe_uri = redact_uri_for_log(&uri, is_private);
            tracing::warn!(uri = %safe_uri, "blocked untrusted navigation scheme");
            decision.ignore();
            true
        });
    }

    {
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        let committed_for_uri = committed_origin.clone();
        webview.connect_uri_notify(move |view| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(tab_page) = tab_page_weak.upgrade() else {
                return;
            };
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            // Only accept non-provisional same-origin URI updates (e.g. SPA pushState)
            // here; cross-origin navigations are recorded exclusively at LoadEvent::Committed.
            if !committed_for_uri.on_same_origin_uri_notify(&uri) {
                return;
            }
            let raw_title = view.title().map(|t| t.to_string()).unwrap_or_default();
            let title = display_title_for_uri(&uri, &raw_title);

            tab_page.set_title(&title);

            let prev_uri = {
                let mut st = state.borrow_mut();
                let prev_uri = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.url.clone());
                let _ =
                    st.workspace_manager
                        .update_tab(tab_id, Some(uri.clone()), Some(title.clone()));
                prev_uri
            };

            if should_resume_session_persistence_after_navigation(
                ui.is_private,
                prev_uri.as_deref(),
                &uri,
            ) {
                ui.session_coord.resume_session_persistence();
            }

            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                if !ui.omnibox.has_focus() {
                    sync_omnibox_for_uri(&ui, &uri);
                }
                ui.bookmark_btn.sync_for_url(&uri);
                sync_shield_button_for_uri(&ui, Some(&uri));
                sync_nav_buttons(view, &ui);
            }

            if should_record_history(ui.is_private, &uri)
                && let Err(err) = ui.storage.record_visit(&uri, &title, now_unix_secs_i64())
            {
                let safe_uri = redact_uri_for_log(&uri, false);
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, uri = %safe_uri, "failed to record visit");
            }

            persist_session_if_normal(&state, &ui);
        });
    }

    {
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        webview.connect_title_notify(move |view| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(tab_page) = tab_page_weak.upgrade() else {
                return;
            };
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            let raw_title = view.title().map(|t| t.to_string()).unwrap_or_default();
            let title = display_title_for_uri(&uri, &raw_title);

            tab_page.set_title(&title);

            {
                let mut st = state.borrow_mut();
                let _ = st
                    .workspace_manager
                    .update_tab(tab_id, Some(uri), Some(title));
            }

            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                sync_nav_buttons(view, &ui);
            }
        });
    }

    {
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        webview.connect_is_loading_notify(move |view| {
            let Some(ui) = weak.ui() else {
                return;
            };
            let Some(tab_page) = tab_page_weak.upgrade() else {
                return;
            };
            tab_page.set_loading(view.is_loading());
            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                sync_nav_buttons(view, &ui);
            }
        });
    }
}
pub(super) fn extract_domain(raw_url: &str) -> &str {
    let without_scheme = match raw_url.find("://") {
        Some(idx) => &raw_url[idx + 3..],
        None => raw_url,
    };
    let host_and_port = without_scheme.split(['/', '?', '#']).next().unwrap_or("");
    host_and_port.rsplit('@').next().unwrap_or("")
}

fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn internal_cavatina_scheme_allows_reload_and_back_forward_only() {
        assert!(is_internal_reload_or_history(
            webkit6::NavigationType::Reload,
            "cavatina://speeddial"
        ));
        assert!(is_internal_reload_or_history(
            webkit6::NavigationType::BackForward,
            "cavatina://speeddial"
        ));
        assert!(!is_internal_reload_or_history(
            webkit6::NavigationType::LinkClicked,
            "cavatina://speeddial"
        ));
        assert!(!is_internal_reload_or_history(
            webkit6::NavigationType::Reload,
            "file:///etc/passwd"
        ));
    }

    #[test]
    fn render_speed_dial_html_strips_bidi_and_control_chars()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Storage::open_in_memory()?;
        storage.add_bookmark(
            "Clean\u{202E}Label\u{0007}",
            "https://example.com",
            "",
            true,
        )?;
        let html = render_speed_dial_html(&storage);
        assert!(html.contains("CleanLabel"));
        assert!(!html.contains('\u{202E}'));
        assert!(!html.contains('\u{0007}'));
        Ok(())
    }

    #[test]
    fn allowed_web_navigation_uris_enforce_scheme_allowlist() {
        for allowed in [
            "https://webauthn.io",
            "http://localhost:3000/api",
            "blob:https://example.com/123",
            "about:blank",
            "about:srcdoc",
        ] {
            assert!(
                is_allowed_web_navigation_uri(allowed),
                "expected URI to be allowed: {allowed}"
            );
        }

        for blocked in [
            "cavatina://speeddial",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "mailto:test@example.com",
            "about:config",
            "",
        ] {
            assert!(
                !is_allowed_web_navigation_uri(blocked),
                "expected URI to be blocked: {blocked}"
            );
        }
    }
    #[test]
    fn zoom_origin_and_step_clamping_work_cleanly() {
        assert_eq!(
            extract_zoom_origin("https://docs.rs/tokio/latest/tokio/"),
            Some("https://docs.rs".to_string())
        );
        assert_eq!(
            extract_zoom_origin("http://localhost:8080/app"),
            Some("http://localhost:8080".to_string())
        );
        assert_eq!(extract_zoom_origin("cavatina://speeddial"), None);
        assert_eq!(extract_zoom_origin("file:///tmp/a.html"), None);

        assert!((step_zoom_level(1.0, ZOOM_STEP) - 1.1).abs() < 1e-6);
        assert!((step_zoom_level(1.0, -ZOOM_STEP) - 0.9).abs() < 1e-6);
        assert!((step_zoom_level(0.25, -ZOOM_STEP) - MIN_ZOOM).abs() < 1e-6);
        assert!((step_zoom_level(5.0, ZOOM_STEP) - MAX_ZOOM).abs() < 1e-6);
    }
    #[test]
    fn render_speed_dial_html_filters_unsafe_schemes_escapes_html_and_sets_csp()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Storage::open_in_memory()?;
        storage.add_bookmark("<script>\"&'test</script>", "https://example.com", "", true)?;
        storage.add_bookmark("Blocked JS", "javascript:alert(1)", "", true)?;
        storage.add_bookmark("Blocked Data", "data:text/html,hi", "", true)?;

        let html = render_speed_dial_html(&storage);

        assert!(html.contains(r#"<meta http-equiv="Content-Security-Policy""#));
        assert!(html.contains("default-src 'none'"));
        assert!(html.contains(r#"href="https://example.com""#));
        assert!(html.contains("&lt;script&gt;&quot;&amp;&#39;test&lt;/script&gt;"));
        assert!(!html.contains("javascript:"));
        assert!(!html.contains("data:text/html"));
        assert!(!html.contains("<script>"));
        Ok(())
    }
    #[test]
    fn render_not_found_html_escapes_uri_and_sets_csp() {
        let html = render_not_found_html("cavatina://<img src=x onerror=alert(1)>");

        assert!(html.contains(r#"<meta http-equiv="Content-Security-Policy""#));
        assert!(html.contains("default-src 'none'"));
        assert!(html.contains("&lt;img"));
        assert!(!html.contains("<img"));
    }
    #[test]
    fn should_download_response_handles_unsupported_mime_attachments_and_binary_urls() {
        assert!(should_download_response(
            false,
            Some("application/x-custom"),
            None,
            Some("https://example.com/file.bin")
        ));
        assert!(should_download_response(
            true,
            Some("text/plain"),
            Some("attachment; filename=\"notes.txt\""),
            Some("https://example.com/notes.txt")
        ));
        assert!(should_download_response(
            true,
            Some("application/octet-stream"),
            None,
            Some("https://example.com/download")
        ));
        assert!(should_download_response(
            true,
            Some("application/vnd.debian.binary-package; charset=binary"),
            None,
            Some("https://example.com/antigravity.deb")
        ));
        assert!(should_download_response(
            true,
            Some("text/plain; charset=utf-8"),
            None,
            Some("https://cdn.example.com/releases/antigravity_1.0_amd64.deb?token=abc")
        ));
        assert!(should_download_response(
            true,
            None,
            None,
            Some("https://cdn.example.com/app.tar.gz")
        ));
        assert!(!should_download_response(
            true,
            Some("text/html; charset=utf-8"),
            None,
            Some("https://example.com/index.html")
        ));
        assert!(!should_download_response(
            true,
            Some("text/plain"),
            None,
            Some("https://example.com/README.txt")
        ));
        assert!(!should_download_response(
            true,
            Some("application/json"),
            None,
            Some("https://api.example.com/v1/status")
        ));
    }
    #[test]
    fn should_autoclose_download_tab_closes_only_uncommitted_extra_tabs() {
        assert!(should_autoclose_download_tab(false, false, 2));
        assert!(should_autoclose_download_tab(false, false, 5));

        assert!(!should_autoclose_download_tab(true, false, 2));
        assert!(!should_autoclose_download_tab(false, true, 2));
        assert!(!should_autoclose_download_tab(false, false, 1));
        assert!(!should_autoclose_download_tab(false, false, 0));
    }
    #[test]
    fn private_window_never_reads_saved_site_zoom() {
        assert!(should_apply_saved_site_zoom(false));
        assert!(!should_apply_saved_site_zoom(true));
    }

    #[test]
    fn should_configure_persistent_cookies_excludes_private_mode() {
        assert!(should_configure_persistent_cookies(false));
        assert!(!should_configure_persistent_cookies(true));
    }

    #[test]
    fn prepare_normal_cookie_storage_path_creates_0700_dir_and_sqlite_path()
    -> Result<(), Box<dyn std::error::Error>> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let temp_root = std::env::temp_dir().join(format!(
            "cavatina-cookie-path-test-{}-{nanos}",
            std::process::id()
        ));
        let cookie_path = prepare_normal_cookie_storage_path(&temp_root)?;
        let expected_dir = temp_root.join("cookies");
        assert_eq!(cookie_path, expected_dir.join("cookies.sqlite"));
        assert!(expected_dir.is_dir());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let data_mode = std::fs::metadata(&temp_root)?.permissions().mode() & 0o777;
            assert_eq!(data_mode, 0o700);
            let mode = std::fs::metadata(&expected_dir)?.permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }

        let _ = std::fs::remove_dir_all(&temp_root);
        Ok(())
    }
}
