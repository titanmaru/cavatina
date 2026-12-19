use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::{Rc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::adblock_ui::{AdblockManager, extract_adblock_host};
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

const SPEED_DIAL_TEMPLATE: &str = include_str!("speeddial.html");
const DEFAULT_WIDTH: i32 = 1280;
const DEFAULT_HEIGHT: i32 = 820;
const HIBERNATION_SWEEP_INTERVAL_SECS: u32 = 30;
const ZOOM_STEP: f64 = 0.1;
const MIN_ZOOM: f64 = 0.25;
const MAX_ZOOM: f64 = 5.0;

thread_local! {
    static WEBKIT_RUNTIME_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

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

/// Returns `true` only for `http://` or `https://` URLs with a non-empty host
/// passed from external desktop apps via `.desktop` / `GApplication::open`.
pub fn is_allowed_external_open_uri(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

struct NormalWindowRecord {
    id: u64,
    window: gtk4::glib::WeakRef<adw::ApplicationWindow>,
    state: Weak<RefCell<BrowserState>>,
    opener: WindowUrlOpener,
}

type RecoveryDismissHook = Rc<dyn Fn()>;
type NavCallbackSlot = Rc<RefCell<Option<Rc<dyn Fn(String)>>>>;

/// Coordinates multi-window session snapshots, crash recovery state, shared
/// normal-session download routing, and adblock filters across all browser windows.
pub struct SessionCoordinator {
    storage: Rc<Storage>,
    adblock: RefCell<Option<AdblockManager>>,
    normal_downloads: NormalDownloadRouter,
    startup_state: RefCell<Option<StartupSessionState>>,
    normal_windows: RefCell<Vec<NormalWindowRecord>>,
    next_window_id: Cell<u64>,
    recovery_dismiss_hooks: RefCell<Vec<(u64, RecoveryDismissHook)>>,
    next_recovery_hook_id: Cell<u64>,
    recovery_pending: Cell<bool>,
    session_persistence_paused_after_clear: Cell<bool>,
    shutting_down: Cell<bool>,
}

impl SessionCoordinator {
    /// Creates a new coordinator backed by `storage`.
    pub fn new(storage: Rc<Storage>) -> Self {
        Self {
            storage,
            adblock: RefCell::new(None),
            normal_downloads: NormalDownloadRouter::new(),
            startup_state: RefCell::new(None),
            normal_windows: RefCell::new(Vec::new()),
            next_window_id: Cell::new(1),
            recovery_dismiss_hooks: RefCell::new(Vec::new()),
            next_recovery_hook_id: Cell::new(1),
            recovery_pending: Cell::new(false),
            session_persistence_paused_after_clear: Cell::new(false),
            shutting_down: Cell::new(false),
        }
    }

    fn normal_downloads(&self) -> &NormalDownloadRouter {
        &self.normal_downloads
    }

    /// Runs once on primary `GApplication::startup`: promotes the prior live session
    /// into `last_session`, records crash status, and marks this run as active.
    pub fn initialize_on_startup(&self) {
        match self.storage.begin_session_startup(now_unix_secs_i64()) {
            Ok(state) => {
                *self.startup_state.borrow_mut() = Some(state);
            }
            Err(err) => {
                tracing::warn!(%err, "failed to initialize session startup state");
            }
        }
    }

    /// Consumes the startup session state once when creating the initial normal window(s).
    fn take_startup_state(&self) -> Option<StartupSessionState> {
        self.startup_state.borrow_mut().take()
    }

    fn set_recovery_pending(&self, pending: bool) {
        self.recovery_pending.set(pending);
    }

    fn clear_recovery_pending(&self) {
        self.recovery_pending.set(false);
    }

    fn register_recovery_dismiss_hook(&self, hook: RecoveryDismissHook) -> u64 {
        let id = self.next_recovery_hook_id.get();
        self.next_recovery_hook_id.set(id.saturating_add(1));
        self.recovery_dismiss_hooks.borrow_mut().push((id, hook));
        id
    }

    fn unregister_recovery_dismiss_hook(&self, hook_id: u64) {
        self.recovery_dismiss_hooks
            .borrow_mut()
            .retain(|(id, _)| *id != hook_id);
    }

    /// Atomically clears browsing history, `last_session`, and the live `sessions` row.
    ///
    /// Preserves currently open ordinary tabs in memory, replaces any visible crash
    /// recovery preview placeholders with a fresh page, clears pending recovery state,
    /// and pauses session re-persistence until the user performs a new normal-window
    /// navigation or opens a new normal tab/window (so closing or crashing immediately
    /// after clearing cannot resurrect cleared URLs).
    pub fn clear_browsing_history(&self) -> browser_core::Result<usize> {
        let deleted = self.storage.clear_history_and_sessions()?;
        self.recovery_pending.set(false);
        self.session_persistence_paused_after_clear.set(true);
        let hooks: Vec<RecoveryDismissHook> = self
            .recovery_dismiss_hooks
            .borrow_mut()
            .drain(..)
            .map(|(_, hook)| hook)
            .collect();
        for hook in hooks {
            hook();
        }
        Ok(deleted)
    }

    fn resume_session_persistence(&self) {
        self.session_persistence_paused_after_clear.set(false);
    }

    fn can_persist_sessions(&self) -> bool {
        !self.recovery_pending.get()
            && !self.session_persistence_paused_after_clear.get()
            && !self.shutting_down.get()
    }

    fn get_or_init_adblock(&self, cfg: &Config) -> AdblockManager {
        if let Some(existing) = self.adblock.borrow().as_ref() {
            return existing.clone();
        }
        let data_dir = Config::default_data_dir()
            .unwrap_or_else(|_| std::env::temp_dir().join("cavatina-data"));
        let initial_paused: HashSet<String> = self
            .storage
            .list_adblock_allowlist()
            .unwrap_or_default()
            .into_iter()
            .collect();
        let manager = AdblockManager::new(
            data_dir.join("filters"),
            data_dir.join("webkit-filters"),
            cfg.adblock_enabled,
            cfg.adblock_list_urls.clone(),
            initial_paused,
        );
        *self.adblock.borrow_mut() = Some(manager.clone());
        manager
    }

    fn allocate_normal_window_id(&self) -> u64 {
        let id = self.next_window_id.get();
        self.next_window_id.set(id.saturating_add(1));
        id
    }

    fn register_normal_window_with_id(
        &self,
        id: u64,
        window: &adw::ApplicationWindow,
        state: &Rc<RefCell<BrowserState>>,
        opener: WindowUrlOpener,
    ) {
        self.normal_windows.borrow_mut().push(NormalWindowRecord {
            id,
            window: window.downgrade(),
            state: Rc::downgrade(state),
            opener,
        });
    }

    fn unregister_normal_window(&self, window_id: u64) {
        self.normal_windows
            .borrow_mut()
            .retain(|rec| rec.id != window_id && rec.window.upgrade().is_some());
    }

    /// Returns `true` if at least one live Normal window is currently open.
    pub fn has_live_normal_window(&self) -> bool {
        let mut records = self.normal_windows.borrow_mut();
        records.retain(|rec| rec.window.upgrade().is_some());
        !records.is_empty()
    }

    /// Presents the currently active (or most recent live) Normal window, returning `true`
    /// if one was found. Never focuses a Private window.
    pub fn focus_active_normal_window(&self) -> bool {
        let target = {
            let mut records = self.normal_windows.borrow_mut();
            records.retain(|rec| rec.window.upgrade().is_some());
            records
                .iter()
                .filter_map(|rec| rec.window.upgrade())
                .find(|win| win.is_active())
                .or_else(|| records.iter().rev().find_map(|rec| rec.window.upgrade()))
        };
        if let Some(win) = target {
            win.present();
            true
        } else {
            false
        }
    }

    /// Opens an external `http`/`https` URI in the active (or most recent live) Normal window.
    /// Returns `false` if no live Normal window is open.
    pub fn open_url_in_normal_window(&self, url: &str) -> bool {
        let target = {
            let mut records = self.normal_windows.borrow_mut();
            records.retain(|rec| rec.window.upgrade().is_some());
            records
                .iter()
                .filter_map(|rec| Some((rec.window.upgrade()?, rec.opener.clone())))
                .find(|(win, _)| win.is_active())
                .or_else(|| {
                    records
                        .iter()
                        .rev()
                        .find_map(|rec| Some((rec.window.upgrade()?, rec.opener.clone())))
                })
        };
        if let Some((win, opener)) = target {
            opener.open_tab(url);
            win.present();
            true
        } else {
            false
        }
    }

    fn persist_all_normal_windows(&self) {
        if !self.can_persist_sessions() {
            return;
        }
        self.save_normal_windows_snapshot();
    }

    fn save_normal_windows_snapshot(&self) {
        let live_records: Vec<(adw::ApplicationWindow, Rc<RefCell<BrowserState>>)> = {
            let mut records = self.normal_windows.borrow_mut();
            records.retain(|rec| rec.window.upgrade().is_some() && rec.state.upgrade().is_some());
            records
                .iter()
                .filter_map(|rec| Some((rec.window.upgrade()?, rec.state.upgrade()?)))
                .collect()
        };

        if live_records.is_empty() {
            return;
        }

        let mut snapshots = Vec::with_capacity(live_records.len());
        let mut active_idx = 0usize;

        for (win, state) in &live_records {
            let Ok(st) = state.try_borrow() else {
                continue;
            };
            let recovery_ids: HashSet<TabId> = st
                .pages
                .iter()
                .filter(|(_, entry)| entry.is_recovery.get())
                .map(|(id, _)| *id)
                .collect();
            let ws = workspace_without_recovery_tabs(
                st.workspace_manager.active_workspace(),
                &recovery_ids,
            );
            if ws.tabs.is_empty() {
                continue;
            }
            let width = win.width();
            let height = win.height();
            let dims = if width > 0 && height > 0 {
                Some((width, height))
            } else {
                None
            };
            if win.is_active() {
                active_idx = snapshots.len();
            }
            snapshots.push((ws, dims));
        }

        if snapshots.is_empty() {
            return;
        }

        let refs: Vec<(&browser_core::Workspace, Option<(i32, i32)>)> =
            snapshots.iter().map(|(ws, dims)| (ws, *dims)).collect();

        match serialize_multi_window_session(&refs, active_idx) {
            Ok(payload) => {
                if let Err(err) = self.storage.save_session(&payload, now_unix_secs_i64()) {
                    tracing::warn!(%err, "failed to persist multi-window session snapshot");
                }
            }
            Err(err) => {
                tracing::warn!(%err, "failed to serialize multi-window session snapshot");
            }
        }
    }

    fn on_normal_window_closing(&self, window_id: u64) {
        if self.shutting_down.get() {
            self.normal_windows
                .borrow_mut()
                .retain(|rec| rec.id != window_id);
            return;
        }

        let remaining_others = {
            let mut records = self.normal_windows.borrow_mut();
            records.retain(|rec| rec.window.upgrade().is_some());
            records.iter().filter(|rec| rec.id != window_id).count()
        };

        // If this is the last normal window closing, persist it before unregistering
        // so its tabs are remembered for the next launch (unless paused after clear/recovery).
        if remaining_others == 0 && self.can_persist_sessions() {
            self.save_normal_windows_snapshot();
        }

        self.normal_windows
            .borrow_mut()
            .retain(|rec| rec.id != window_id);

        if remaining_others > 0 && self.can_persist_sessions() {
            self.save_normal_windows_snapshot();
        }
    }

    /// Snapshots all open normal windows together, marks clean shutdown, and quits the app.
    pub fn quit_application(&self, app: &adw::Application) {
        if self.can_persist_sessions() {
            self.save_normal_windows_snapshot();
        }
        self.shutting_down.set(true);
        self.mark_clean_shutdown();
        app.quit();
    }

    /// Marks the current run as cleanly exited so the next launch will not show crash recovery.
    pub fn mark_clean_shutdown(&self) {
        if let Err(err) = self.storage.set_clean_exit(true) {
            tracing::warn!(%err, "failed to record clean shutdown state");
        }
    }

    /// Loads and validates the previous run's multi-window session snapshot, if any.
    pub fn load_restorable_last_session(&self) -> Option<MultiWindowSessionSnapshot> {
        let raw = self.storage.load_last_session().ok()??;
        let snapshot = deserialize_multi_window_session(&raw).ok()?;
        if snapshot.is_empty() {
            None
        } else {
            Some(snapshot)
        }
    }
}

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

    if is_private {
        let badge = gtk4::Label::new(Some("Private"));
        badge.add_css_class("cavatina-private-badge");
        badge.set_tooltip_text(Some(
            "Private window — ephemeral session, no history or session restore saved",
        ));
        header_bar.pack_start(&badge);
    }

    let omnibox = gtk4::Entry::builder()
        .hexpand(true)
        .placeholder_text("Search, URL, or Ctrl+K quick switcher")
        .build();
    omnibox.add_css_class("cavatina-omnibox");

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

    let app_menu_btn = gtk4::MenuButton::new();
    app_menu_btn.set_icon_name("open-menu-symbolic");
    app_menu_btn.add_css_class("flat");
    app_menu_btn.set_tooltip_text(Some("Browser Menu"));

    let new_tab_btn = gtk4::Button::from_icon_name("tab-new-symbolic");
    new_tab_btn.add_css_class("flat");
    new_tab_btn.set_tooltip_text(Some("New Tab (Ctrl+T)"));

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
    let ac_nav_callback: Rc<RefCell<Option<PanelOpenCallback>>> = Rc::new(RefCell::new(None));
    let side_panel = {
        let open_cb = Rc::clone(&panel_open_callback);
        let split_weak = split_view.downgrade();
        SidePanel::new(
            Rc::clone(&storage),
            is_private,
            Rc::new(move |url| {
                if let Some(cb) = open_cb.borrow().as_ref() {
                    cb(url);
                }
            }),
            Rc::new(move || {
                if let Some(sv) = split_weak.upgrade() {
                    sv.set_show_sidebar(false);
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
    wire_window_lifecycle(
        &window,
        &state,
        &ui,
        normal_window_id,
        downloads,
        hibernation_timer_id,
        key_controller,
        panel_open_callback,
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

fn init_webkit_once(storage: &Rc<Storage>) {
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

fn configure_webview_settings(settings: &webkit6::Settings) {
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

fn adjust_active_zoom(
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

fn apply_saved_site_zoom(view: &webkit6::WebView, storage: &Storage, uri: &str) {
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

fn toggle_side_panel(ui: &UiRefs) {
    let next = !ui.split_view.shows_sidebar();
    if next {
        ui.side_panel.refresh();
    }
    ui.split_view.set_show_sidebar(next);
    if next {
        ui.side_panel.focus_search();
    }
}

fn initial_start_url(ui: &UiRefs) -> String {
    let cfg = ui.config.borrow();
    if ui.is_private || cfg.homepage.trim().is_empty() {
        SPEED_DIAL_URL.to_owned()
    } else {
        cfg.homepage.clone()
    }
}

fn persist_session_if_normal(_state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    if !should_persist_session(ui.is_private) {
        return;
    }
    ui.session_coord.persist_all_normal_windows();
}

fn restore_window_session(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    win_session: WindowSession,
) -> bool {
    if win_session.tabs.is_empty() {
        return false;
    }

    let mut active_page: Option<adw::TabPage> = None;
    let now = now_unix_secs();

    for (idx, saved) in win_session.tabs.into_iter().enumerate() {
        let is_active = idx == win_session.active_index;
        let initial_title = display_title_for_uri(&saved.url, &saved.title);
        let tab_id = {
            let mut st = state.borrow_mut();
            let id = st
                .workspace_manager
                .open_tab(&saved.url, &initial_title, now);
            if saved.pinned {
                let _ = st.workspace_manager.toggle_pin(id);
            }
            id
        };

        let page = attach_tab_page(
            state,
            ui,
            tab_id,
            &saved.url,
            &initial_title,
            false,
            !is_active,
            is_active,
        );
        if saved.pinned {
            ui.tab_view.set_page_pinned(&page, true);
        }
        if is_active {
            active_page = Some(page);
        }
    }

    if let Some(page) = active_page {
        ui.tab_view.set_selected_page(&page);
    }

    true
}

fn replace_recovery_tab_with_fresh_page(
    tab_id: TabId,
    entry: &TabEntry,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    target: &str,
    persist_after: bool,
) {
    if !entry.is_recovery.replace(false) {
        return;
    }
    if let Some(hook_id) = entry.recovery_hook_id.take() {
        ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
    }
    let tab_still_open = state.borrow().pages.contains_key(&tab_id);
    if !tab_still_open {
        return;
    }

    let title = display_title_for_uri(target, "");
    {
        let mut st = state.borrow_mut();
        let _ =
            st.workspace_manager
                .update_tab(tab_id, Some(target.to_owned()), Some(title.clone()));
    }
    entry.tab_page.set_title(&title);

    let webview = wake_tab_if_needed(tab_id, entry, target, state, ui);
    if ui.tab_view.selected_page().as_ref() == Some(&entry.tab_page) {
        sync_omnibox_for_uri(ui, target);
        ui.bookmark_btn.sync_for_url(target);
        sync_shield_button_for_uri(ui, Some(target));
        webview.grab_focus();
    }

    if persist_after {
        persist_session_if_normal(state, ui);
    }
}

fn attach_recovery_page(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    snapshot: MultiWindowSessionSnapshot,
) {
    let tab_id = {
        let mut st = state.borrow_mut();
        st.workspace_manager
            .open_tab(SPEED_DIAL_URL, "Restore Session", now_unix_secs())
    };

    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    container.set_vexpand(true);
    container.set_hexpand(true);

    let trusted_uri: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let is_recovery = Rc::new(Cell::new(true));
    let recovery_hook_id = Rc::new(Cell::new(None));
    let webview_slot: Rc<RefCell<Option<webkit6::WebView>>> = Rc::new(RefCell::new(None));
    let tab_page = ui.tab_view.append(&container);
    tab_page.set_title("Restore Session");

    let entry = TabEntry {
        tab_page: tab_page.clone(),
        container: container.clone(),
        webview: Rc::clone(&webview_slot),
        session_state: Rc::new(RefCell::new(None)),
        trusted_uri: Rc::clone(&trusted_uri),
        is_recovery: Rc::clone(&is_recovery),
        recovery_hook_id: Rc::clone(&recovery_hook_id),
        is_crashed: Rc::new(Cell::new(false)),
    };

    {
        let mut st = state.borrow_mut();
        st.pages.insert(tab_id, entry.clone());
        st.page_to_tab.insert(tab_page.clone(), tab_id);
    }

    let dismiss_hook_id = {
        let weak = WindowWeak::new(state, ui);
        let entry = entry.clone();
        ui.session_coord
            .register_recovery_dismiss_hook(Rc::new(move || {
                if let Some((state, ui)) = weak.upgrade() {
                    replace_recovery_tab_with_fresh_page(
                        tab_id,
                        &entry,
                        &state,
                        &ui,
                        SPEED_DIAL_URL,
                        false,
                    );
                }
            }))
    };
    recovery_hook_id.set(Some(dismiss_hook_id));

    let on_restore = {
        let weak = WindowWeak::new(state, ui);
        Rc::new(move || {
            if let Some((state, ui)) = weak.upgrade() {
                reopen_last_session(&state, &ui);
            }
        })
    };

    let on_start_new = {
        let weak = WindowWeak::new(state, ui);
        let entry = entry.clone();
        Rc::new(move || {
            if let Some((state, ui)) = weak.upgrade() {
                ui.session_coord.clear_recovery_pending();
                let target = initial_start_url(&ui);
                replace_recovery_tab_with_fresh_page(tab_id, &entry, &state, &ui, &target, true);
            }
        })
    };

    let recovery_widget = build_session_recovery_page(&snapshot, on_restore, on_start_new);
    container.append(&recovery_widget);

    ui.tab_view.set_selected_page(&tab_page);
    ui.omnibox_ac.set_programmatic_text("");
    ui.bookmark_btn.sync_for_url(SPEED_DIAL_URL);
    ui.back_btn.set_sensitive(false);
    ui.forward_btn.set_sensitive(false);
}

fn workspace_without_recovery_tabs(
    ws: &browser_core::Workspace,
    recovery_ids: &HashSet<TabId>,
) -> browser_core::Workspace {
    let mut filtered = ws.clone();
    if recovery_ids.is_empty() {
        return filtered;
    }
    filtered.tabs.retain(|tab| !recovery_ids.contains(&tab.id));
    if filtered
        .active_tab
        .is_some_and(|id| recovery_ids.contains(&id))
    {
        filtered.active_tab = filtered.tabs.first().map(|t| t.id);
    }
    filtered
}

fn can_replace_single_blank_tab(
    tab_count: usize,
    is_recovery: bool,
    url: &str,
    pinned: bool,
) -> bool {
    tab_count == 1
        && (is_recovery
            || (!pinned
                && (url == SPEED_DIAL_URL || url.strip_suffix('/') == Some(SPEED_DIAL_URL))))
}

fn reopen_last_session(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    if ui.is_private {
        return;
    }

    let Some(snapshot) = ui.session_coord.load_restorable_last_session() else {
        return;
    };

    ui.session_coord.clear_recovery_pending();
    ui.session_coord.resume_session_persistence();

    let replaceable_page: Option<(TabId, adw::TabPage)> = {
        let st = state.borrow();
        let tabs = &st.workspace_manager.active_workspace().tabs;
        if tabs.len() == 1 {
            let only = &tabs[0];
            st.pages.get(&only.id).and_then(|entry| {
                if can_replace_single_blank_tab(
                    tabs.len(),
                    entry.is_recovery.get(),
                    &only.url,
                    only.pinned,
                ) {
                    Some((only.id, entry.tab_page.clone()))
                } else {
                    None
                }
            })
        } else {
            None
        }
    };

    let active_win_idx = snapshot
        .active_window_index
        .min(snapshot.windows.len().saturating_sub(1));
    let mut windows_iter = snapshot.windows.into_iter().enumerate();
    let mut spawned_windows: Vec<(usize, adw::ApplicationWindow)> = Vec::new();
    let mut active_is_current = false;

    if let Some((old_id, old_page)) = replaceable_page
        && let Some((idx, first_win)) = windows_iter.next()
    {
        if let (Some(w), Some(h)) = (first_win.width, first_win.height)
            && let Some(win) = ui.window.upgrade()
        {
            win.set_default_size(w, h);
        }
        if restore_window_session(state, ui, first_win) {
            let removed_entry = {
                let mut st = state.borrow_mut();
                st.page_to_tab.remove(&old_page);
                let entry = st.pages.remove(&old_id);
                let _ = st.workspace_manager.close_tab(old_id);
                entry
            };
            if let Some(entry) = removed_entry {
                entry.is_recovery.set(false);
                if let Some(hook_id) = entry.recovery_hook_id.take() {
                    ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
                }
                let _old_view = entry.webview.borrow_mut().take();
                *entry.session_state.borrow_mut() = None;
                clear_box_children(&entry.container);
            }
            ui.tab_view.close_page(&old_page);
            if idx == active_win_idx {
                active_is_current = true;
            }
        }
    }

    for (idx, win_session) in windows_iter {
        let (win, _) = build_window_with_startup(
            &ui.app,
            Rc::clone(&ui.config),
            Rc::clone(&ui.storage),
            Rc::clone(&ui.session_coord),
            WindowMode::Normal,
            WindowStartup::RestoreWindow(win_session),
        );
        spawned_windows.push((idx, win));
    }

    for (idx, win) in &spawned_windows {
        if *idx != active_win_idx {
            win.present();
        }
    }
    if active_is_current {
        if let Some(win) = ui.window.upgrade() {
            win.present();
        }
    } else if let Some((_, active_win)) = spawned_windows.iter().find(|(i, _)| *i == active_win_idx)
    {
        active_win.present();
    } else if let Some((_, last_win)) = spawned_windows.last() {
        last_win.present();
    }

    ui.session_coord.persist_all_normal_windows();
}

fn wire_tab_context_menu(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) {
    let menu = gtk4::gio::Menu::new();
    menu.append(Some("Pin / Unpin Tab"), Some("tab.toggle-pin"));
    menu.append(Some("Mute / Unmute Tab"), Some("tab.toggle-mute"));
    menu.append(Some("Duplicate Tab"), Some("tab.duplicate"));
    menu.append(Some("Close Other Tabs"), Some("tab.close-others"));
    ui.tab_view.set_menu_model(Some(&menu));

    let target_page: Rc<RefCell<Option<gtk4::glib::WeakRef<adw::TabPage>>>> =
        Rc::new(RefCell::new(None));

    let actions = gtk4::gio::SimpleActionGroup::new();

    let close_others_action = gtk4::gio::SimpleAction::new("close-others", None);
    {
        let target_page = Rc::clone(&target_page);
        let tab_view_weak = ui.tab_view.downgrade();
        close_others_action.connect_activate(move |_, _| {
            let Some(tab_view) = tab_view_weak.upgrade() else {
                return;
            };
            let Some(keep) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let mut to_close = Vec::new();
            for i in 0..tab_view.n_pages() {
                let page = tab_view.nth_page(i);
                if page != keep && !page.is_pinned() {
                    to_close.push(page);
                }
            }
            for page in to_close {
                tab_view.close_page(&page);
            }
        });
    }
    actions.add_action(&close_others_action);

    let toggle_pin_action = gtk4::gio::SimpleAction::new("toggle-pin", None);
    {
        let target_page = Rc::clone(&target_page);
        let weak = WindowWeak::new(state, ui);
        toggle_pin_action.connect_activate(move |_, _| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let next_pinned = !page.is_pinned();
            ui.tab_view.set_page_pinned(&page, next_pinned);
            {
                let mut st = state.borrow_mut();
                if let Some(&tab_id) = st.page_to_tab.get(&page) {
                    let _ = st.workspace_manager.toggle_pin(tab_id);
                }
            }
            persist_session_if_normal(&state, &ui);
        });
    }
    actions.add_action(&toggle_pin_action);

    let toggle_mute_action = gtk4::gio::SimpleAction::new("toggle-mute", None);
    {
        let target_page = Rc::clone(&target_page);
        let state_weak = Rc::downgrade(state);
        toggle_mute_action.connect_activate(move |_, _| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let webview = {
                let st = state.borrow();
                st.page_to_tab
                    .get(&page)
                    .and_then(|id| st.pages.get(id))
                    .and_then(|entry| entry.webview.borrow().clone())
            };
            if let Some(view) = webview {
                let next_muted = !view.is_muted();
                view.set_is_muted(next_muted);
                sync_tab_indicator_icon(&page, false, next_muted, view.is_playing_audio());
            }
        });
    }
    actions.add_action(&toggle_mute_action);

    let duplicate_action = gtk4::gio::SimpleAction::new("duplicate", None);
    {
        let target_page = Rc::clone(&target_page);
        let weak = WindowWeak::new(state, ui);
        duplicate_action.connect_activate(move |_, _| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = target_page.borrow().as_ref().and_then(|w| w.upgrade()) else {
                return;
            };
            let url = {
                let st = state.borrow();
                st.page_to_tab.get(&page).and_then(|&tab_id| {
                    st.workspace_manager
                        .active_workspace()
                        .tabs
                        .iter()
                        .find(|t| t.id == tab_id)
                        .map(|t| t.url.clone())
                })
            };
            if let Some(url) = url {
                open_new_tab(&state, &ui, &url, false);
            }
        });
    }
    actions.add_action(&duplicate_action);

    window.insert_action_group("tab", Some(&actions));

    {
        let target_page = Rc::clone(&target_page);
        let close_others = close_others_action;
        ui.tab_view.connect_setup_menu(move |view, page| {
            *target_page.borrow_mut() = page.map(adw::TabPage::downgrade);
            close_others.set_enabled(view.n_pages() > 1);
        });
    }
}

fn wire_tab_view(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    {
        let weak = WindowWeak::new(state, ui);
        ui.tab_view.connect_selected_page_notify(move |view| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(page) = view.selected_page() else {
                ui.permission_bar.set_active_tab(None);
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
                let entry = st.pages.get(&tab_id).cloned();
                (tab_id, url, entry)
            };

            let (tab_id, url, entry) = selected;
            ui.hover_pill.set_url(None);
            ui.find_bar.on_active_tab_changed();

            if let Some(entry) = entry {
                if entry.is_recovery.get() {
                    ui.omnibox_ac.set_programmatic_text("");
                    ui.bookmark_btn.sync_for_url(SPEED_DIAL_URL);
                    ui.permission_bar.set_active_tab(None);
                    ui.back_btn.set_sensitive(false);
                    ui.forward_btn.set_sensitive(false);
                    sync_shield_button_for_uri(&ui, None);
                    return;
                }

                if entry.is_crashed.get() {
                    sync_omnibox_for_uri(&ui, &url);
                    ui.bookmark_btn.sync_for_url(&url);
                    ui.permission_bar.set_active_tab(None);
                    ui.back_btn.set_sensitive(false);
                    ui.forward_btn.set_sensitive(false);
                    sync_shield_button_for_uri(&ui, Some(&url));
                    return;
                }

                sync_omnibox_for_uri(&ui, &url);
                ui.bookmark_btn.sync_for_url(&url);
                ui.permission_bar.set_active_tab(Some(tab_id));
                sync_shield_button_for_uri(&ui, Some(&url));
                let webview = wake_tab_if_needed(tab_id, &entry, &url, &state, &ui);
                sync_nav_buttons(&webview, &ui);
            } else {
                sync_omnibox_for_uri(&ui, &url);
                ui.bookmark_btn.sync_for_url(&url);
                ui.permission_bar.set_active_tab(Some(tab_id));
                sync_shield_button_for_uri(&ui, Some(&url));
            }

            persist_session_if_normal(&state, &ui);
        });
    }

    {
        let state_weak = Rc::downgrade(state);
        ui.tab_view.connect_indicator_activated(move |_view, page| {
            let Some(state) = state_weak.upgrade() else {
                return;
            };
            let webview = {
                let st = state.borrow();
                st.page_to_tab
                    .get(page)
                    .and_then(|id| st.pages.get(id))
                    .and_then(|entry| entry.webview.borrow().clone())
            };
            if let Some(view) = webview {
                let next_muted = !view.is_muted();
                view.set_is_muted(next_muted);
                sync_tab_indicator_icon(page, false, next_muted, view.is_playing_audio());
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.tab_view.connect_close_page(move |view, page| {
            let Some((state, ui)) = weak.upgrade() else {
                view.close_page_finish(page, true);
                return gtk4::glib::Propagation::Stop;
            };
            let closed_tab = {
                let mut st = state.borrow_mut();
                if let Some(tab_id) = st.page_to_tab.remove(page) {
                    let entry = st.pages.remove(&tab_id);
                    let _ = st.workspace_manager.close_tab(tab_id);
                    Some((tab_id, entry))
                } else {
                    None
                }
            };

            if let Some((tab_id, entry)) = closed_tab {
                ui.permission_bar.deny_for_tab(tab_id);
                if let Some(entry) = entry {
                    if entry.is_recovery.replace(false) {
                        ui.session_coord.clear_recovery_pending();
                    }
                    if let Some(hook_id) = entry.recovery_hook_id.take() {
                        ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
                    }
                    let _old_view = entry.webview.borrow_mut().take();
                    *entry.session_state.borrow_mut() = None;
                    clear_box_children(&entry.container);
                }
            }

            view.close_page_finish(page, true);

            if view.n_pages() == 0 {
                let weak_idle = weak.clone();
                gtk4::glib::idle_add_local_once(move || {
                    if let Some((state_idle, ui_idle)) = weak_idle.upgrade()
                        && ui_idle.tab_view.n_pages() == 0
                    {
                        open_new_tab(&state_idle, &ui_idle, SPEED_DIAL_URL, false);
                    }
                });
            } else {
                persist_session_if_normal(&state, &ui);
            }

            gtk4::glib::Propagation::Stop
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.overview.connect_create_tab(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                open_new_tab(&state, &ui, SPEED_DIAL_URL, false)
            } else {
                adw::TabView::new().append(&gtk4::Box::new(gtk4::Orientation::Vertical, 0))
            }
        });
    }
}

fn wire_hibernation_timer(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> gtk4::glib::SourceId {
    let weak = WindowWeak::new(state, ui);

    gtk4::glib::timeout_add_seconds_local(HIBERNATION_SWEEP_INTERVAL_SECS, move || {
        let Some((state, ui)) = weak.upgrade() else {
            return gtk4::glib::ControlFlow::Break;
        };
        let timeout_secs = ui.config.borrow().hibernation_timeout_secs;
        if timeout_secs > 0 {
            hibernate_tabs_with_permission_bar(&state, &ui.permission_bar, timeout_secs);
        }
        gtk4::glib::ControlFlow::Continue
    })
}

#[allow(clippy::too_many_arguments)]
fn wire_window_lifecycle(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    normal_window_id: Option<u64>,
    downloads: DownloadsManager,
    hibernation_timer_id: gtk4::glib::SourceId,
    key_controller: gtk4::EventControllerKey,
    panel_open_callback: NavCallbackSlot,
    ac_nav_callback: NavCallbackSlot,
) {
    let timer_slot = Rc::new(RefCell::new(Some(hibernation_timer_id)));
    let key_controller_slot = Rc::new(RefCell::new(Some(key_controller)));
    // The window's destroy handler owns the sole strong references to `UiRefs` and
    // `BrowserState`; all widget/action/timer callbacks capture `WindowWeak` so closing
    // a window breaks every cycle deterministically.
    let lifetime_slot = Rc::new(RefCell::new(Some((Rc::clone(state), Rc::clone(ui)))));

    {
        let weak = WindowWeak::new(state, ui);
        let downloads_for_close = downloads.clone();
        window.connect_close_request(move |_| {
            downloads_for_close.cleanup_on_window_close();
            if let Some(ui) = weak.ui() {
                ui.permission_bar.deny_all();
                if let Some(win_id) = normal_window_id {
                    ui.session_coord.on_normal_window_closing(win_id);
                }
            }
            gtk4::glib::Propagation::Proceed
        });
    }

    {
        window.connect_destroy(move |win| {
            if let Some(source_id) = timer_slot.borrow_mut().take() {
                source_id.remove();
            }
            downloads.cleanup_on_window_close();
            *panel_open_callback.borrow_mut() = None;
            *ac_nav_callback.borrow_mut() = None;

            win.insert_action_group("tab", None::<&gtk4::gio::ActionGroup>);
            if let Some(controller) = key_controller_slot.borrow_mut().take() {
                win.remove_controller(&controller);
            }

            if let Some((state, ui)) = lifetime_slot.borrow_mut().take() {
                ui.permission_bar.deny_all();
                ui.private_paused_hosts.borrow_mut().clear();

                if let Some(win_id) = normal_window_id {
                    ui.session_coord.unregister_normal_window(win_id);
                }

                let drained: Vec<TabEntry> = {
                    let mut st = state.borrow_mut();
                    st.page_to_tab.clear();
                    st.pages.drain().map(|(_, entry)| entry).collect()
                };
                for entry in drained {
                    entry.is_recovery.set(false);
                    if let Some(hook_id) = entry.recovery_hook_id.take() {
                        ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
                    }
                    let _old_view = entry.webview.borrow_mut().take();
                    *entry.session_state.borrow_mut() = None;
                    clear_box_children(&entry.container);
                }
            }
        });
    }
}

fn can_hibernate_tab_entry(is_recovery: bool, is_crashed: bool) -> bool {
    !is_recovery && !is_crashed
}

fn hibernate_tabs(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs, timeout_secs: u64) -> usize {
    hibernate_tabs_with_permission_bar(state, &ui.permission_bar, timeout_secs)
}

fn hibernate_tabs_with_permission_bar(
    state: &Rc<RefCell<BrowserState>>,
    permission_bar: &PermissionBar,
    timeout_secs: u64,
) -> usize {
    let to_hibernate: Vec<(TabId, TabEntry, String)> = {
        let mut st = state.borrow_mut();
        let ids = st
            .workspace_manager
            .hibernate_idle_tabs(now_unix_secs(), timeout_secs);
        ids.into_iter()
            .filter_map(|id| {
                let entry = st.pages.get(&id)?.clone();
                if !can_hibernate_tab_entry(entry.is_recovery.get(), entry.is_crashed.get()) {
                    return None;
                }
                let title = st
                    .workspace_manager
                    .active_workspace()
                    .tabs
                    .iter()
                    .find(|t| t.id == id)
                    .map(|t| t.title.clone())
                    .unwrap_or_default();
                Some((id, entry, title))
            })
            .collect()
    };

    let count = to_hibernate.len();
    for (tab_id, entry, title) in to_hibernate {
        permission_bar.deny_for_tab(tab_id);
        hibernate_tab_entry(&entry, &title);
    }
    if count > 0 {
        tracing::info!(count, "hibernated idle background tabs");
    }
    count
}

fn hibernate_tab_entry(entry: &TabEntry, title: &str) {
    if let Some(old_view) = entry.webview.borrow_mut().take() {
        *entry.session_state.borrow_mut() = old_view.session_state();
    }
    clear_box_children(&entry.container);

    let placeholder = build_hibernated_placeholder(title);
    entry.container.append(&placeholder);
    entry.tab_page.set_loading(false);
    sync_tab_indicator_icon(&entry.tab_page, true, false, false);
}

fn sync_tab_indicator_icon(page: &adw::TabPage, hibernated: bool, muted: bool, audible: bool) {
    if hibernated {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "weather-clear-night-symbolic",
        )));
        page.set_indicator_tooltip("Tab sleeping to save memory");
    } else if muted {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "audio-volume-muted-symbolic",
        )));
        page.set_indicator_tooltip("Unmute tab");
    } else if audible {
        page.set_indicator_icon(Some(&gtk4::gio::ThemedIcon::new(
            "audio-volume-high-symbolic",
        )));
        page.set_indicator_tooltip("Mute tab");
    } else {
        page.set_indicator_icon(gtk4::gio::Icon::NONE);
        page.set_indicator_tooltip("");
    }
}

fn wake_tab_if_needed(
    tab_id: TabId,
    entry: &TabEntry,
    url: &str,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> webkit6::WebView {
    if let Some(existing) = entry.webview.borrow().clone() {
        return existing;
    }

    clear_box_children(&entry.container);
    entry.is_crashed.set(false);
    let webview = spawn_tab_webview(tab_id, &entry.tab_page, &entry.trusted_uri, state, ui);
    entry.container.append(&webview);
    *entry.webview.borrow_mut() = Some(webview.clone());
    sync_tab_indicator_icon(
        &entry.tab_page,
        false,
        webview.is_muted(),
        webview.is_playing_audio(),
    );

    let target = if url.trim().is_empty() {
        SPEED_DIAL_URL
    } else {
        url
    };

    if let Some(saved_state) = entry.session_state.borrow_mut().take() {
        webview.restore_session_state(&saved_state);
        if let Some(current_item) = webview
            .back_forward_list()
            .and_then(|list| list.current_item())
        {
            if let Some(uri) = current_item.uri() {
                *entry.trusted_uri.borrow_mut() = Some(uri.to_string());
            }
            webview.go_to_back_forward_list_item(&current_item);
            return webview;
        }
    }

    sync_webview_adblock_for_uri(ui, &webview, Some(target));
    load_trusted_uri(&webview, &entry.trusted_uri, target);
    webview
}

fn reload_or_recover_active_tab(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let Some(page) = ui.tab_view.selected_page() else {
        return;
    };
    let active_info = {
        let st = state.borrow();
        st.page_to_tab.get(&page).copied().and_then(|tab_id| {
            let entry = st.pages.get(&tab_id)?.clone();
            let url = st
                .workspace_manager
                .active_workspace()
                .tabs
                .iter()
                .find(|t| t.id == tab_id)
                .map(|t| t.url.clone())
                .unwrap_or_default();
            Some((tab_id, entry, url))
        })
    };

    let Some((tab_id, entry, url)) = active_info else {
        return;
    };
    if let Some(view) = entry.webview.borrow().clone() {
        if view.is_loading() {
            view.stop_loading();
        } else {
            view.reload();
        }
        return;
    }
    if entry.is_crashed.replace(false) {
        let wv = wake_tab_if_needed(tab_id, &entry, &url, state, ui);
        wv.grab_focus();
        sync_nav_buttons(&wv, ui);
    }
}

fn build_hibernated_placeholder(title: &str) -> gtk4::Box {
    let box_widget = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .vexpand(true)
        .hexpand(true)
        .build();
    box_widget.add_css_class("cavatina-hibernated-box");

    let icon = gtk4::Image::from_icon_name("weather-clear-night-symbolic");
    icon.set_pixel_size(32);

    let heading = gtk4::Label::new(Some("Tab sleeping to save memory"));
    heading.add_css_class("title-4");

    let subtitle_text = if title.trim().is_empty() {
        "Select this tab to reload it".to_owned()
    } else {
        title.to_owned()
    };
    let subtitle = gtk4::Label::new(Some(&subtitle_text));
    subtitle.add_css_class("dim-label");

    box_widget.append(&icon);
    box_widget.append(&heading);
    box_widget.append(&subtitle);
    box_widget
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

fn sync_shield_button_for_uri(ui: &UiRefs, uri: Option<&str>) {
    let global_on = ui.adblock.is_enabled();
    let host = uri.and_then(extract_adblock_host);
    let site_paused = host
        .as_deref()
        .is_some_and(|h| is_host_paused_for_window(ui, h));

    if global_on && !site_paused {
        ui.shield_btn.add_css_class("cavatina-shield-active");
        ui.shield_btn.set_icon_name("security-high-symbolic");
        ui.shield_btn
            .set_tooltip_text(Some("Ad & Tracker Blocker: On"));
    } else if !global_on {
        ui.shield_btn.remove_css_class("cavatina-shield-active");
        ui.shield_btn.set_icon_name("security-low-symbolic");
        ui.shield_btn
            .set_tooltip_text(Some("Ad & Tracker Blocker: Off"));
    } else {
        ui.shield_btn.remove_css_class("cavatina-shield-active");
        ui.shield_btn.set_icon_name("security-low-symbolic");
        let tip = match host {
            Some(h) => format!("Ad & Tracker Blocker: Paused on {h}"),
            None => "Ad & Tracker Blocker: Paused".to_owned(),
        };
        ui.shield_btn.set_tooltip_text(Some(&tip));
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

fn wire_shield_popover(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let popover = gtk4::Popover::new();
    popover.add_css_class("cavatina-app-menu");
    popover.set_width_request(260);

    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    container.set_margin_top(6);
    container.set_margin_bottom(6);
    container.set_margin_start(8);
    container.set_margin_end(8);
    popover.set_child(Some(&container));
    ui.shield_btn.set_popover(Some(&popover));

    let weak = WindowWeak::new(state, ui);
    popover.connect_show(move |pop| {
        let Some((state, ui)) = weak.upgrade() else {
            return;
        };
        clear_box_children(&container);

        let global_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
        let global_label = gtk4::Label::builder()
            .label("Ad & Tracker Blocker")
            .xalign(0.0)
            .hexpand(true)
            .build();
        global_label.add_css_class("heading");
        let global_switch = gtk4::Switch::builder()
            .active(ui.adblock.is_enabled())
            .valign(gtk4::Align::Center)
            .build();
        global_row.append(&global_label);
        global_row.append(&global_switch);
        container.append(&global_row);

        {
            let weak = weak.clone();
            let pop_weak = pop.downgrade();
            global_switch.connect_state_set(move |_, active| {
                if let Some((state, ui)) = weak.upgrade() {
                    ui.adblock.set_enabled(active);
                    let uri = active_tab_uri(&state, &ui);
                    sync_shield_button_for_uri(&ui, uri.as_deref());
                    if let Some(view) = active_webview(&state, &ui) {
                        view.reload();
                    }
                }
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                gtk4::glib::Propagation::Proceed
            });
        }

        let current_uri = active_tab_uri(&state, &ui);
        if ui.adblock.is_enabled()
            && let Some(host) = current_uri.as_deref().and_then(extract_adblock_host)
        {
            container.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

            let site_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 10);
            let site_label = gtk4::Label::builder()
                .label(format!("Pause on {host}"))
                .xalign(0.0)
                .hexpand(true)
                .ellipsize(gtk4::pango::EllipsizeMode::End)
                .max_width_chars(26)
                .build();
            let is_paused = is_host_paused_for_window(&ui, &host);
            let site_switch = gtk4::Switch::builder()
                .active(is_paused)
                .valign(gtk4::Align::Center)
                .build();
            site_row.append(&site_label);
            site_row.append(&site_switch);
            container.append(&site_row);

            let weak = weak.clone();
            let pop_weak = pop.downgrade();
            let host_owned = host;
            site_switch.connect_state_set(move |_, paused| {
                if let Some((state, ui)) = weak.upgrade() {
                    if ui.is_private {
                        let mut set = ui.private_paused_hosts.borrow_mut();
                        if paused {
                            set.insert(host_owned.clone());
                        } else {
                            set.remove(&host_owned);
                        }
                        drop(set);

                        let live_views: Vec<webkit6::WebView> = {
                            let st = state.borrow();
                            st.pages
                                .values()
                                .filter_map(|entry| entry.webview.borrow().clone())
                                .collect()
                        };
                        for view in live_views {
                            let uri = view.uri().map(|u| u.to_string());
                            sync_webview_adblock_for_uri(&ui, &view, uri.as_deref());
                        }
                        if let Some(view) = active_webview(&state, &ui) {
                            view.reload();
                        }
                    } else {
                        if let Err(err) = ui.storage.set_adblock_host_paused(&host_owned, paused) {
                            let safe_host = redact_host_for_log(&host_owned, false);
                            let safe_err = redact_error_for_log(&err.to_string(), false);
                            tracing::warn!(
                                err = %safe_err,
                                host = %safe_host,
                                "failed to persist per-site adblock setting"
                            );
                        }
                        ui.adblock.set_host_paused(&host_owned, paused);
                        if let Some(view) = active_webview(&state, &ui) {
                            view.reload();
                        }
                    }
                    let uri = active_tab_uri(&state, &ui);
                    sync_shield_button_for_uri(&ui, uri.as_deref());
                }
                if let Some(p) = pop_weak.upgrade() {
                    p.popdown();
                }
                gtk4::glib::Propagation::Proceed
            });
        }
    });
}

fn wire_nav_controls(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    tab_button: &adw::TabButton,
    new_tab_btn: &gtk4::Button,
) {
    {
        let weak = WindowWeak::new(state, ui);
        ui.back_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade()
                && let Some(view) = active_webview(&state, &ui)
            {
                view.go_back();
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.forward_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade()
                && let Some(view) = active_webview(&state, &ui)
            {
                view.go_forward();
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.reload_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                reload_or_recover_active_tab(&state, &ui);
            }
        });
    }

    {
        let overview_weak = ui.overview.downgrade();
        tab_button.connect_clicked(move |_| {
            if let Some(overview) = overview_weak.upgrade() {
                overview.set_open(true);
            }
        });
    }

    {
        let weak = WindowWeak::new(state, ui);
        new_tab_btn.connect_clicked(move |_| {
            if let Some((state, ui)) = weak.upgrade() {
                open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
            }
        });
    }

    {
        let omnibox_weak = ui.omnibox.downgrade();
        let focus_ctrl = gtk4::EventControllerFocus::new();
        focus_ctrl.connect_enter(move |_| {
            let omnibox_weak = omnibox_weak.clone();
            // Select all text on initial click-to-focus (like Safari/Chrome/Firefox)
            // without overriding drag-selections or subsequent clicks inside the URL.
            gtk4::glib::idle_add_local_once(move || {
                if let Some(entry) = omnibox_weak.upgrade()
                    && entry.has_focus()
                    && entry.selection_bounds().is_none()
                    && !entry.text().is_empty()
                {
                    entry.select_region(0, -1);
                }
            });
        });
        ui.omnibox.add_controller(focus_ctrl);
    }

    {
        let weak = WindowWeak::new(state, ui);
        ui.omnibox.connect_activate(move |entry| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let target = if let Some(selected) = ui.omnibox_ac.selected_url() {
                ui.omnibox_ac.dismiss();
                selected
            } else {
                ui.omnibox_ac.dismiss();
                let raw = entry.text();
                let cfg = ui.config.borrow();
                OmniboxInput::resolve(raw.as_str(), &cfg)
                    .target_url()
                    .to_owned()
            };
            navigate_active_tab(&state, &ui, &target);
        });
    }
}

fn build_menu_item(
    label: &str,
    shortcut: Option<&str>,
    popover: &gtk4::Popover,
    on_click: impl Fn() + 'static,
) -> gtk4::Button {
    let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 16);
    let title = gtk4::Label::new(Some(label));
    title.set_xalign(0.0);
    title.set_hexpand(true);
    row.append(&title);

    if let Some(hint) = shortcut {
        let accel = gtk4::Label::new(Some(hint));
        accel.add_css_class("dim-label");
        accel.add_css_class("caption");
        row.append(&accel);
    }

    let btn = gtk4::Button::new();
    btn.add_css_class("flat");
    btn.add_css_class("cavatina-menu-row");
    btn.set_child(Some(&row));

    let pop_weak = popover.downgrade();
    btn.connect_clicked(move |_| {
        if let Some(pop) = pop_weak.upgrade() {
            pop.popdown();
        }
        on_click();
    });
    btn
}

fn wire_app_menu(
    menu_btn: &gtk4::MenuButton,
    downloads: &DownloadsManager,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) {
    let popover = gtk4::Popover::new();
    popover.add_css_class("cavatina-app-menu");
    popover.set_width_request(240);

    let list = gtk4::Box::new(gtk4::Orientation::Vertical, 2);
    let weak = WindowWeak::new(state, ui);

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Tab",
            Some("Ctrl+T"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    open_new_tab(&state, &ui, SPEED_DIAL_URL, true);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Window",
            Some("Ctrl+N"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_new_normal_window(&ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "New Private Window",
            Some("Ctrl+Shift+N"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_private_window(&ui);
                }
            },
        ));
    }
    if !ui.is_private {
        let weak_reopen = weak.clone();
        let reopen_btn = build_menu_item("Reopen Last Session", None, &popover, move || {
            if let Some((state, ui)) = weak_reopen.upgrade() {
                reopen_last_session(&state, &ui);
            }
        });
        reopen_btn.set_tooltip_text(Some(
            "Reopen all windows and tabs from the previous session",
        ));
        list.append(&reopen_btn);

        let reopen_btn_weak = reopen_btn.downgrade();
        let session_coord = Rc::clone(&ui.session_coord);
        popover.connect_show(move |_| {
            if let Some(btn) = reopen_btn_weak.upgrade() {
                let has_last = session_coord.load_restorable_last_session().is_some();
                btn.set_sensitive(has_last);
            }
        });
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Quick Switcher…",
            Some("Ctrl+K"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    open_quick_switcher(&state, &ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Side Panel",
            Some("F4"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    toggle_side_panel(&ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Find in Page…",
            Some("Ctrl+F"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    ui.find_bar.open();
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Print…",
            Some("Ctrl+P"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade() {
                    print_active_tab(&state, &ui);
                }
            },
        ));
    }
    {
        let downloads_btn_weak = downloads.button().downgrade();
        list.append(&build_menu_item("Downloads", None, &popover, move || {
            if let Some(btn) = downloads_btn_weak.upgrade() {
                btn.set_visible(true);
                btn.popup();
            }
        }));
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Preferences…",
            Some("Ctrl+,"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    open_preferences_dialog(&ui);
                }
            },
        ));
    }
    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Developer Tools",
            Some("F12"),
            &popover,
            move || {
                if let Some((state, ui)) = weak.upgrade()
                    && let Some(view) = active_webview(&state, &ui)
                    && let Some(inspector) = view.inspector()
                {
                    inspector.show();
                }
            },
        ));
    }

    list.append(&gtk4::Separator::new(gtk4::Orientation::Horizontal));

    {
        let weak = weak.clone();
        list.append(&build_menu_item(
            "Quit Cavatina",
            Some("Ctrl+Q"),
            &popover,
            move || {
                if let Some(ui) = weak.ui() {
                    ui.session_coord.quit_application(&ui.app);
                }
            },
        ));
    }

    popover.set_child(Some(&list));
    menu_btn.set_popover(Some(&popover));
}

fn navigate_active_tab(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>, target: &str) {
    if let Some(page) = ui.tab_view.selected_page() {
        let active_pair = {
            let mut st = state.borrow_mut();
            st.page_to_tab.get(&page).copied().and_then(|tab_id| {
                let title = display_title_for_uri(target, "");
                let _ = st.workspace_manager.update_tab(
                    tab_id,
                    Some(target.to_owned()),
                    Some(title.clone()),
                );
                st.pages
                    .get(&tab_id)
                    .cloned()
                    .map(|handles| (tab_id, handles, title))
            })
        };

        if let Some((tab_id, handles, title)) = active_pair {
            if !ui.is_private {
                ui.session_coord.resume_session_persistence();
            }
            if handles.is_recovery.replace(false) {
                ui.session_coord.clear_recovery_pending();
            }
            if let Some(hook_id) = handles.recovery_hook_id.take() {
                ui.session_coord.unregister_recovery_dismiss_hook(hook_id);
            }
            handles.is_crashed.set(false);
            handles.tab_page.set_title(&title);
            sync_omnibox_for_uri(ui, target);
            ui.bookmark_btn.sync_for_url(target);
            sync_shield_button_for_uri(ui, Some(target));
            *handles.session_state.borrow_mut() = None;
            let webview = wake_tab_if_needed(tab_id, &handles, target, state, ui);
            sync_webview_adblock_for_uri(ui, &webview, Some(target));
            load_trusted_uri(&webview, &handles.trusted_uri, target);
            webview.grab_focus();
            persist_session_if_normal(state, ui);
            return;
        }
    }

    open_new_tab(state, ui, target, false);
}

fn open_preferences_dialog(ui: &UiRefs) {
    let Some(win) = ui.window.upgrade() else {
        return;
    };
    let session_coord = Rc::clone(&ui.session_coord);
    show_preferences_dialog(
        &win,
        Rc::clone(&ui.config),
        ui.is_private,
        ui.network_session.clone(),
        Rc::new(move || session_coord.clear_browsing_history()),
    );
}

fn open_new_normal_window(ui: &UiRefs) {
    ui.session_coord.clear_recovery_pending();
    ui.session_coord.resume_session_persistence();
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Normal,
        WindowStartup::Fresh,
    );
    win.present();
}

fn open_private_window(ui: &UiRefs) {
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Private,
        WindowStartup::Fresh,
    );
    win.present();
}

fn open_private_window_at(ui: &UiRefs, url: &str) {
    if !is_allowed_external_open_uri(url) {
        return;
    }
    let (win, _) = build_window_with_startup(
        &ui.app,
        Rc::clone(&ui.config),
        Rc::clone(&ui.storage),
        Rc::clone(&ui.session_coord),
        WindowMode::Private,
        WindowStartup::InitialUrls(vec![url.to_owned()]),
    );
    win.present();
}

fn print_active_tab(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    if let Some(view) = active_webview(state, ui) {
        let win = ui.window.upgrade();
        let op = webkit6::PrintOperation::new(&view);
        let _ = op.run_dialog(win.as_ref());
    }
}

fn copyable_page_url(uri: &str) -> Option<&str> {
    let trimmed = uri.trim();
    if is_allowed_external_open_uri(trimmed) {
        Some(trimmed)
    } else {
        None
    }
}

fn copy_active_url(state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    let Some(uri) = active_tab_uri(state, ui) else {
        return;
    };
    let Some(clean) = copyable_page_url(&uri) else {
        return;
    };
    let Some(win) = ui.window.upgrade() else {
        return;
    };
    win.clipboard().set_text(clean);
    let toast = adw::Toast::builder().title("URL copied").timeout(2).build();
    ui.toast_overlay.add_toast(toast);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TabSwitchTarget {
    Index(usize),
    Last,
    Next,
    Previous,
}

fn resolve_tab_switch_index(
    current: usize,
    total: usize,
    target: TabSwitchTarget,
) -> Option<usize> {
    if total == 0 {
        return None;
    }
    match target {
        TabSwitchTarget::Index(idx) => (idx < total).then_some(idx),
        TabSwitchTarget::Last => Some(total - 1),
        TabSwitchTarget::Next => Some((current + 1) % total),
        TabSwitchTarget::Previous => Some((current + total - 1) % total),
    }
}

fn switch_tab_by_target(ui: &UiRefs, target: TabSwitchTarget) {
    let Ok(total) = usize::try_from(ui.tab_view.n_pages()) else {
        return;
    };
    let current = ui
        .tab_view
        .selected_page()
        .and_then(|page| usize::try_from(ui.tab_view.page_position(&page)).ok())
        .unwrap_or(0);
    if let Some(dest) = resolve_tab_switch_index(current, total, target)
        && let Ok(pos) = i32::try_from(dest)
    {
        let page = ui.tab_view.nth_page(pos);
        ui.tab_view.set_selected_page(&page);
    }
}

fn open_quick_switcher(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
    let open_tabs: Vec<OpenTabSnapshot> = {
        let st = state.borrow();
        st.workspace_manager
            .active_workspace()
            .tabs
            .iter()
            .map(|tab| OpenTabSnapshot {
                id: tab.id,
                title: tab.title.clone(),
                url: tab.url.clone(),
                hibernated: tab.hibernated
                    || st
                        .pages
                        .get(&tab.id)
                        .is_some_and(|e| e.webview.borrow().is_none()),
            })
            .collect()
    };

    let weak = WindowWeak::new(state, ui);

    let Some(win) = ui.window.upgrade() else {
        return;
    };
    show_quick_switcher(
        &win,
        open_tabs,
        &ui.storage,
        ui.is_private,
        Rc::new(move |action| {
            let Some((state_for_action, ui_for_action)) = weak.upgrade() else {
                return;
            };
            match action {
                QuickAction::FocusTab(tab_id) => {
                    let target_page = {
                        let st = state_for_action.borrow();
                        st.pages.get(&tab_id).map(|entry| entry.tab_page.clone())
                    };
                    if let Some(page) = target_page {
                        ui_for_action.tab_view.set_selected_page(&page);
                    }
                }
                QuickAction::Navigate(url) => {
                    if is_allowed_web_navigation_uri(&url) {
                        navigate_active_tab(&state_for_action, &ui_for_action, &url);
                    }
                }
                QuickAction::NewWindow => {
                    open_new_normal_window(&ui_for_action);
                }
                QuickAction::NewPrivateWindow => {
                    open_private_window(&ui_for_action);
                }
                QuickAction::ReopenLastSession => {
                    reopen_last_session(&state_for_action, &ui_for_action);
                }
                QuickAction::ToggleAdblock => {
                    let _ = ui_for_action.adblock.toggle();
                    let uri = active_tab_uri(&state_for_action, &ui_for_action);
                    sync_shield_button_for_uri(&ui_for_action, uri.as_deref());
                }
                QuickAction::RefreshFilters => {
                    ui_for_action.adblock.refresh_remote_lists();
                }
                QuickAction::HibernateBackgroundTabs => {
                    hibernate_tabs(&state_for_action, &ui_for_action, 0);
                }
                QuickAction::PrintPage => {
                    print_active_tab(&state_for_action, &ui_for_action);
                }
                QuickAction::CopyCurrentUrl => {
                    copy_active_url(&state_for_action, &ui_for_action);
                }
                QuickAction::OpenDevTools => {
                    if let Some(view) = active_webview(&state_for_action, &ui_for_action)
                        && let Some(inspector) = view.inspector()
                    {
                        inspector.show();
                    }
                }
                QuickAction::ToggleTabOverview => {
                    ui_for_action
                        .overview
                        .set_open(!ui_for_action.overview.is_open());
                }
            }
        }),
    );
}

fn wire_shortcuts(
    window: &adw::ApplicationWindow,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> gtk4::EventControllerKey {
    let controller = gtk4::EventControllerKey::new();
    controller.set_propagation_phase(gtk4::PropagationPhase::Capture);

    let weak = WindowWeak::new(state, ui);
    controller.connect_key_pressed(move |_, key, _keycode, modifiers| {
        let Some((state, ui)) = weak.upgrade() else {
            return gtk4::glib::Propagation::Proceed;
        };
        let relevant = modifiers
            & (gtk4::gdk::ModifierType::CONTROL_MASK
                | gtk4::gdk::ModifierType::SHIFT_MASK
                | gtk4::gdk::ModifierType::ALT_MASK);

        let ctrl_only = relevant == gtk4::gdk::ModifierType::CONTROL_MASK;
        let ctrl_shift = relevant
            == (gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::SHIFT_MASK);
        let alt_only = relevant == gtk4::gdk::ModifierType::ALT_MASK;

        if ctrl_shift && matches!(key, gtk4::gdk::Key::n | gtk4::gdk::Key::N) {
            open_private_window(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::n | gtk4::gdk::Key::N) {
            open_new_normal_window(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::q | gtk4::gdk::Key::Q) {
            ui.session_coord.quit_application(&ui.app);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::p | gtk4::gdk::Key::P) {
            print_active_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::c | gtk4::gdk::Key::C) {
            copy_active_url(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only
            && matches!(
                key,
                gtk4::gdk::Key::Tab | gtk4::gdk::Key::KP_Tab | gtk4::gdk::Key::Page_Down
            )
        {
            switch_tab_by_target(&ui, TabSwitchTarget::Next);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_shift
            && matches!(
                key,
                gtk4::gdk::Key::Tab | gtk4::gdk::Key::ISO_Left_Tab | gtk4::gdk::Key::KP_Tab
            ))
            || (ctrl_only && key == gtk4::gdk::Key::Page_Up)
        {
            switch_tab_by_target(&ui, TabSwitchTarget::Previous);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only {
            let tab_target = match key {
                gtk4::gdk::Key::_1 | gtk4::gdk::Key::KP_1 => Some(TabSwitchTarget::Index(0)),
                gtk4::gdk::Key::_2 | gtk4::gdk::Key::KP_2 => Some(TabSwitchTarget::Index(1)),
                gtk4::gdk::Key::_3 | gtk4::gdk::Key::KP_3 => Some(TabSwitchTarget::Index(2)),
                gtk4::gdk::Key::_4 | gtk4::gdk::Key::KP_4 => Some(TabSwitchTarget::Index(3)),
                gtk4::gdk::Key::_5 | gtk4::gdk::Key::KP_5 => Some(TabSwitchTarget::Index(4)),
                gtk4::gdk::Key::_6 | gtk4::gdk::Key::KP_6 => Some(TabSwitchTarget::Index(5)),
                gtk4::gdk::Key::_7 | gtk4::gdk::Key::KP_7 => Some(TabSwitchTarget::Index(6)),
                gtk4::gdk::Key::_8 | gtk4::gdk::Key::KP_8 => Some(TabSwitchTarget::Index(7)),
                gtk4::gdk::Key::_9 | gtk4::gdk::Key::KP_9 => Some(TabSwitchTarget::Last),
                _ => None,
            };
            if let Some(target) = tab_target {
                switch_tab_by_target(&ui, target);
                return gtk4::glib::Propagation::Stop;
            }
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::t | gtk4::gdk::Key::T) {
            reopen_last_closed_tab(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_shift && matches!(key, gtk4::gdk::Key::o | gtk4::gdk::Key::O) {
            ui.overview.set_open(!ui.overview.is_open());
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && key == gtk4::gdk::Key::comma {
            open_preferences_dialog(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if relevant.is_empty() && key == gtk4::gdk::Key::F4 {
            toggle_side_panel(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_only || ctrl_shift)
            && matches!(
                key,
                gtk4::gdk::Key::plus | gtk4::gdk::Key::equal | gtk4::gdk::Key::KP_Add
            )
        {
            adjust_active_zoom(&state, &ui, None, ZOOM_STEP);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::minus | gtk4::gdk::Key::KP_Subtract) {
            adjust_active_zoom(&state, &ui, None, -ZOOM_STEP);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::_0 | gtk4::gdk::Key::KP_0) {
            adjust_active_zoom(&state, &ui, Some(1.0), 0.0);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::k | gtk4::gdk::Key::K) {
            open_quick_switcher(&state, &ui);
            return gtk4::glib::Propagation::Stop;
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::d | gtk4::gdk::Key::D) {
            ui.bookmark_btn.toggle_or_open();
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

        if relevant.is_empty() && key == gtk4::gdk::Key::Escape {
            if ui.find_bar.is_open() {
                ui.find_bar.close();
                return gtk4::glib::Propagation::Stop;
            }
            if ui.split_view.shows_sidebar() {
                ui.split_view.set_show_sidebar(false);
                return gtk4::glib::Propagation::Stop;
            }
        }

        if ctrl_only && matches!(key, gtk4::gdk::Key::l | gtk4::gdk::Key::L) {
            focus_omnibox(&ui);
            return gtk4::glib::Propagation::Stop;
        }

        if (ctrl_only && matches!(key, gtk4::gdk::Key::r | gtk4::gdk::Key::R))
            || (relevant.is_empty() && key == gtk4::gdk::Key::F5)
        {
            reload_or_recover_active_tab(&state, &ui);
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

    window.add_controller(controller.clone());
    controller
}

fn open_new_tab(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    url: &str,
    focus_bar: bool,
) -> adw::TabPage {
    if !ui.is_private {
        ui.session_coord.clear_recovery_pending();
        ui.session_coord.resume_session_persistence();
    }
    let initial_title = display_title_for_uri(url, "");
    let tab_id = {
        let mut st = state.borrow_mut();
        st.workspace_manager
            .open_tab(url, &initial_title, now_unix_secs())
    };

    let page = attach_tab_page(
        state,
        ui,
        tab_id,
        url,
        &initial_title,
        focus_bar,
        false,
        true,
    );
    persist_session_if_normal(state, ui);
    page
}

fn reopen_last_closed_tab(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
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

    attach_tab_page(state, ui, tab_id, &url, &title, false, false, true);
    persist_session_if_normal(state, ui);
}

#[allow(clippy::too_many_arguments)]
fn attach_tab_page(
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
    tab_id: TabId,
    url: &str,
    initial_title: &str,
    focus_bar: bool,
    start_hibernated: bool,
    select_tab: bool,
) -> adw::TabPage {
    let container = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
    container.set_vexpand(true);
    container.set_hexpand(true);

    let trusted_uri: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    let tab_page = ui.tab_view.append(&container);
    tab_page.set_title(initial_title);

    let webview_slot: Rc<RefCell<Option<webkit6::WebView>>> = Rc::new(RefCell::new(None));
    let entry = TabEntry {
        tab_page: tab_page.clone(),
        container: container.clone(),
        webview: Rc::clone(&webview_slot),
        session_state: Rc::new(RefCell::new(None)),
        trusted_uri: Rc::clone(&trusted_uri),
        is_recovery: Rc::new(Cell::new(false)),
        recovery_hook_id: Rc::new(Cell::new(None)),
        is_crashed: Rc::new(Cell::new(false)),
    };

    {
        let mut st = state.borrow_mut();
        st.pages.insert(tab_id, entry.clone());
        st.page_to_tab.insert(tab_page.clone(), tab_id);
    }

    if start_hibernated {
        hibernate_tab_entry(&entry, initial_title);
    } else {
        let webview = spawn_tab_webview(tab_id, &tab_page, &trusted_uri, state, ui);
        container.append(&webview);
        *webview_slot.borrow_mut() = Some(webview.clone());
        sync_webview_adblock_for_uri(ui, &webview, Some(url));
        load_trusted_uri(&webview, &trusted_uri, url);

        if select_tab {
            ui.tab_view.set_selected_page(&tab_page);
            sync_omnibox_for_uri(ui, url);
            ui.bookmark_btn.sync_for_url(url);
            sync_shield_button_for_uri(ui, Some(url));
            sync_nav_buttons(&webview, ui);
        }
    }

    if focus_bar {
        focus_omnibox(ui);
    }

    tab_page
}

fn spawn_tab_webview(
    tab_id: TabId,
    tab_page: &adw::TabPage,
    trusted_uri: &Rc<RefCell<Option<String>>>,
    state: &Rc<RefCell<BrowserState>>,
    ui: &Rc<UiRefs>,
) -> webkit6::WebView {
    let webview = crate::webauthn::create_webauthn_webview(
        &ui.window,
        &ui.adblock,
        ui.network_session.as_ref(),
        ui.is_private,
    );
    webview.set_vexpand(true);
    webview.set_hexpand(true);

    if let Some(settings) = webkit6::prelude::WebViewExt::settings(&webview) {
        configure_webview_settings(&settings);
    }

    connect_webview_signals(tab_id, tab_page, &webview, trusted_uri, state, ui);
    webview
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
        webview.connect_permission_request(move |view, request| {
            let Some(ui) = weak.ui() else {
                request.deny();
                return true;
            };
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            ui.permission_bar.handle_request(tab_id, &uri, request)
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

    {
        let committed_document = Rc::clone(&committed_document);
        let weak = weak.clone();
        webview.connect_load_changed(move |view, event| {
            let Some(ui) = weak.ui() else {
                return;
            };
            if event == webkit6::LoadEvent::Started {
                let uri = view.uri().map(|u| u.to_string());
                sync_webview_adblock_for_uri(&ui, view, uri.as_deref());
            } else if event == webkit6::LoadEvent::Committed {
                committed_document.set(true);
                if should_apply_saved_site_zoom(ui.is_private)
                    && let Some(uri) = view.uri()
                {
                    apply_saved_site_zoom(view, &ui.storage, uri.as_str());
                }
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
            let is_history_internal = nav_action.navigation_type()
                == webkit6::NavigationType::BackForward
                && uri.starts_with("cavatina://");

            if is_trusted || is_history_internal || is_allowed_web_navigation_uri(&uri) {
                return false;
            }

            let safe_uri = redact_uri_for_log(&uri, is_private);
            tracing::warn!(uri = %safe_uri, "blocked untrusted navigation scheme");
            decision.ignore();
            true
        });
    }

    let last_origin: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));

    {
        let weak = weak.clone();
        let tab_page_weak = tab_page.downgrade();
        let last_origin = Rc::clone(&last_origin);
        webview.connect_uri_notify(move |view| {
            let Some((state, ui)) = weak.upgrade() else {
                return;
            };
            let Some(tab_page) = tab_page_weak.upgrade() else {
                return;
            };
            let uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            let raw_title = view.title().map(|t| t.to_string()).unwrap_or_default();
            let title = display_title_for_uri(&uri, &raw_title);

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

/// Runs repeated Normal and Private window create/present/close/destroy cycles on the
/// caller's OS main thread and verifies deterministic finalization with bounded RSS.
///
/// Requires `XDG_DATA_HOME`, `XDG_CONFIG_HOME`, and `XDG_CACHE_HOME` to be explicitly set
/// so the user's real Cavatina profile is never touched.
pub fn run_gtk_window_lifecycle_check() -> Result<(), Box<dyn std::error::Error>> {
    for var in ["XDG_DATA_HOME", "XDG_CONFIG_HOME", "XDG_CACHE_HOME"] {
        if std::env::var_os(var).is_none_or(|v| v.is_empty()) {
            return Err(format!(
                    "{var} must be set to an isolated temporary directory before running lifecycle check"
                )
                .into());
        }
    }

    fn read_vm_rss_kib() -> Option<u64> {
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                return rest.split_whitespace().next()?.parse::<u64>().ok();
            }
        }
        None
    }

    fn drain_main_context(rounds: usize) {
        let ctx = gtk4::glib::MainContext::default();
        for _ in 0..rounds {
            while ctx.pending() {
                ctx.iteration(false);
            }
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        while ctx.pending() {
            ctx.iteration(false);
        }
    }

    let app = adw::Application::builder()
        .application_id("dev.titanmaru.Cavatina.LifecycleTest")
        .flags(gtk4::gio::ApplicationFlags::NON_UNIQUE)
        .build();

    let test_result: Rc<RefCell<Option<Result<(), String>>>> = Rc::new(RefCell::new(None));
    let result_slot = Rc::clone(&test_result);
    app.connect_activate(move |app| {
            let outcome: Result<(), String> = (|| {
                let config = Rc::new(RefCell::new(Config {
                    adblock_enabled: false,
                    adblock_list_urls: Vec::new(),
                    ..Config::default()
                }));
                let storage = Rc::new(Storage::open_in_memory().map_err(|e| e.to_string())?);
                let coord = Rc::new(SessionCoordinator::new(Rc::clone(&storage)));

                // Warm up WebKit/GTK one-time caches with one Normal + one Private cycle.
                for mode in [WindowMode::Normal, WindowMode::Private] {
                    let (win, opener) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        mode,
                        WindowStartup::Fresh,
                    );
                    win.present();
                    drain_main_context(4);
                    win.close();
                    win.destroy();
                    drop(opener);
                    drop(win);
                    drain_main_context(6);
                }

                let rss_baseline = read_vm_rss_kib().unwrap_or(0);
                let mut leaked_normal = 0usize;
                let mut leaked_private = 0usize;

                for i in 0..10 {
                    let (win_n, opener_n) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        WindowMode::Normal,
                        WindowStartup::Fresh,
                    );
                    let destroyed_n = Rc::new(Cell::new(false));
                    {
                        let destroyed_n = Rc::clone(&destroyed_n);
                        win_n.connect_destroy(move |_| destroyed_n.set(true));
                    }
                    let weak_n = win_n.downgrade();
                    win_n.present();
                    drain_main_context(3);
                    win_n.close();
                    win_n.destroy();
                    drop(opener_n);
                    drop(win_n);
                    drain_main_context(6);
                    if !destroyed_n.get() {
                        return Err(format!("normal cycle {i} did not emit destroy"));
                    }
                    if weak_n.upgrade().is_some() {
                        leaked_normal += 1;
                    }

                    let (win_p, opener_p) = build_window_with_startup(
                        app,
                        Rc::clone(&config),
                        Rc::clone(&storage),
                        Rc::clone(&coord),
                        WindowMode::Private,
                        WindowStartup::Fresh,
                    );
                    let destroyed_p = Rc::new(Cell::new(false));
                    {
                        let destroyed_p = Rc::clone(&destroyed_p);
                        win_p.connect_destroy(move |_| destroyed_p.set(true));
                    }
                    let weak_p = win_p.downgrade();
                    win_p.present();
                    drain_main_context(3);
                    win_p.close();
                    win_p.destroy();
                    drop(opener_p);
                    drop(win_p);
                    drain_main_context(6);
                    if !destroyed_p.get() {
                        return Err(format!("private cycle {i} did not emit destroy"));
                    }
                    if weak_p.upgrade().is_some() {
                        leaked_private += 1;
                    }
                }

                let rss_after = read_vm_rss_kib().unwrap_or(0);
                eprintln!(
                    "LIFECYCLE_MEASURE: cycles=10x(normal+private) baseline_rss_kib={rss_baseline} after_rss_kib={rss_after} delta_kib={} leaked_normal={leaked_normal} leaked_private={leaked_private}",
                    rss_after.saturating_sub(rss_baseline)
                );

                if leaked_normal != 0 {
                    return Err(format!("leaked {leaked_normal} closed Normal windows"));
                }
                if leaked_private != 0 {
                    return Err(format!("leaked {leaked_private} closed Private windows"));
                }
                if coord.has_live_normal_window() {
                    return Err("SessionCoordinator still reported a live normal window".into());
                }
                if coord.normal_downloads().live_registered_count() != 0 {
                    return Err("NormalDownloadRouter still had registered windows".into());
                }
                Ok(())
            })();
            *result_slot.borrow_mut() = Some(outcome);
            app.quit();
        });

    let _ = app.run_with_args::<&str>(&[]);
    match test_result.borrow_mut().take() {
        Some(Ok(())) => Ok(()),
        Some(Err(msg)) => Err(msg.into()),
        None => Err("GTK lifecycle check activate handler did not run".into()),
    }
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
    fn external_open_uri_accepts_only_http_and_https() {
        assert!(is_allowed_external_open_uri("https://github.com/titanmaru"));
        assert!(is_allowed_external_open_uri("http://localhost:3000/docs"));
        assert!(!is_allowed_external_open_uri("file:///etc/passwd"));
        assert!(!is_allowed_external_open_uri("javascript:alert(1)"));
        assert!(!is_allowed_external_open_uri("cavatina://speeddial"));
        assert!(!is_allowed_external_open_uri(""));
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
    fn can_replace_single_blank_tab_allows_recovery_or_unpinned_speed_dial_only() {
        assert!(can_replace_single_blank_tab(
            1,
            true,
            "cavatina://speeddial",
            false
        ));
        assert!(can_replace_single_blank_tab(
            1,
            false,
            "cavatina://speeddial",
            false
        ));
        assert!(can_replace_single_blank_tab(
            1,
            false,
            "cavatina://speeddial/",
            false
        ));

        assert!(!can_replace_single_blank_tab(
            1,
            false,
            "cavatina://speeddial",
            true
        ));
        assert!(!can_replace_single_blank_tab(
            1,
            false,
            "https://github.com",
            false
        ));
        assert!(!can_replace_single_blank_tab(
            2,
            true,
            "cavatina://speeddial",
            false
        ));
    }

    #[test]
    fn session_coordinator_startup_and_last_session_lifecycle()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Rc::new(Storage::open_in_memory()?);
        let snap = serde_json::json!({
            "version": 2,
            "windows": [
                {
                    "tabs": [
                        { "url": "https://github.com", "title": "GitHub", "pinned": false }
                    ],
                    "active_index": 0,
                    "width": 1280,
                    "height": 820
                },
                {
                    "tabs": [
                        { "url": "https://docs.rs", "title": "Docs.rs", "pinned": true }
                    ],
                    "active_index": 0,
                    "width": 1100,
                    "height": 760
                }
            ],
            "active_window_index": 1
        })
        .to_string();

        // Simulate previous run saving 2 windows and crashing (no clean exit recorded).
        storage.save_session(&snap, 100)?;
        storage.set_clean_exit(false)?;

        let coord = SessionCoordinator::new(Rc::clone(&storage));
        coord.initialize_on_startup();

        let startup = coord
            .take_startup_state()
            .ok_or("missing startup session state")?;
        assert!(startup.crashed);
        assert!(startup.last_session_json.is_some());

        let loaded = coord
            .load_restorable_last_session()
            .ok_or("missing restorable last session")?;
        assert_eq!(loaded.windows.len(), 2);
        assert_eq!(loaded.total_tabs(), 2);
        assert_eq!(loaded.active_window_index, 1);
        assert!(should_show_recovery_page(startup.crashed, &loaded));

        // Clean shutdown marks clean_exit = true for the next launch.
        coord.mark_clean_shutdown();
        assert!(storage.was_clean_exit()?);
        Ok(())
    }

    #[test]
    fn workspace_without_recovery_tabs_excludes_placeholder_and_fixes_active_tab() {
        let mut mgr = WorkspaceManager::new();
        let rec_id = mgr.open_tab(SPEED_DIAL_URL, "Restore Session", 10);
        let real_id = mgr.open_tab("https://github.com", "GitHub", 20);
        let _ = mgr.activate_tab(rec_id, 30);

        let mut recovery_ids = HashSet::new();
        recovery_ids.insert(rec_id);

        let filtered = workspace_without_recovery_tabs(mgr.active_workspace(), &recovery_ids);
        assert_eq!(filtered.tabs.len(), 1);
        assert_eq!(filtered.tabs[0].id, real_id);
        assert_eq!(filtered.active_tab, Some(real_id));
    }

    #[test]
    fn resolve_tab_switch_index_handles_digits_last_and_wrapping() {
        assert_eq!(resolve_tab_switch_index(0, 0, TabSwitchTarget::Next), None);
        assert_eq!(
            resolve_tab_switch_index(0, 5, TabSwitchTarget::Index(2)),
            Some(2)
        );
        assert_eq!(
            resolve_tab_switch_index(0, 2, TabSwitchTarget::Index(4)),
            None
        );
        assert_eq!(
            resolve_tab_switch_index(1, 5, TabSwitchTarget::Last),
            Some(4)
        );
        assert_eq!(
            resolve_tab_switch_index(4, 5, TabSwitchTarget::Next),
            Some(0)
        );
        assert_eq!(
            resolve_tab_switch_index(0, 5, TabSwitchTarget::Previous),
            Some(4)
        );
    }

    #[test]
    fn copyable_page_url_accepts_http_and_https_only() {
        assert_eq!(
            copyable_page_url("https://github.com/titanmaru"),
            Some("https://github.com/titanmaru")
        );
        assert_eq!(
            copyable_page_url("http://localhost:8080/app"),
            Some("http://localhost:8080/app")
        );
        assert_eq!(copyable_page_url("cavatina://speeddial"), None);
        assert_eq!(copyable_page_url("about:blank"), None);
        assert_eq!(copyable_page_url(""), None);
    }

    #[test]
    fn can_hibernate_tab_entry_skips_recovery_and_crashed_tabs() {
        assert!(can_hibernate_tab_entry(false, false));
        assert!(!can_hibernate_tab_entry(true, false));
        assert!(!can_hibernate_tab_entry(false, true));
        assert!(!can_hibernate_tab_entry(true, true));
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
    fn private_window_never_reads_saved_site_zoom() {
        assert!(should_apply_saved_site_zoom(false));
        assert!(!should_apply_saved_site_zoom(true));
    }

    #[test]
    fn clear_browsing_history_prevents_resurrection_across_restart_crash_and_pending_recovery()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Rc::new(Storage::open_in_memory()?);
        let prior_snap = serde_json::json!({
            "version": 2,
            "windows": [
                {
                    "tabs": [
                        { "url": "https://secret.example/docs?token=1", "title": "Secret", "pinned": false }
                    ],
                    "active_index": 0,
                    "width": 1280,
                    "height": 820
                },
                {
                    "tabs": [
                        { "url": "https://second.example", "title": "Second", "pinned": false }
                    ],
                    "active_index": 0,
                    "width": 1280,
                    "height": 820
                }
            ],
            "active_window_index": 0
        })
        .to_string();

        // Simulate prior multi-window crash with history + live session.
        storage.record_visit("https://secret.example/docs?token=1", "Secret", 100)?;
        storage.save_session(&prior_snap, 100)?;
        storage.set_clean_exit(false)?;

        let coord = SessionCoordinator::new(Rc::clone(&storage));
        coord.initialize_on_startup();
        coord.set_recovery_pending(true);
        assert!(coord.load_restorable_last_session().is_some());

        // Clear while recovery is pending -> wipes history, last_session, and sessions; pauses re-persistence.
        let cleared = coord.clear_browsing_history()?;
        assert_eq!(cleared, 1);
        assert!(storage.search_history("", 10)?.is_empty());
        assert!(storage.load_session()?.is_none());
        assert!(storage.load_last_session()?.is_none());
        assert!(coord.load_restorable_last_session().is_none());
        assert!(!coord.can_persist_sessions());

        // Scenario A: Clean restart immediately after clear -> nothing resurrected.
        coord.mark_clean_shutdown();
        let after_clean = storage.begin_session_startup(200)?;
        assert!(!after_clean.crashed);
        assert_eq!(after_clean.last_session_json, None);

        // Scenario B: Unexpected crash after clear -> nothing resurrected.
        let after_crash = storage.begin_session_startup(300)?;
        assert!(after_crash.crashed);
        assert_eq!(after_crash.last_session_json, None);

        // Post-clear new activity resumes session persistence cleanly.
        coord.resume_session_persistence();
        assert!(coord.can_persist_sessions());
        Ok(())
    }

    #[test]
    fn clear_browsing_history_dismisses_recovery_placeholders_and_preserves_ordinary_tabs()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Rc::new(Storage::open_in_memory()?);
        let prior_snap = serde_json::json!({
            "version": 2,
            "windows": [{
                "tabs": [
                    { "url": "https://cleared-secret.example/page", "title": "Secret", "pinned": false }
                ],
                "active_index": 0,
                "width": 1280,
                "height": 820
            }],
            "active_window_index": 0
        })
        .to_string();
        storage.record_visit("https://cleared-secret.example/page", "Secret", 100)?;
        storage.save_session(&prior_snap, 100)?;
        storage.set_clean_exit(false)?;

        let coord = SessionCoordinator::new(Rc::clone(&storage));
        coord.initialize_on_startup();
        coord.set_recovery_pending(true);

        // Simulate a workspace containing one visible recovery placeholder tab AND one ordinary open tab.
        let ws_mgr = Rc::new(RefCell::new(WorkspaceManager::new()));
        let recovery_tab_id = ws_mgr
            .borrow_mut()
            .open_tab(SPEED_DIAL_URL, "Restore Session", 101);
        let ordinary_tab_id = ws_mgr
            .borrow_mut()
            .open_tab("https://docs.rs", "Docs.rs", 102);

        let replaced_count = Rc::new(Cell::new(0usize));
        let dismissed_hook_id = {
            let ws_mgr = Rc::clone(&ws_mgr);
            let replaced_count = Rc::clone(&replaced_count);
            coord.register_recovery_dismiss_hook(Rc::new(move || {
                replaced_count.set(replaced_count.get() + 1);
                let _ = ws_mgr.borrow_mut().update_tab(
                    recovery_tab_id,
                    Some(SPEED_DIAL_URL.to_owned()),
                    Some("Speed Dial".to_owned()),
                );
            }))
        };

        // Also register and then unregister a hook for a previously closed recovery tab.
        let closed_tab_fired = Rc::new(Cell::new(false));
        let closed_hook_id = {
            let closed_tab_fired = Rc::clone(&closed_tab_fired);
            coord.register_recovery_dismiss_hook(Rc::new(move || {
                closed_tab_fired.set(true);
            }))
        };
        assert_ne!(dismissed_hook_id, closed_hook_id);
        coord.unregister_recovery_dismiss_hook(closed_hook_id);

        // Clearing while recovery is pending dismisses the active recovery preview,
        // does not fire the closed tab hook, and preserves the ordinary tab untouched.
        let deleted = coord.clear_browsing_history()?;
        assert_eq!(deleted, 1);
        assert_eq!(replaced_count.get(), 1);
        assert!(!closed_tab_fired.get());
        assert!(!coord.recovery_pending.get());
        assert!(!coord.can_persist_sessions());
        assert!(coord.load_restorable_last_session().is_none());

        let ws = ws_mgr.borrow();
        let tabs = &ws.active_workspace().tabs;
        assert_eq!(tabs.len(), 2);
        assert_eq!(tabs[0].id, recovery_tab_id);
        assert_eq!(tabs[0].title, "Speed Dial");
        assert_eq!(tabs[0].url, SPEED_DIAL_URL);
        assert_eq!(tabs[1].id, ordinary_tab_id);
        assert_eq!(tabs[1].url, "https://docs.rs");
        assert_eq!(tabs[1].title, "Docs.rs");

        // Second clear does not re-fire drained hooks.
        let _ = coord.clear_browsing_history()?;
        assert_eq!(replaced_count.get(), 1);
        Ok(())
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
