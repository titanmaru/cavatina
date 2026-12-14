use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adblock_ui::AdblockManager;
use crate::downloads::DownloadsManager;
use crate::find_bar::FindBar;
use crate::hover_pill::HoverUrlPill;
use adw::prelude::*;
use browser_core::config::SPEED_DIAL_URL;
use browser_core::{Config, OmniboxInput, Storage, TabId, WorkspaceManager};
use gtk4::prelude::*;
use libadwaita as adw;
use webkit6::prelude::*;

const SPEED_DIAL_TEMPLATE: &str = include_str!("speeddial.html");
const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 820;

#[derive(Clone)]
struct UiRefs {
    window: adw::ApplicationWindow,
    tab_view: adw::TabView,
    overview: adw::TabOverview,
    omnibox: gtk4::Entry,
    back_btn: gtk4::Button,
    forward_btn: gtk4::Button,
    reload_btn: gtk4::Button,
    hover_pill: HoverUrlPill,
    find_bar: FindBar,
    adblock: AdblockManager,
    config: Rc<Config>,
    storage: Rc<Storage>,
}

#[derive(Clone)]
struct TabEntry {
    tab_page: adw::TabPage,
    webview: webkit6::WebView,
    trusted_uri: Rc<RefCell<Option<String>>>,
}

struct BrowserState {
    workspace_manager: WorkspaceManager,
    pages: HashMap<TabId, TabEntry>,
    page_to_tab: HashMap<adw::TabPage, TabId>,
}

/// Builds the main Cavatina browser window and opens the configured homepage tab.
pub fn build_window(
    app: &adw::Application,
    config: Config,
    storage: Storage,
) -> adw::ApplicationWindow {
    let config = Rc::new(config);
    let storage = Rc::new(storage);

    configure_webkit_runtime();
    register_cavatina_scheme(&storage);

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title("Cavatina")
        .default_width(DEFAULT_WIDTH)
        .default_height(DEFAULT_HEIGHT)
        .build();

    let tab_view = adw::TabView::new();

    let header_bar = adw::HeaderBar::new();

    let back_btn = gtk4::Button::from_icon_name("go-previous-symbolic");
    back_btn.add_css_class("flat");
    back_btn.set_tooltip_text(Some("Back (Alt+Left)"));
    back_btn.set_sensitive(false);

    let forward_btn = gtk4::Button::from_icon_name("go-next-symbolic");
    forward_btn.add_css_class("flat");
    forward_btn.set_tooltip_text(Some("Forward (Alt+Right)"));
    forward_btn.set_sensitive(false);

    let reload_btn = gtk4::Button::from_icon_name("view-refresh-symbolic");
    reload_btn.add_css_class("flat");
    reload_btn.set_tooltip_text(Some("Reload (Ctrl+R)"));

    header_bar.pack_start(&back_btn);
    header_bar.pack_start(&forward_btn);
    header_bar.pack_start(&reload_btn);

    let omnibox = gtk4::Entry::builder()
        .hexpand(true)
        .placeholder_text("Search or enter URL (g, gh, rs, mdn)")
        .build();
    omnibox.add_css_class("cavatina-omnibox");

    let omnibox_clamp = adw::Clamp::builder()
        .maximum_size(640)
        .hexpand(true)
        .child(&omnibox)
        .build();
    header_bar.set_title_widget(Some(&omnibox_clamp));

    let data_dir =
        Config::default_data_dir().unwrap_or_else(|_| std::env::temp_dir().join("cavatina-data"));
    let adblock = AdblockManager::new(
        data_dir.join("filters"),
        data_dir.join("webkit-filters"),
        config.adblock_enabled,
        config.adblock_list_urls.clone(),
    );
    let downloads = DownloadsManager::new(&window);
    let hover_pill = HoverUrlPill::new();

    let state = Rc::new(RefCell::new(BrowserState {
        workspace_manager: WorkspaceManager::new(),
        pages: HashMap::new(),
        page_to_tab: HashMap::new(),
    }));

    let find_bar = {
        let state_for_find = Rc::clone(&state);
        let tab_view_for_find = tab_view.clone();
        FindBar::new(Rc::new(move || {
            let page = tab_view_for_find.selected_page()?;
            let st = state_for_find.borrow();
            let tab_id = st.page_to_tab.get(&page)?;
            st.pages.get(tab_id).map(|entry| entry.webview.clone())
        }))
    };

    let shield_btn = gtk4::Button::from_icon_name("security-high-symbolic");
    shield_btn.add_css_class("flat");
    sync_shield_button(&shield_btn, adblock.is_enabled());

    let devtools_btn = gtk4::Button::from_icon_name("utilities-terminal-symbolic");
    devtools_btn.add_css_class("flat");
    devtools_btn.set_tooltip_text(Some("Developer Tools (F12)"));

    let tab_button = adw::TabButton::new();
    tab_button.set_view(Some(&tab_view));
    tab_button.set_tooltip_text(Some("Tab Overview (Ctrl+Shift+O)"));

    let new_tab_btn = gtk4::Button::from_icon_name("tab-new-symbolic");
    new_tab_btn.add_css_class("flat");
    new_tab_btn.set_tooltip_text(Some("New Tab (Ctrl+T)"));

    header_bar.pack_end(&devtools_btn);
    header_bar.pack_end(&tab_button);
    header_bar.pack_end(downloads.button());
    header_bar.pack_end(&shield_btn);
    header_bar.pack_end(&new_tab_btn);

    let tab_bar = adw::TabBar::new();
    tab_bar.set_view(Some(&tab_view));
    tab_bar.set_autohide(false);

    let content_overlay = gtk4::Overlay::new();
    content_overlay.set_child(Some(&tab_view));
    content_overlay.add_overlay(hover_pill.widget());

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.add_top_bar(&tab_bar);
    toolbar_view.add_top_bar(find_bar.widget());
    toolbar_view.set_content(Some(&content_overlay));

    let overview = adw::TabOverview::new();
    overview.set_view(Some(&tab_view));
    overview.set_enable_new_tab(true);
    overview.set_child(Some(&toolbar_view));

    window.set_content(Some(&overview));

    let ui = UiRefs {
        window: window.clone(),
        tab_view,
        overview,
        omnibox,
        back_btn,
        forward_btn,
        reload_btn,
        hover_pill,
        find_bar,
        adblock,
        config: Rc::clone(&config),
        storage: Rc::clone(&storage),
    };

    wire_tab_view(&state, &ui);
    wire_nav_controls(
        &state,
        &ui,
        &shield_btn,
        &devtools_btn,
        &tab_button,
        &new_tab_btn,
    );
    wire_shortcuts(&window, &state, &ui);

    let initial_url = if config.homepage.trim().is_empty() {
        SPEED_DIAL_URL
    } else {
        config.homepage.as_str()
    };
    open_new_tab(&state, &ui, initial_url, false);

    window
}

fn configure_webkit_runtime() {
    // Configure network-process memory pressure bounds before tabs spawn so caches
    // stay fast without letting runaway tabs bloat RAM.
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

fn configure_webview_settings(settings: &webkit6::Settings) {
    // GPU compositing, canvas, WebGL, and instant back/forward page cache.
    settings.set_hardware_acceleration_policy(webkit6::HardwareAccelerationPolicy::Always);
    settings.set_enable_2d_canvas_acceleration(true);
    settings.set_enable_webgl(true);
    settings.set_enable_page_cache(true);

    // Full modern media & WebAudio pipeline + WebKit site quirks fast-paths.
    settings.set_enable_media(true);
    settings.set_enable_mediasource(true);
    settings.set_enable_media_capabilities(true);
    settings.set_enable_webaudio(true);
    settings.set_enable_site_specific_quirks(true);

    // Native UX + security hygiene.
    settings.set_enable_smooth_scrolling(true);
    settings.set_enable_back_forward_navigation_gestures(true);
    settings.set_enable_developer_extras(true);
    settings.set_javascript_can_open_windows_automatically(false);
    settings.set_enable_write_console_messages_to_stdout(false);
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
            tracing::warn!(%err, "failed to load speed dial bookmarks");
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
        let title_source = if bookmark.title.trim().is_empty() {
            extract_domain(&bookmark.url)
        } else {
            bookmark.title.as_str()
        };
        let escaped_title = escape_html(title_source);
        let escaped_domain = escape_html(extract_domain(&bookmark.url));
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

fn wire_tab_view(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.tab_view.connect_selected_page_notify(move |view| {
            let Some(page) = view.selected_page() else {
                return;
            };

            let selected = {
                let mut st = state.borrow_mut();
                let Some(&tab_id) = st.page_to_tab.get(&page) else {
                    return;
                };
                let _ = st.workspace_manager.activate_tab(tab_id, now_unix_secs());
                let url = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)
                    .map(|t| t.url.clone())
                    .unwrap_or_default();
                let webview = st.pages.get(&tab_id).map(|entry| entry.webview.clone());
                (url, webview)
            };

            ui_clone.omnibox.set_text(&selected.0);
            ui_clone.hover_pill.set_url(None);
            ui_clone.find_bar.on_active_tab_changed();
            if let Some(webview) = selected.1 {
                sync_nav_buttons(&webview, &ui_clone);
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.tab_view.connect_close_page(move |view, page| {
            {
                let mut st = state.borrow_mut();
                if let Some(tab_id) = st.page_to_tab.remove(page) {
                    st.pages.remove(&tab_id);
                    let _ = st.workspace_manager.close_tab(tab_id);
                }
            }

            view.close_page_finish(page, true);

            if view.n_pages() == 0 {
                open_new_tab(&state, &ui_clone, SPEED_DIAL_URL, false);
            }

            gtk4::glib::Propagation::Stop
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.overview
            .connect_create_tab(move |_| open_new_tab(&state, &ui_clone, SPEED_DIAL_URL, false));
    }
}

fn sync_shield_button(btn: &gtk4::Button, enabled: bool) {
    if enabled {
        btn.add_css_class("cavatina-shield-active");
        btn.set_icon_name("security-high-symbolic");
        btn.set_tooltip_text(Some("Ad & Tracker Blocker: On (click to pause)"));
    } else {
        btn.remove_css_class("cavatina-shield-active");
        btn.set_icon_name("security-low-symbolic");
        btn.set_tooltip_text(Some("Ad & Tracker Blocker: Off (click to enable)"));
    }
}

fn wire_nav_controls(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    shield_btn: &gtk4::Button,
    devtools_btn: &gtk4::Button,
    tab_button: &adw::TabButton,
    new_tab_btn: &gtk4::Button,
) {
    {
        let adblock = ui.adblock.clone();
        shield_btn.connect_clicked(move |btn| {
            let enabled = adblock.toggle();
            sync_shield_button(btn, enabled);
        });
    }
    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.back_btn.connect_clicked(move |_| {
            if let Some(view) = active_webview(&state, &ui_clone) {
                view.go_back();
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.forward_btn.connect_clicked(move |_| {
            if let Some(view) = active_webview(&state, &ui_clone) {
                view.go_forward();
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.reload_btn.connect_clicked(move |_| {
            if let Some(view) = active_webview(&state, &ui_clone) {
                if view.is_loading() {
                    view.stop_loading();
                } else {
                    view.reload();
                }
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        devtools_btn.connect_clicked(move |_| {
            if let Some(view) = active_webview(&state, &ui_clone)
                && let Some(inspector) = view.inspector()
            {
                inspector.show();
            }
        });
    }

    {
        let overview = ui.overview.clone();
        tab_button.connect_clicked(move |_| {
            overview.set_open(true);
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        new_tab_btn.connect_clicked(move |_| {
            open_new_tab(&state, &ui_clone, SPEED_DIAL_URL, true);
        });
    }

    {
        let state = Rc::clone(state);
        let ui_clone = ui.clone();
        ui.omnibox.connect_activate(move |entry| {
            let raw = entry.text();
            let action = OmniboxInput::resolve(raw.as_str(), &ui_clone.config);
            let target = action.target_url().to_owned();

            if let Some(page) = ui_clone.tab_view.selected_page() {
                let active_pair = {
                    let mut st = state.borrow_mut();
                    st.page_to_tab.get(&page).copied().and_then(|tab_id| {
                        let title = display_title_for_uri(&target, "");
                        let _ = st.workspace_manager.update_tab(
                            tab_id,
                            Some(target.clone()),
                            Some(title.clone()),
                        );
                        st.pages
                            .get(&tab_id)
                            .cloned()
                            .map(|handles| (handles, title))
                    })
                };

                if let Some((handles, title)) = active_pair {
                    handles.tab_page.set_title(&title);
                    entry.set_text(&target);
                    load_trusted_uri(&handles.webview, &handles.trusted_uri, &target);
                    handles.webview.grab_focus();
                    return;
                }
            }

            open_new_tab(&state, &ui_clone, &target, false);
        });
    }
}

fn wire_shortcuts(window: &adw::ApplicationWindow, state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    let controller = gtk4::EventControllerKey::new();
    controller.set_propagation_phase(gtk4::PropagationPhase::Capture);

    let state = Rc::clone(state);
    let ui = ui.clone();
    controller.connect_key_pressed(move |_, key, _keycode, modifiers| {
        let relevant = modifiers
            & (gtk4::gdk::ModifierType::CONTROL_MASK
                | gtk4::gdk::ModifierType::SHIFT_MASK
                | gtk4::gdk::ModifierType::ALT_MASK);

        let ctrl_only = relevant == gtk4::gdk::ModifierType::CONTROL_MASK;
        let ctrl_shift = relevant
            == (gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::SHIFT_MASK);
        let alt_only = relevant == gtk4::gdk::ModifierType::ALT_MASK;

        if ctrl_shift && matches!(key, gtk4::gdk::Key::t | gtk4::gdk::Key::T) {
            reopen_last_closed_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::o | gtk4::gdk::Key::O) {
            ui.overview.set_open(!ui.overview.is_open());
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::t | gtk4::gdk::Key::T) {
            open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::w | gtk4::gdk::Key::W) {
            if let Some(page) = ui.tab_view.selected_page() {
                ui.tab_view.close_page(&page);
            }
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::f | gtk4::gdk::Key::F) {
            ui.find_bar.open();
            return gtk4::glib::Propagation::Stop;
        }

        if ui.find_bar.is_open()
            && ((ctrl_only && matches!(key, gtk4::gdk::Key::g | gtk4::gdk::Key::G))
                || (relevant.is_empty() && key == gtk4::gdk::Key::F3))
        {
            ui.find_bar.find_next();
            return gtk4::glib::Propagation::Stop;
        }

        if ui.find_bar.is_open()
            && ((ctrl_shift && matches!(key, gtk4::gdk::Key::g | gtk4::gdk::Key::G))
                || (relevant == gtk4::gdk::ModifierType::SHIFT_MASK && key == gtk4::gdk::Key::F3))
        {
            ui.find_bar.find_previous();
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::Escape && ui.find_bar.is_open() {
            ui.find_bar.close();
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::l | gtk4::gdk::Key::L) {
            focus_omnibox(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_only && matches!(key, gtk4::gdk::Key::r | gtk4::gdk::Key::R))
            || (relevant.is_empty() && key == gtk4::gdk::Key::F5)
        {
            if let Some(view) = active_webview(&state, &ui) {
                view.reload();
            }
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::F12 {
            if let Some(view) = active_webview(&state, &ui)
                && let Some(inspector) = view.inspector()
            {
                inspector.show();
            }
            return gtk4::glib::Propagation::Stop;
        }

        if alt_only && key == gtk4::gdk::Key::Left {
            if let Some(view) = active_webview(&state, &ui) {
                view.go_back();
            }
            return gtk4::glib::Propagation::Stop;
        }

        if alt_only && key == gtk4::gdk::Key::Right {
            if let Some(view) = active_webview(&state, &ui) {
                view.go_forward();
            }
            return gtk4::glib::Propagation::Stop;
        }

        gtk4::glib::Propagation::Proceed
    });

    window.add_controller(controller);
}

fn open_new_tab(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    url: &str,
    focus_bar: bool,
) -> adw::TabPage {
    let initial_title = display_title_for_uri(url, "");
    let tab_id = {
        let mut st = state.borrow_mut();
        st.workspace_manager
            .open_tab(url, &initial_title, now_unix_secs())
    };

    attach_tab_page(state, ui, tab_id, url, &initial_title, focus_bar)
}

fn reopen_last_closed_tab(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    let reopened = {
        let mut st = state.borrow_mut();
        let maybe_id = st.workspace_manager.reopen_last_closed(now_unix_secs());
        maybe_id.map(|tab_id| {
            let (url, title) = st
                .workspace_manager
                .active_workspace()
                .tabs
                .iter()
                .find(|t| t.id == tab_id)
                .map(|t| (t.url.clone(), display_title_for_uri(&t.url, &t.title)))
                .unwrap_or_else(|| (SPEED_DIAL_URL.to_owned(), String::from("Speed Dial")));
            (tab_id, url, title)
        })
    };

    let Some((tab_id, url, title)) = reopened else {
        return;
    };

    attach_tab_page(state, ui, tab_id, &url, &title, false);
}

fn attach_tab_page(
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
    tab_id: TabId,
    url: &str,
    initial_title: &str,
    focus_bar: bool,
) -> adw::TabPage {
    let webview = crate::webauthn::create_webauthn_webview(&ui.window, &ui.adblock);
    webview.set_vexpand(true);
    webview.set_hexpand(true);

    if let Some(settings) = webkit6::prelude::WebViewExt::settings(&webview) {
        configure_webview_settings(&settings);
    }

    let trusted_uri: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let tab_page = ui.tab_view.append(&webview);
    tab_page.set_title(initial_title);

    {
        let mut st = state.borrow_mut();
        st.pages.insert(
            tab_id,
            TabEntry {
                tab_page: tab_page.clone(),
                webview: webview.clone(),
                trusted_uri: Rc::clone(&trusted_uri),
            },
        );
        st.page_to_tab.insert(tab_page.clone(), tab_id);
    }

    connect_webview_signals(tab_id, &tab_page, &webview, &trusted_uri, state, ui);

    ui.tab_view.set_selected_page(&tab_page);
    ui.omnibox.set_text(url);
    sync_nav_buttons(&webview, ui);
    load_trusted_uri(&webview, &trusted_uri, url);

    if focus_bar {
        focus_omnibox(ui);
    }

    tab_page
}

fn load_trusted_uri(
    webview: &webkit6::WebView,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    uri: &str,
) {
    *trusted_uri.borrow_mut() = Some(uri.to_owned());
    webview.load_uri(uri);
}

fn is_allowed_web_navigation_uri(uri: &str) -> bool {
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

fn connect_webview_signals(
    tab_id: TabId,
    tab_page: &adw::TabPage,
    webview: &webkit6::WebView,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    state: &Rc<RefCell<BrowserState>>,
    ui: &UiRefs,
) {
    {
        let hover_pill = ui.hover_pill.clone();
        webview.connect_mouse_target_changed(move |_view, hit, _modifiers| {
            if hit.context_is_link() {
                hover_pill.set_url(hit.link_uri().as_deref());
            } else {
                hover_pill.set_url(None);
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui = ui.clone();
        webview.connect_create(move |_view, nav_action| {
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

    {
        let committed_document = Rc::clone(&committed_document);
        webview.connect_load_changed(move |_view, event| {
            if event == webkit6::LoadEvent::Committed {
                committed_document.set(true);
            }
        });
    }

    {
        let trusted_uri = Rc::clone(trusted_uri);
        let tab_view = ui.tab_view.clone();
        let tab_page = tab_page.clone();
        let committed_document = Rc::clone(&committed_document);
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
                        tracing::info!(
                            uri = response_uri.as_deref().unwrap_or(""),
                            mime = mime_type.as_deref().unwrap_or(""),
                            "routing response to download manager"
                        );
                        decision.download();

                        // If a blank target="_blank" tab was opened solely for this download
                        // (no document ever committed), close it cleanly and return to the parent tab.
                        if should_autoclose_download_tab(
                            committed_document.get(),
                            view.can_go_back(),
                            tab_view.n_pages(),
                        ) {
                            let tv = tab_view.clone();
                            let page = tab_page.clone();
                            gtk4::glib::idle_add_local_once(move || {
                                tv.close_page(&page);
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
            let is_history_internal = nav_action.navigation_type()
                == webkit6::NavigationType::BackForward
                && uri.starts_with("cavatina://");

            if is_trusted || is_history_internal || is_allowed_web_navigation_uri(&uri) {
                return false;
            }

            tracing::warn!(%uri, "blocked untrusted navigation scheme");
            decision.ignore();
            true
        });
    }
    {
        let state = Rc::clone(state);
        let ui = ui.clone();
        let tab_page = tab_page.clone();
        webview.connect_uri_notify(move |view| {
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            let raw_title = view.title().map(|t| t.to_string()).unwrap_or_default();
            let title = display_title_for_uri(&uri, &raw_title);

            tab_page.set_title(&title);

            {
                let mut st = state.borrow_mut();
                let _ =
                    st.workspace_manager
                        .update_tab(tab_id, Some(uri.clone()), Some(title.clone()));
            }

            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                if !ui.omnibox.has_focus() {
                    ui.omnibox.set_text(&uri);
                }
                sync_nav_buttons(view, &ui);
            }

            if !uri.is_empty()
                && !uri.starts_with("cavatina://")
                && let Err(err) = ui.storage.record_visit(&uri, &title, now_unix_secs_i64())
            {
                tracing::warn!(%err, %uri, "failed to record visit");
            }
        });
    }

    {
        let state = Rc::clone(state);
        let ui = ui.clone();
        let tab_page = tab_page.clone();
        webview.connect_title_notify(move |view| {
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
        let ui = ui.clone();
        let tab_page = tab_page.clone();
        webview.connect_is_loading_notify(move |view| {
            tab_page.set_loading(view.is_loading());
            if ui.tab_view.selected_page().as_ref() == Some(&tab_page) {
                sync_nav_buttons(view, &ui);
            }
        });
    }
}

fn sync_nav_buttons(view: &webkit6::WebView, ui: &UiRefs) {
    ui.back_btn.set_sensitive(view.can_go_back());
    ui.forward_btn.set_sensitive(view.can_go_forward());
    if view.is_loading() {
        ui.reload_btn.set_icon_name("process-stop-symbolic");
        ui.reload_btn.set_tooltip_text(Some("Stop loading"));
    } else {
        ui.reload_btn.set_icon_name("view-refresh-symbolic");
        ui.reload_btn.set_tooltip_text(Some("Reload (Ctrl+R)"));
    }
}

fn active_webview(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) -> Option<webkit6::WebView> {
    let page = ui.tab_view.selected_page()?;
    let st = state.borrow();
    let tab_id = st.page_to_tab.get(&page)?;
    st.pages.get(tab_id).map(|entry| entry.webview.clone())
}

fn focus_omnibox(ui: &UiRefs) {
    ui.omnibox.grab_focus();
    ui.omnibox.select_region(0, -1);
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn now_unix_secs_i64() -> i64 {
    i64::try_from(now_unix_secs()).unwrap_or(i64::MAX)
}

fn display_title_for_uri(uri: &str, raw_title: &str) -> String {
    let trimmed = raw_title.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if uri == SPEED_DIAL_URL || uri == format!("{SPEED_DIAL_URL}/") {
        return String::from("Speed Dial");
    }
    let domain = extract_domain(uri);
    if !domain.is_empty() {
        return domain.to_owned();
    }
    String::from("New Tab")
}

fn extract_domain(raw_url: &str) -> &str {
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
        // Fresh target="_blank" download tab (never committed a document, no history, >1 tab).
        assert!(should_autoclose_download_tab(false, false, 2));
        assert!(should_autoclose_download_tab(false, false, 5));

        // Never close a tab that already rendered a document (same-tab download click).
        assert!(!should_autoclose_download_tab(true, false, 2));

        // Never close a tab with navigation history.
        assert!(!should_autoclose_download_tab(false, true, 2));

        // Never close the only remaining tab in the window.
        assert!(!should_autoclose_download_tab(false, false, 1));
        assert!(!should_autoclose_download_tab(false, false, 0));
    }
}
