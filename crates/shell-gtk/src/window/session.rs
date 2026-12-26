use super::tabs::{attach_tab_page, wake_tab_if_needed};
use super::*;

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
/// Coordinates multi-window session snapshots, crash recovery state, shared
/// normal-session download routing, and adblock filters across all browser windows.
pub struct SessionCoordinator {
    storage: Rc<Storage>,
    adblock: RefCell<Option<AdblockManager>>,
    normal_downloads: NormalDownloadRouter,
    startup_state: RefCell<Option<StartupSessionState>>,
    startup_initialized: Cell<bool>,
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
            startup_initialized: Cell::new(false),
            normal_windows: RefCell::new(Vec::new()),
            next_window_id: Cell::new(1),
            recovery_dismiss_hooks: RefCell::new(Vec::new()),
            next_recovery_hook_id: Cell::new(1),
            recovery_pending: Cell::new(false),
            session_persistence_paused_after_clear: Cell::new(false),
            shutting_down: Cell::new(false),
        }
    }

    pub(super) fn normal_downloads(&self) -> &NormalDownloadRouter {
        &self.normal_downloads
    }

    /// Runs once on the first Normal launch: promotes the prior live session
    /// into `last_session`, records crash status, and marks this run as active.
    pub fn ensure_initialized_on_startup(&self) {
        if self.startup_initialized.get() {
            return;
        }
        self.initialize_on_startup();
    }

    /// Runs once on primary `GApplication::startup` (or lazily for Normal launches):
    /// promotes the prior live session into `last_session`, records crash status,
    /// and marks this run as active.
    pub fn initialize_on_startup(&self) {
        if self.startup_initialized.replace(true) {
            return;
        }
        match self.storage.begin_session_startup(now_unix_secs_i64()) {
            Ok(state) => {
                *self.startup_state.borrow_mut() = Some(state);
            }
            Err(err) => {
                self.startup_initialized.set(false);
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to initialize session startup state");
            }
        }
    }

    /// Consumes the startup session state once when creating the initial normal window(s).
    pub(super) fn take_startup_state(&self) -> Option<StartupSessionState> {
        self.startup_state.borrow_mut().take()
    }

    pub(super) fn set_recovery_pending(&self, pending: bool) {
        self.recovery_pending.set(pending);
    }

    pub(super) fn clear_recovery_pending(&self) {
        self.recovery_pending.set(false);
    }

    pub(super) fn register_recovery_dismiss_hook(&self, hook: RecoveryDismissHook) -> u64 {
        let id = self.next_recovery_hook_id.get();
        self.next_recovery_hook_id.set(id.saturating_add(1));
        self.recovery_dismiss_hooks.borrow_mut().push((id, hook));
        id
    }

    pub(super) fn unregister_recovery_dismiss_hook(&self, hook_id: u64) {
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

    pub(super) fn resume_session_persistence(&self) {
        self.session_persistence_paused_after_clear.set(false);
    }

    fn can_persist_sessions(&self) -> bool {
        !self.recovery_pending.get()
            && !self.session_persistence_paused_after_clear.get()
            && !self.shutting_down.get()
    }

    pub(super) fn get_or_init_adblock(&self, cfg: &Config) -> AdblockManager {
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

    pub(super) fn allocate_normal_window_id(&self) -> u64 {
        let id = self.next_window_id.get();
        self.next_window_id.set(id.saturating_add(1));
        id
    }

    pub(super) fn register_normal_window_with_id(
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

    pub(super) fn unregister_normal_window(&self, window_id: u64) {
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

    pub(super) fn persist_all_normal_windows(&self) {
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
                    let safe_err = redact_error_for_log(&err.to_string(), false);
                    tracing::warn!(err = %safe_err, "failed to persist multi-window session snapshot");
                }
            }
            Err(err) => {
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to serialize multi-window session snapshot");
            }
        }
    }

    pub(super) fn on_normal_window_closing(&self, window_id: u64) {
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
    ///
    /// No-op when only Private windows were launched in this process.
    pub fn mark_clean_shutdown(&self) {
        if !self.startup_initialized.get() {
            return;
        }
        if let Err(err) = self.storage.set_clean_exit(true) {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to record clean shutdown state");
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
pub(super) fn persist_session_if_normal(_state: &Rc<RefCell<BrowserState>>, ui: &UiRefs) {
    if !should_persist_session(ui.is_private) {
        return;
    }
    ui.session_coord.persist_all_normal_windows();
}

pub(super) fn restore_window_session(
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

pub(super) fn replace_recovery_tab_with_fresh_page(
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
        ui.permission_bar.set_active_tab(Some(tab_id));
        sync_omnibox_for_uri(ui, target);
        ui.bookmark_btn.sync_for_url(target);
        sync_shield_button_for_uri(ui, Some(target));
        webview.grab_focus();
    }

    if persist_after {
        persist_session_if_normal(state, ui);
    }
}

pub(super) fn attach_recovery_page(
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

pub(super) fn workspace_without_recovery_tabs(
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

pub(super) fn can_replace_single_blank_tab(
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

pub(super) fn reopen_last_session(state: &Rc<RefCell<BrowserState>>, ui: &Rc<UiRefs>) {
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

#[cfg(test)]
mod tests {
    use super::*;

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
    fn private_only_launch_does_not_mutate_clean_exit_or_last_session()
    -> Result<(), Box<dyn std::error::Error>> {
        let storage = Rc::new(Storage::open_in_memory()?);
        let prior = r#"{"version":2,"windows":[{"tabs":[{"url":"https://docs.rs","title":"Docs.rs","pinned":false}],"active_index":0}],"active_window_index":0}"#;
        storage.save_session(prior, 100)?;
        storage.set_clean_exit(false)?;

        let coord = SessionCoordinator::new(Rc::clone(&storage));
        // Simulating a pure --private launch: never calls ensure_initialized_on_startup().
        coord.mark_clean_shutdown();

        assert!(!storage.was_clean_exit()?);
        assert_eq!(storage.load_session()?.as_deref(), Some(prior));
        assert!(storage.load_last_session()?.is_none());

        // Subsequent Normal launch initializes once and promotes the crashed session.
        coord.ensure_initialized_on_startup();
        coord.ensure_initialized_on_startup();
        let startup = coord
            .take_startup_state()
            .ok_or("expected startup state after normal init")?;
        assert!(startup.crashed);
        assert_eq!(startup.last_session_json.as_deref(), Some(prior));

        coord.mark_clean_shutdown();
        assert!(storage.was_clean_exit()?);
        Ok(())
    }
}
