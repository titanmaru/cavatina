mod actions;
mod lifecycle;
mod session;
mod tabs;
mod webview;

pub use lifecycle::run_gtk_window_lifecycle_check;
pub use session::{SessionCoordinator, is_allowed_external_open_uri};

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adblock_ui::{
    AdblockManager, extract_adblock_host, format_shield_status, shield_is_actively_blocking,
};
use crate::bookmarks_ui::BookmarkButton;
use crate::downloads::{DownloadsManager, NormalDownloadRouter};
use crate::find_bar::FindBar;
use crate::hover_pill::HoverUrlPill;
use crate::omnibox_popup::OmniboxAutocomplete;
use crate::permissions::PermissionBar;
use crate::prefs_ui::show_preferences_dialog;
use crate::quick_switcher::{OpenTabSnapshot, QuickAction, show_quick_switcher};
use crate::session_restore_page::{build_session_recovery_page, should_show_recovery_page};
use crate::side_panel::SidePanel;
use adw::prelude::*;
use browser_core::config::SPEED_DIAL_URL;
use browser_core::{
    Config, MultiWindowSessionSnapshot, OmniboxInput, StartupSessionState, Storage, TabId,
    WindowSession, WorkspaceManager, deserialize_multi_window_session, redact_error_for_log,
    redact_host_for_log, redact_uri_for_log, serialize_multi_window_session,
};
use gtk4::prelude::*;
use libadwaita as adw;
use webkit6::prelude::*;

use actions::{wire_app_menu, wire_nav_controls, wire_shield_popover, wire_shortcuts};
use lifecycle::{wire_hibernation_timer, wire_window_lifecycle};
use session::{attach_recovery_page, restore_window_session};
use tabs::{navigate_active_tab, open_new_tab, wire_tab_context_menu, wire_tab_view};
use webview::{
    configure_normal_cookie_storage_once, extract_domain, init_webkit_once,
    is_allowed_web_navigation_uri,
};

const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 820;
const HIBERNATION_SWEEP_INTERVAL_SECS: u32 = 30;
const ZOOM_STEP: f64 = 0.1;
const MIN_ZOOM: f64 = 0.25;
const MAX_ZOOM: f64 = 5.0;
/// Operating mode for a browser window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowMode {
    /// Standard persistent session with history and session restore.
    Normal,
    /// Ephemeral `WebKitNetworkSession` with zero writes to history or session tables.
    Private,
}

/// Handle allowing `GApplication::open` to open external `http`/`https` links in this window.
#[derive(Clone)]
pub struct WindowUrlOpener {
    open_fn: Rc<dyn Fn(&str)>,
}

impl WindowUrlOpener {
    /// Opens `url` in a new tab inside the associated browser window if allowed.
    pub fn open_tab(&self, url: &str) {
        (self.open_fn)(url);
    }
}
type NavCallbackSlot = Rc<RefCell<Option<Rc<dyn Fn(String)>>>>;
type CloseCallbackSlot = Rc<RefCell<Option<Rc<dyn Fn()>>>>;
enum WindowStartup {
    Fresh,
    InitialUrls(Vec<String>),
    RestoreWindow(WindowSession),
    Recovery(MultiWindowSessionSnapshot),
}

#[derive(Clone)]
struct WindowWeak {
    state: Weak<RefCell<BrowserState>>,
    ui: Weak<UiRefs>,
}

impl WindowWeak {
    fn new(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) -> Self {
        Self {
            state: Rc::downgrade(state),
            ui: Rc::downgrade(ui),
        }
    }

    fn upgrade(&self) -> Option<(Rc<RefCell<BrowserState>>, Rc<UiRefs>)> {
        Some((self.state.upgrade()?, self.ui.upgrade()?))
    }

    fn ui(&self) -> Option<Rc<UiRefs>> {
        self.ui.upgrade()
    }
}

struct UiRefs {
    app: adw::Application,
    window: gtk4::glib::WeakRef<adw::ApplicationWindow>,
    tab_view: adw::TabView,
    overview: adw::TabOverview,
    split_view: adw::OverlaySplitView,
    toast_overlay: adw::ToastOverlay,
    side_panel: SidePanel,
    omnibox: gtk4::Entry,
    omnibox_ac: OmniboxAutocomplete,
    back_btn: gtk4::Button,
    forward_btn: gtk4::Button,
    reload_btn: gtk4::Button,
    shield_btn: gtk4::MenuButton,
    shield_status_label: RefCell<Option<gtk4::glib::WeakRef<gtk4::Label>>>,
    bookmark_btn: BookmarkButton,
    hover_pill: HoverUrlPill,
    find_bar: FindBar,
    permission_bar: PermissionBar,
    adblock: AdblockManager,
    private_paused_hosts: Rc<RefCell<HashSet<String>>>,
    network_session: Option<webkit6::NetworkSession>,
    is_private: bool,
    config: Rc<RefCell<Config>>,
    storage: Rc<Storage>,
    session_coord: Rc<SessionCoordinator>,
}

#[derive(Clone)]
struct TabEntry {
    tab_page: adw::TabPage,
    container: gtk4::Box,
    webview: Rc<RefCell<Option<webkit6::WebView>>>,
    session_state: Rc<RefCell<Option<webkit6::WebViewSessionState>>>,
    trusted_uri: Rc<RefCell<Option<String>>>,
    is_recovery: Rc<Cell<bool>>,
    recovery_hook_id: Rc<Cell<Option<u64>>>,
    is_crashed: Rc<Cell<bool>>,
}

struct BrowserState {
    workspace_manager: WorkspaceManager,
    pages: HashMap<TabId, TabEntry>,
    page_to_tab: HashMap<adw::TabPage, TabId>,
}
/// Launches the initial normal window(s) on application startup, handling:
/// - Unexpected quit recovery page (replaces Speed Dial on crash)
/// - Multi-window session auto-restore (when clean exit and `restore_session = true`)
/// - Clean fresh start on Speed Dial / configured homepage
pub fn launch_startup_windows(
    app: &adw::Application,
    config: Rc<RefCell<Config>>,
    storage: Rc<Storage>,
    session_coord: Rc<SessionCoordinator>,
) -> WindowUrlOpener {
    if let Some(startup) = session_coord.take_startup_state()
        && let Some(raw_json) = startup.last_session_json
        && let Ok(snapshot) = deserialize_multi_window_session(&raw_json)
    {
        if should_show_recovery_page(startup.crashed, &snapshot) {
            tracing::info!(
                windows = snapshot.windows.len(),
                tabs = snapshot.total_tabs(),
                "previous session ended unexpectedly; showing recovery page"
            );
            session_coord.set_recovery_pending(true);
            let (win, opener) = build_window_with_startup(
                app,
                config,
                storage,
                session_coord,
                WindowMode::Normal,
                WindowStartup::Recovery(snapshot),
            );
            win.present();
            return opener;
        }

        if config.borrow().restore_session && !snapshot.is_empty() {
            let active_idx = snapshot
                .active_window_index
                .min(snapshot.windows.len().saturating_sub(1));
            let mut created: Vec<(adw::ApplicationWindow, WindowUrlOpener)> =
                Vec::with_capacity(snapshot.windows.len());
            for win_session in snapshot.windows {
                created.push(build_window_with_startup(
                    app,
                    Rc::clone(&config),
                    Rc::clone(&storage),
                    Rc::clone(&session_coord),
                    WindowMode::Normal,
                    WindowStartup::RestoreWindow(win_session),
                ));
            }
            for (idx, (win, _)) in created.iter().enumerate() {
                if idx != active_idx {
                    win.present();
                }
            }
            if let Some((active_win, active_opener)) = created.get(active_idx) {
                active_win.present();
                session_coord.persist_all_normal_windows();
                tracing::info!(windows = created.len(), "restored previous browser session");
                return active_opener.clone();
            }
        }
    }

    let (win, opener) = build_window_with_startup(
        app,
        config,
        storage,
        session_coord,
        WindowMode::Normal,
        WindowStartup::Fresh,
    );
    win.present();
    opener
}

/// Builds a Private (ephemeral) Cavatina browser window, optionally opening initial URLs.
pub fn build_private_window(
    app: &adw::Application,
    config: Rc<RefCell<Config>>,
    storage: Rc<Storage>,
    session_coord: Rc<SessionCoordinator>,
    urls: Vec<String>,
) -> (adw::ApplicationWindow, WindowUrlOpener) {
    let startup = if urls.is_empty() {
        WindowStartup::Fresh
    } else {
        WindowStartup::InitialUrls(urls)
    };
    build_window_with_startup(
        app,
        config,
        storage,
        session_coord,
        WindowMode::Private,
        startup,
    )
}

fn build_window_with_startup(
    app: &adw::Application,
    config: Rc<RefCell<Config>>,
    storage: Rc<Storage>,
    session_coord: Rc<SessionCoordinator>,
    mode: WindowMode,
    startup: WindowStartup,
) -> (adw::ApplicationWindow, WindowUrlOpener) {
    let is_private = mode == WindowMode::Private;

    init_webkit_once(&storage);
    configure_normal_cookie_storage_once(is_private);

    let network_session = if is_private {
        let ephemeral = webkit6::NetworkSession::new_ephemeral();
        ephemeral.set_itp_enabled(true);
        Some(ephemeral)
    } else {
        None
    };

    let window_title = if is_private {
        "Cavatina — Private"
    } else {
        "Cavatina"
    };

    let (initial_width, initial_height) = match &startup {
        WindowStartup::RestoreWindow(ws) => (
            ws.width.unwrap_or(DEFAULT_WIDTH),
            ws.height.unwrap_or(DEFAULT_HEIGHT),
        ),
        _ => (DEFAULT_WIDTH, DEFAULT_HEIGHT),
    };

    let window = adw::ApplicationWindow::builder()
        .application(app)
        .title(window_title)
        .default_width(initial_width)
        .default_height(initial_height)
        .build();
    if is_private {
        window.add_css_class("cavatina-private-window");
    }

    let style_manager = adw::StyleManager::default();
    sync_high_contrast_class(&window, style_manager.is_high_contrast());
    let high_contrast_handler_id = {
        let window_weak = window.downgrade();
        style_manager.connect_high_contrast_notify(move |sm| {
            if let Some(win) = window_weak.upgrade() {
                sync_high_contrast_class(&win, sm.is_high_contrast());
            }
        })
    };

    let tab_view = adw::TabView::new();
    let header_bar = adw::HeaderBar::new();

    let back_btn = gtk4::Button::from_icon_name("go-previous-symbolic");
    back_btn.add_css_class("flat");
    back_btn.set_tooltip_text(Some("Back (Alt+Left)"));
    back_btn.update_property(&[gtk4::accessible::Property::Label("Back")]);
    back_btn.set_sensitive(false);

    let forward_btn = gtk4::Button::from_icon_name("go-next-symbolic");
    forward_btn.add_css_class("flat");
    forward_btn.set_tooltip_text(Some("Forward (Alt+Right)"));
    forward_btn.update_property(&[gtk4::accessible::Property::Label("Forward")]);
    forward_btn.set_sensitive(false);

    let reload_btn = gtk4::Button::from_icon_name("view-refresh-symbolic");
    reload_btn.add_css_class("flat");
    reload_btn.set_tooltip_text(Some("Reload (Ctrl+R)"));
    reload_btn.update_property(&[gtk4::accessible::Property::Label("Reload")]);

    header_bar.pack_start(&back_btn);
    header_bar.pack_start(&forward_btn);
    header_bar.pack_start(&reload_btn);

    if is_private {
        let badge = gtk4::Label::new(Some("Private"));
        badge.add_css_class("cavatina-private-badge");
        badge.set_tooltip_text(Some(
            "Private window — ephemeral session, no history or session restore saved",
        ));
        badge.update_property(&[gtk4::accessible::Property::Label("Private browsing window")]);
        header_bar.pack_start(&badge);
    }

    let omnibox = gtk4::Entry::builder()
        .hexpand(true)
        .placeholder_text("Search, URL, or Ctrl+K quick switcher")
        .build();
    omnibox.add_css_class("cavatina-omnibox");
    omnibox.update_property(&[gtk4::accessible::Property::Label("Address and search bar")]);

    let adblock = session_coord.get_or_init_adblock(&config.borrow());
    let hover_pill = HoverUrlPill::new();
    let permission_bar = PermissionBar::new();

    let state = Rc::new(RefCell::new(BrowserState {
        workspace_manager: WorkspaceManager::new(),
        pages: HashMap::new(),
        page_to_tab: HashMap::new(),
    }));

    let normal_window_id = if !is_private {
        Some(session_coord.allocate_normal_window_id())
    } else {
        None
    };

    let downloads = if let Some(win_id) = normal_window_id {
        let state_weak = Rc::downgrade(&state);
        let owns_webview = Rc::new(move |view: &webkit6::WebView| {
            let Some(state) = state_weak.upgrade() else {
                return false;
            };
            let Ok(st) = state.try_borrow() else {
                return false;
            };
            st.pages.values().any(|entry| {
                entry
                    .webview
                    .borrow()
                    .as_ref()
                    .is_some_and(|existing| existing == view)
            })
        });
        DownloadsManager::new_normal(
            &window,
            win_id,
            session_coord.normal_downloads(),
            owns_webview,
        )
    } else if let Some(ref ephemeral) = network_session {
        DownloadsManager::new_private(&window, ephemeral)
    } else {
        let fallback = webkit6::NetworkSession::new_ephemeral();
        DownloadsManager::new_private(&window, &fallback)
    };

    let find_bar = {
        let state_weak = Rc::downgrade(&state);
        let tab_view_weak = tab_view.downgrade();
        FindBar::new(Rc::new(move || {
            let tab_view = tab_view_weak.upgrade()?;
            let state = state_weak.upgrade()?;
            let page = tab_view.selected_page()?;
            let st = state.borrow();
            let tab_id = st.page_to_tab.get(&page)?;
            st.pages
                .get(tab_id)
                .and_then(|entry| entry.webview.borrow().clone())
        }))
    };

    let bookmark_btn = {
        let state_weak = Rc::downgrade(&state);
        let tab_view_weak = tab_view.downgrade();
        BookmarkButton::new(
            Rc::clone(&storage),
            is_private,
            Rc::new(move || {
                let tab_view = tab_view_weak.upgrade()?;
                let state = state_weak.upgrade()?;
                let page = tab_view.selected_page()?;
                let st = state.borrow();
                let tab_id = *st.page_to_tab.get(&page)?;
                let tab = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == tab_id)?;
                Some((tab.url.clone(), tab.title.clone()))
            }),
        )
    };

    // Embed the bookmark star cleanly inside the right edge of the omnibox pill.
    let omnibox_overlay = gtk4::Overlay::new();
    omnibox_overlay.set_child(Some(&omnibox));
    omnibox_overlay.add_overlay(bookmark_btn.button());

    let omnibox_clamp = adw::Clamp::builder()
        .maximum_size(640)
        .hexpand(true)
        .child(&omnibox_overlay)
        .build();
    header_bar.set_title_widget(Some(&omnibox_clamp));

    let shield_btn = gtk4::MenuButton::new();
    shield_btn.set_icon_name("security-high-symbolic");
    shield_btn.add_css_class("flat");

    let tab_button = adw::TabButton::new();
    tab_button.set_view(Some(&tab_view));
    tab_button.set_tooltip_text(Some("Tab Overview (Ctrl+Shift+O)"));
    tab_button
        .upcast_ref::<gtk4::Widget>()
        .update_property(&[gtk4::accessible::Property::Label("Tab Overview")]);

    let app_menu_btn = gtk4::MenuButton::new();
    app_menu_btn.set_icon_name("open-menu-symbolic");
    app_menu_btn.add_css_class("flat");
    app_menu_btn.set_tooltip_text(Some("Browser Menu"));
    app_menu_btn.update_property(&[gtk4::accessible::Property::Label("Browser Menu")]);

    let new_tab_btn = gtk4::Button::from_icon_name("tab-new-symbolic");
    new_tab_btn.add_css_class("flat");
    new_tab_btn.set_tooltip_text(Some("New Tab (Ctrl+T)"));
    new_tab_btn.update_property(&[gtk4::accessible::Property::Label("New Tab")]);

    // Calm top-right chrome: Shield, transient Downloads (hidden when empty), Tab Overview, and Menu.
    header_bar.pack_end(&app_menu_btn);
    header_bar.pack_end(&tab_button);
    header_bar.pack_end(downloads.button());
    header_bar.pack_end(&shield_btn);

    let tab_bar = adw::TabBar::new();
    tab_bar.set_view(Some(&tab_view));
    tab_bar.set_autohide(false);
    tab_bar.set_end_action_widget(Some(&new_tab_btn));

    let content_overlay = gtk4::Overlay::new();
    content_overlay.set_child(Some(&tab_view));
    content_overlay.add_overlay(hover_pill.widget());

    let toast_overlay = adw::ToastOverlay::new();
    toast_overlay.set_child(Some(&content_overlay));

    let toolbar_view = adw::ToolbarView::new();
    toolbar_view.add_top_bar(&header_bar);
    toolbar_view.add_top_bar(&tab_bar);
    toolbar_view.add_top_bar(find_bar.widget());
    toolbar_view.add_top_bar(permission_bar.widget());
    toolbar_view.set_content(Some(&toast_overlay));

    // Classic Opera F4 collapsible side panel (hidden by default, zero chrome when closed).
    let split_view = adw::OverlaySplitView::new();
    split_view.set_collapsed(true);
    split_view.set_show_sidebar(false);
    split_view.set_max_sidebar_width(300.0);
    split_view.set_min_sidebar_width(260.0);
    split_view.set_content(Some(&toolbar_view));

    let overview = adw::TabOverview::new();
    overview.set_view(Some(&tab_view));
    overview.set_enable_new_tab(true);
    overview.set_child(Some(&split_view));

    window.set_content(Some(&overview));

    let clear_history_cb: Rc<dyn Fn() -> browser_core::Result<usize>> = {
        let session_coord = Rc::clone(&session_coord);
        Rc::new(move || session_coord.clear_browsing_history())
    };

    type PanelOpenCallback = Rc<dyn Fn(String)>;
    let panel_open_callback: Rc<RefCell<Option<PanelOpenCallback>>> = Rc::new(RefCell::new(None));
    let panel_close_callback: CloseCallbackSlot = Rc::new(RefCell::new(None));
    let ac_nav_callback: Rc<RefCell<Option<PanelOpenCallback>>> = Rc::new(RefCell::new(None));
    let side_panel = {
        let open_cb = Rc::clone(&panel_open_callback);
        let close_cb = Rc::clone(&panel_close_callback);
        SidePanel::new(
            Rc::clone(&storage),
            is_private,
            Rc::new(move |url| {
                if let Some(cb) = open_cb.borrow().as_ref() {
                    cb(url);
                }
            }),
            Rc::new(move || {
                if let Some(cb) = close_cb.borrow().as_ref() {
                    cb();
                }
            }),
            Rc::clone(&clear_history_cb),
        )
    };
    split_view.set_sidebar(Some(side_panel.widget()));

    let omnibox_ac = {
        let nav_cb = Rc::clone(&ac_nav_callback);
        let side_panel_for_ac = side_panel.clone();
        let split_for_ac = split_view.downgrade();
        OmniboxAutocomplete::attach(
            &omnibox,
            Rc::clone(&storage),
            is_private,
            Rc::new(move |url| {
                if let Some(cb) = nav_cb.borrow().as_ref() {
                    cb(url);
                }
            }),
            Rc::new(move || {
                side_panel_for_ac.select_history();
                if let Some(sv) = split_for_ac.upgrade() {
                    sv.set_show_sidebar(true);
                }
                side_panel_for_ac.focus_search();
            }),
            Rc::clone(&clear_history_cb),
        )
    };

    let ui = Rc::new(UiRefs {
        app: app.clone(),
        window: window.downgrade(),
        tab_view,
        overview,
        split_view,
        toast_overlay,
        side_panel,
        omnibox,
        omnibox_ac,
        back_btn,
        forward_btn,
        reload_btn,
        shield_btn: shield_btn.clone(),
        shield_status_label: RefCell::new(None),
        bookmark_btn,
        hover_pill,
        find_bar,
        permission_bar,
        adblock,
        private_paused_hosts: Rc::new(RefCell::new(HashSet::new())),
        network_session,
        is_private,
        config: Rc::clone(&config),
        storage: Rc::clone(&storage),
        session_coord: Rc::clone(&session_coord),
    });

    let opener = {
        let weak = WindowWeak::new(&state, &ui);
        WindowUrlOpener {
            open_fn: Rc::new(move |url: &str| {
                if let Some((state, ui)) = weak.upgrade()
                    && is_allowed_external_open_uri(url)
                {
                    open_new_tab(&state, &ui, url, false);
                }
            }),
        }
    };

    if let Some(win_id) = normal_window_id {
        session_coord.register_normal_window_with_id(win_id, &window, &state, opener.clone());
    }

    {
        let weak = WindowWeak::new(&state, &ui);
        *panel_open_callback.borrow_mut() = Some(Rc::new(move |url| {
            if let Some((state, ui)) = weak.upgrade()
                && is_allowed_web_navigation_uri(&url)
            {
                navigate_active_tab(&state, &ui, &url);
                ui.split_view.set_show_sidebar(false);
                focus_active_content(&state, &ui);
            }
        }));
    }

    {
        let weak = WindowWeak::new(&state, &ui);
        *panel_close_callback.borrow_mut() = Some(Rc::new(move || {
            if let Some((state, ui)) = weak.upgrade() {
                ui.split_view.set_show_sidebar(false);
                focus_active_content(&state, &ui);
            }
        }));
    }

    {
        let weak = WindowWeak::new(&state, &ui);
        *ac_nav_callback.borrow_mut() = Some(Rc::new(move |url| {
            if let Some((state, ui)) = weak.upgrade()
                && is_allowed_web_navigation_uri(&url)
            {
                navigate_active_tab(&state, &ui, &url);
            }
        }));
    }

    wire_tab_view(&state, &ui);
    wire_tab_context_menu(&window, &state, &ui);
    wire_nav_controls(&state, &ui, &tab_button, &new_tab_btn);
    wire_shield_popover(&state, &ui);
    wire_app_menu(&app_menu_btn, &downloads, &state, &ui);
    let key_controller = wire_shortcuts(&window, &state, &ui);
    let hibernation_timer_id = wire_hibernation_timer(&state, &ui);
    let adblock_listener_id = {
        let weak = WindowWeak::new(&state, &ui);
        ui.adblock.subscribe_status(Rc::new(move || {
            if let Some((state, ui)) = weak.upgrade() {
                let uri = active_tab_uri(&state, &ui);
                sync_shield_button_for_uri(&ui, uri.as_deref());
            }
        }))
    };
    wire_window_lifecycle(
        &window,
        &state,
        &ui,
        normal_window_id,
        downloads,
        hibernation_timer_id,
        key_controller,
        high_contrast_handler_id,
        adblock_listener_id,
        panel_open_callback,
        panel_close_callback,
        ac_nav_callback,
    );
    sync_shield_button_for_uri(&ui, None);

    match startup {
        WindowStartup::Recovery(snapshot) if !is_private => {
            attach_recovery_page(&state, &ui, snapshot);
        }
        WindowStartup::RestoreWindow(win_session) if !is_private => {
            if !restore_window_session(&state, &ui, win_session) {
                let initial_url = initial_start_url(&ui);
                open_new_tab(&state, &ui, &initial_url, false);
            }
        }
        WindowStartup::InitialUrls(urls) => {
            let mut opened = false;
            for url in urls {
                if is_allowed_external_open_uri(&url) {
                    open_new_tab(&state, &ui, &url, false);
                    opened = true;
                }
            }
            if !opened {
                let initial_url = initial_start_url(&ui);
                let focus_bar = omnibox_display_text_for_uri(&initial_url).is_empty();
                open_new_tab(&state, &ui, &initial_url, focus_bar);
            }
        }
        _ => {
            let initial_url = initial_start_url(&ui);
            let focus_bar = omnibox_display_text_for_uri(&initial_url).is_empty();
            open_new_tab(&state, &ui, &initial_url, focus_bar);
        }
    }

    (window, opener)
}
fn should_record_history(is_private: bool, uri: &str) -> bool {
    !is_private && !uri.is_empty() && !uri.starts_with("cavatina://") && !uri.starts_with("about:")
}

fn should_persist_session(is_private: bool) -> bool {
    !is_private
}

fn should_resume_session_persistence_after_navigation(
    is_private: bool,
    prev_uri: Option<&str>,
    next_uri: &str,
) -> bool {
    if is_private {
        return false;
    }
    if next_uri == SPEED_DIAL_URL || next_uri.strip_suffix('/') == Some(SPEED_DIAL_URL) {
        return false;
    }
    prev_uri != Some(next_uri)
}
fn initial_start_url(ui: &UiRefs) -> String {
    let cfg = ui.config.borrow();
    if ui.is_private || cfg.homepage.trim().is_empty() {
        SPEED_DIAL_URL.to_owned()
    } else {
        cfg.homepage.clone()
    }
}
fn clear_box_children(container: &gtk4::Box) {
    while let Some(child) = container.first_child() {
        container.remove(&child);
    }
}

fn is_host_paused_for_window(ui: &UiRefs, host: &str) -> bool {
    if ui.is_private {
        ui.private_paused_hosts.borrow().contains(host)
    } else {
        ui.adblock.is_host_paused(host)
    }
}

fn sync_webview_adblock_for_uri(ui: &UiRefs, webview: &webkit6::WebView, uri: Option<&str>) {
    let Some(ucm) = webview.user_content_manager() else {
        return;
    };
    let force_paused = if ui.is_private {
        uri.and_then(extract_adblock_host)
            .is_some_and(|host| ui.private_paused_hosts.borrow().contains(&host))
    } else {
        false
    };
    ui.adblock
        .sync_ucm_for_uri(&ucm, uri, force_paused, ui.is_private);
}

fn sync_high_contrast_class(window: &adw::ApplicationWindow, high_contrast: bool) {
    if high_contrast {
        window.add_css_class("cavatina-high-contrast");
    } else {
        window.remove_css_class("cavatina-high-contrast");
    }
}

fn sync_shield_button_for_uri(ui: &UiRefs, uri: Option<&str>) {
    let status = ui.adblock.status();
    let host = uri.and_then(extract_adblock_host);
    let site_paused = host
        .as_deref()
        .is_some_and(|h| is_host_paused_for_window(ui, h));
    let (tooltip, caption) =
        format_shield_status(status, host.as_deref(), site_paused, ui.is_private);

    if shield_is_actively_blocking(status, site_paused) {
        ui.shield_btn.add_css_class("cavatina-shield-active");
        ui.shield_btn.set_icon_name("security-high-symbolic");
    } else {
        ui.shield_btn.remove_css_class("cavatina-shield-active");
        ui.shield_btn.set_icon_name("security-low-symbolic");
    }
    ui.shield_btn.set_tooltip_text(Some(&tooltip));
    ui.shield_btn
        .update_property(&[gtk4::accessible::Property::Label(&tooltip)]);
    if let Some(lbl) = ui
        .shield_status_label
        .borrow()
        .as_ref()
        .and_then(|w| w.upgrade())
    {
        lbl.set_text(&caption);
    }
}

fn active_tab_uri(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) -> Option<String> {
    let page = ui.tab_view.selected_page()?;
    let st = state.borrow();
    let &tab_id = st.page_to_tab.get(&page)?;
    st.workspace_manager
        .active_workspace()
        .tabs
        .iter()
        .find(|t| t.id == tab_id)
        .map(|t| t.url.clone())
}
fn sync_nav_buttons(view: &webkit6::WebView, ui: &UiRefs) {
    ui.back_btn.set_sensitive(view.can_go_back());
    ui.forward_btn.set_sensitive(view.can_go_forward());
    if view.is_loading() {
        ui.reload_btn.set_icon_name("process-stop-symbolic");
        ui.reload_btn.set_tooltip_text(Some("Stop loading"));
        ui.reload_btn
            .update_property(&[gtk4::accessible::Property::Label("Stop loading")]);
    } else {
        ui.reload_btn.set_icon_name("view-refresh-symbolic");
        ui.reload_btn.set_tooltip_text(Some("Reload (Ctrl+R)"));
        ui.reload_btn
            .update_property(&[gtk4::accessible::Property::Label("Reload")]);
    }
}

fn focus_active_content(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    if let Some(view) = active_webview(state, ui) {
        view.grab_focus();
    }
}

fn active_webview(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) -> Option<webkit6::WebView> {
    let page = ui.tab_view.selected_page()?;
    let st = state.borrow();
    let tab_id = st.page_to_tab.get(&page)?;
    st.pages
        .get(tab_id)
        .and_then(|entry| entry.webview.borrow().clone())
}

fn omnibox_display_text_for_uri(uri: &str) -> &str {
    let trimmed = uri.trim();
    if trimmed == SPEED_DIAL_URL || trimmed.strip_suffix('/') == Some(SPEED_DIAL_URL) {
        ""
    } else {
        trimmed
    }
}

fn sync_omnibox_for_uri(ui: &UiRefs, uri: &str) {
    ui.omnibox_ac
        .set_programmatic_text(omnibox_display_text_for_uri(uri));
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

pub(super) fn strip_unsafe_display_chars(input: &str) -> String {
    input
        .chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    *ch,
                    '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{061C}'
                        | '\u{FEFF}'
                )
        })
        .collect()
}

fn display_title_for_uri(uri: &str, raw_title: &str) -> String {
    let cleaned = strip_unsafe_display_chars(raw_title);
    let trimmed = cleaned.trim();
    if !trimmed.is_empty() {
        return trimmed.to_owned();
    }
    if uri == SPEED_DIAL_URL || uri == format!("{SPEED_DIAL_URL}/") {
        return String::from("Speed Dial");
    }
    let domain = strip_unsafe_display_chars(extract_domain(uri));
    if !domain.is_empty() {
        return domain;
    }
    String::from("New Tab")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_title_strips_bidi_and_control_chars() {
        assert_eq!(
            display_title_for_uri("https://example.com", "Safe\u{202E}Title\u{0007}"),
            "SafeTitle"
        );
        assert_eq!(
            display_title_for_uri("https://ex\u{202E}ample.com/path", ""),
            "example.com"
        );
    }

    #[test]
    fn private_window_blocks_history_and_session_persistence() {
        assert!(!should_record_history(true, "https://github.com"));
        assert!(!should_record_history(true, "http://localhost:8080"));
        assert!(!should_persist_session(true));

        assert!(should_record_history(false, "https://github.com"));
        assert!(!should_record_history(false, "cavatina://speeddial"));
        assert!(!should_record_history(false, "about:blank"));
        assert!(!should_record_history(false, ""));
        assert!(should_persist_session(false));
    }
    #[test]
    fn omnibox_display_text_hides_speed_dial_uri() {
        assert_eq!(omnibox_display_text_for_uri("cavatina://speeddial"), "");
        assert_eq!(omnibox_display_text_for_uri("cavatina://speeddial/"), "");
        assert_eq!(
            omnibox_display_text_for_uri("https://github.com/titanmaru"),
            "https://github.com/titanmaru"
        );
    }
    #[test]
    fn speed_dial_normalization_does_not_resume_paused_session_persistence() {
        assert!(!should_resume_session_persistence_after_navigation(
            false,
            Some(SPEED_DIAL_URL),
            "cavatina://speeddial/",
        ));
        assert!(!should_resume_session_persistence_after_navigation(
            false,
            Some("https://example.com"),
            SPEED_DIAL_URL,
        ));
        assert!(!should_resume_session_persistence_after_navigation(
            true,
            Some(SPEED_DIAL_URL),
            "https://example.com",
        ));
        assert!(!should_resume_session_persistence_after_navigation(
            false,
            Some("https://example.com"),
            "https://example.com",
        ));
        assert!(should_resume_session_persistence_after_navigation(
            false,
            Some(SPEED_DIAL_URL),
            "https://example.com",
        ));
    }
}
