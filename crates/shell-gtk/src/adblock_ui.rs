use std::cell::RefCell;
use std::collections::HashSet;
use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use browser_core::{
    MAX_ADBLOCK_SHARDS, load_or_build_webkit_shards, normalize_adblock_host, redact_error_for_log,
    refresh_filter_lists,
};
use webkit6::prelude::*;

const REFRESH_STAMP_FILE: &str = ".refreshed";
const WEBKIT_ACTIVE_GEN_FILE: &str = "active-generation";
const REFRESH_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const PERIODIC_REFRESH_CHECK_SECS: u32 = 6 * 60 * 60;

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + 'a>>;

static WEBKIT_MANIFEST_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

trait FilterStoreBackend: Clone + 'static {
    type Filter: Clone + 'static;

    fn load<'a>(&'a self, id: String) -> BoxFuture<'a, Result<Self::Filter, String>>;
    fn save<'a>(&'a self, id: String, json: String) -> BoxFuture<'a, Result<Self::Filter, String>>;
    fn remove<'a>(&'a self, id: String) -> BoxFuture<'a, Result<(), String>>;
}

impl FilterStoreBackend for webkit6::UserContentFilterStore {
    type Filter = webkit6::UserContentFilter;

    fn load<'a>(&'a self, id: String) -> BoxFuture<'a, Result<Self::Filter, String>> {
        Box::pin(async move {
            self.load_future(&id)
                .await
                .map_err(|err| redact_error_for_log(&err.to_string(), false))
        })
    }

    fn save<'a>(&'a self, id: String, json: String) -> BoxFuture<'a, Result<Self::Filter, String>> {
        Box::pin(async move {
            let bytes = webkit6::glib::Bytes::from_owned(json.into_bytes());
            self.save_future(&id, &bytes)
                .await
                .map_err(|err| redact_error_for_log(&err.to_string(), false))
        })
    }

    fn remove<'a>(&'a self, id: String) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            self.remove_future(&id)
                .await
                .map_err(|err| redact_error_for_log(&err.to_string(), false))
        })
    }
}

struct AttachedManager {
    ucm: gtk4::glib::WeakRef<webkit6::UserContentManager>,
    host: Option<String>,
    force_paused: bool,
    ignore_global_allowlist: bool,
    filters_applied: bool,
}

/// Computes whether compiled adblock filters should be attached to a tab's `UserContentManager`.
///
/// Private windows pass `ignore_global_allowlist = true` so Normal-mode allowlist entries
/// never leak into or weaken Private-window tracker blocking.
pub fn should_apply_adblock_filters(
    global_enabled: bool,
    force_paused: bool,
    ignore_global_allowlist: bool,
    host_in_global_allowlist: bool,
) -> bool {
    global_enabled && !force_paused && (ignore_global_allowlist || !host_in_global_allowlist)
}

/// Snapshot of global adblock runtime state for accurate chrome indicators.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdblockStatus {
    pub enabled: bool,
    pub active_shards: usize,
    pub busy: bool,
}

/// Returns `true` only when adblocking is enabled, not paused for the site,
/// and at least one compiled filter shard is actively loaded.
pub fn shield_is_actively_blocking(status: AdblockStatus, site_paused: bool) -> bool {
    status.enabled && !site_paused && status.active_shards > 0
}

/// Formats `(tooltip_and_a11y_label, popover_caption)` for the shield button and popover.
pub fn format_shield_status(
    status: AdblockStatus,
    host: Option<&str>,
    site_paused: bool,
    is_private: bool,
) -> (String, String) {
    if !status.enabled {
        return (
            "Ad & Tracker Blocker: Off".to_owned(),
            "Protection is turned off".to_owned(),
        );
    }

    if site_paused {
        let scope = if is_private {
            " (this Private window)"
        } else {
            ""
        };
        return match host {
            Some(h) => (
                format!("Ad & Tracker Blocker: Paused on {h}"),
                format!("Paused on {h}{scope}"),
            ),
            None => (
                "Ad & Tracker Blocker: Paused".to_owned(),
                format!("Paused{scope}"),
            ),
        };
    }

    let shard_noun = if status.active_shards == 1 {
        "filter shard"
    } else {
        "filter shards"
    };

    match (status.busy, status.active_shards) {
        (true, 0) => (
            "Ad & Tracker Blocker: Loading filters…".to_owned(),
            "Compiling filter shards…".to_owned(),
        ),
        (true, n) => (
            "Ad & Tracker Blocker: On (updating…)".to_owned(),
            format!("Active ({n} {shard_noun}) · Updating…"),
        ),
        (false, 0) => (
            "Ad & Tracker Blocker: On (no filters loaded)".to_owned(),
            "Filter lists unavailable".to_owned(),
        ),
        (false, n) => (
            "Ad & Tracker Blocker: On".to_owned(),
            format!("Active ({n} {shard_noun})"),
        ),
    }
}

struct AdblockState<F> {
    enabled: bool,
    paused_hosts: HashSet<String>,
    filters: Vec<F>,
    managers: Vec<AttachedManager>,
    active_generation: u64,
    active_shard_count: usize,
    writer_busy: bool,
    pending_refresh: bool,
    status_listeners: Vec<(u64, Rc<dyn Fn()>)>,
    next_listener_id: u64,
}

impl<F> AdblockState<F> {
    fn snapshot_listeners(&self) -> Vec<Rc<dyn Fn()>> {
        self.status_listeners
            .iter()
            .map(|(_, cb)| Rc::clone(cb))
            .collect()
    }

    fn begin_startup_writer(&mut self, queue_refresh: bool) {
        self.writer_busy = true;
        self.pending_refresh |= queue_refresh;
    }

    /// Requests exclusive writer access for a remote refresh.
    ///
    /// Returns `true` if the caller acquired the writer lock and should start immediately.
    /// Returns `false` if another writer (startup initialization or an active refresh) is
    /// already running, recording `pending_refresh = true` so it runs once the active writer finishes.
    fn request_refresh(&mut self) -> bool {
        if self.writer_busy {
            self.pending_refresh = true;
            return false;
        }
        self.writer_busy = true;
        self.pending_refresh = false;
        true
    }

    /// Releases the current writer or immediately hands the lock to a queued refresh.
    ///
    /// Returns `true` when the caller must immediately run the queued refresh under the
    /// retained writer lock.
    fn finish_writer_take_pending_refresh(&mut self) -> bool {
        if self.pending_refresh {
            self.pending_refresh = false;
            self.writer_busy = true;
            true
        } else {
            self.writer_busy = false;
            false
        }
    }
}

struct AdblockPipeline<B: FilterStoreBackend> {
    filter_cache_dir: PathBuf,
    webkit_store_dir: PathBuf,
    store: B,
    state: Rc<RefCell<AdblockState<B::Filter>>>,
}

impl<B: FilterStoreBackend> Clone for AdblockPipeline<B> {
    fn clone(&self) -> Self {
        Self {
            filter_cache_dir: self.filter_cache_dir.clone(),
            webkit_store_dir: self.webkit_store_dir.clone(),
            store: self.store.clone(),
            state: Rc::clone(&self.state),
        }
    }
}

impl<B: FilterStoreBackend> AdblockPipeline<B> {
    fn subscribe_status(&self, cb: Rc<dyn Fn()>) -> u64 {
        let mut st = self.state.borrow_mut();
        let id = st.next_listener_id;
        st.next_listener_id = st.next_listener_id.saturating_add(1).max(1);
        st.status_listeners.push((id, cb));
        id
    }

    fn unsubscribe_status(&self, id: u64) {
        self.state
            .borrow_mut()
            .status_listeners
            .retain(|(entry_id, _)| *entry_id != id);
    }

    fn notify_status_listeners(&self) {
        let listeners = self.state.borrow().snapshot_listeners();
        for cb in listeners {
            cb();
        }
    }

    fn finish_writer_and_notify(&self) -> bool {
        let run_next = self.state.borrow_mut().finish_writer_take_pending_refresh();
        if !run_next {
            self.notify_status_listeners();
        }
        run_next
    }

    async fn load_precompiled_shards(&self, on_activated: impl FnOnce()) -> bool {
        let Some((gen_id, expected_count)) =
            read_webkit_generation_manifest(&self.webkit_store_dir)
        else {
            return false;
        };
        if expected_count == 0 || expected_count > MAX_ADBLOCK_SHARDS {
            return false;
        }

        let mut loaded = Vec::with_capacity(expected_count);
        for idx in 0..expected_count {
            let id = generation_shard_identifier(gen_id, idx);
            match self.store.load(id).await {
                Ok(filter) => loaded.push(filter),
                Err(_) => return false,
            }
        }

        let count = loaded.len();
        {
            let mut st = self.state.borrow_mut();
            st.filters = loaded;
            st.active_generation = gen_id;
            st.active_shard_count = count;
        }
        on_activated();
        self.notify_status_listeners();
        tracing::info!(
            generation = gen_id,
            shards = count,
            "loaded precompiled WebKit adblock filters (fast path)"
        );
        true
    }

    async fn compile_and_apply_shards(
        &self,
        shards: Vec<String>,
        mark_refreshed: bool,
        on_activated: impl FnOnce(),
    ) -> bool {
        if shards.is_empty() {
            return false;
        }
        if shards.len() > MAX_ADBLOCK_SHARDS {
            tracing::warn!(
                shard_count = shards.len(),
                max_shards = MAX_ADBLOCK_SHARDS,
                "rejecting oversized adblock generation; keeping last known-good generation"
            );
            return false;
        }

        let (prev_gen, prev_count) = {
            let st = self.state.borrow();
            (st.active_generation, st.active_shard_count)
        };
        let manifest_gen =
            read_webkit_generation_manifest(&self.webkit_store_dir).map_or(0, |(g, _)| g);
        let next_gen = prev_gen.max(manifest_gen).saturating_add(1).max(1);

        let expected_count = shards.len();
        let mut compiled = Vec::with_capacity(expected_count);
        let mut saved_ids = Vec::with_capacity(expected_count);

        for (idx, json) in shards.into_iter().enumerate() {
            let id = generation_shard_identifier(next_gen, idx);
            match self.store.save(id.clone(), json).await {
                Ok(filter) => {
                    saved_ids.push(id);
                    compiled.push(filter);
                }
                Err(safe_err) => {
                    tracing::warn!(
                        err = %safe_err,
                        shard = %id,
                        "WebKit failed to compile adblock shard; keeping last known-good generation"
                    );
                    for partial_id in saved_ids {
                        let _ = self.store.remove(partial_id).await;
                    }
                    return false;
                }
            }
        }

        if compiled.len() != expected_count {
            for partial_id in saved_ids {
                let _ = self.store.remove(partial_id).await;
            }
            return false;
        }

        if let Err(err) =
            write_webkit_generation_manifest(&self.webkit_store_dir, next_gen, expected_count)
        {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(
                err = %safe_err,
                "failed to persist WebKit adblock generation manifest; rolling back candidate"
            );
            for partial_id in saved_ids {
                let _ = self.store.remove(partial_id).await;
            }
            return false;
        }

        {
            let mut st = self.state.borrow_mut();
            st.filters = compiled;
            st.active_generation = next_gen;
            st.active_shard_count = expected_count;
        }
        on_activated();
        self.notify_status_listeners();

        if mark_refreshed && let Err(err) = touch_refresh_stamp(&self.filter_cache_dir) {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to update adblock refresh stamp");
        }

        // Best-effort prune of prior generation and any legacy pre-generation shards.
        if prev_gen > 0 && prev_gen != next_gen {
            for idx in 0..prev_count {
                let old_id = generation_shard_identifier(prev_gen, idx);
                let _ = self.store.remove(old_id).await;
            }
        }
        if prev_gen == 0 {
            for legacy_idx in 0..MAX_ADBLOCK_SHARDS {
                let legacy_id = shard_identifier(legacy_idx);
                if self.store.remove(legacy_id).await.is_err() {
                    break;
                }
            }
        }

        tracing::info!(
            generation = next_gen,
            shards = expected_count,
            "applied compiled WebKit adblock filters"
        );
        true
    }
}

/// Manages WebKitGTK `UserContentFilterStore` shards and live adblock toggling across open tabs.
#[derive(Clone)]
pub struct AdblockManager {
    list_urls: Vec<String>,
    pipeline: AdblockPipeline<webkit6::UserContentFilterStore>,
}

impl AdblockManager {
    /// Creates an `AdblockManager`, compiles/loads cached or baseline shards asynchronously,
    /// and queues a serialized background remote refresh if the cache stamp is missing or stale (>24h).
    pub fn new(
        filter_cache_dir: PathBuf,
        webkit_store_dir: PathBuf,
        enabled: bool,
        list_urls: Vec<String>,
        initial_paused_hosts: HashSet<String>,
    ) -> Self {
        for dir in [&filter_cache_dir, &webkit_store_dir] {
            if let Err(err) = std::fs::create_dir_all(dir) {
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to create adblock filter directory");
            } else {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700));
                }
            }
        }
        let store = webkit6::UserContentFilterStore::new(&webkit_store_dir.to_string_lossy());
        let state = Rc::new(RefCell::new(AdblockState {
            enabled,
            paused_hosts: initial_paused_hosts,
            filters: Vec::new(),
            managers: Vec::new(),
            active_generation: 0,
            active_shard_count: 0,
            writer_busy: false,
            pending_refresh: false,
            status_listeners: Vec::new(),
            next_listener_id: 1,
        }));

        let manager = Self {
            list_urls,
            pipeline: AdblockPipeline {
                filter_cache_dir: filter_cache_dir.clone(),
                webkit_store_dir: webkit_store_dir.clone(),
                store,
                state,
            },
        };

        // Acquire the single writer lock synchronously before spawning startup loading so any
        // due initial refresh (or manual refresh triggered during startup) is strictly serialized
        // behind initialization and cannot race on generation IDs or shard pruning.
        let due_refresh =
            !manager.list_urls.is_empty() && needs_refresh(&filter_cache_dir, REFRESH_MAX_AGE);
        manager
            .pipeline
            .state
            .borrow_mut()
            .begin_startup_writer(due_refresh);

        // Fast-path startup: mmap already-compiled WebKit binary DFAs (<2ms) without
        // re-reading or recompiling EasyList JSON shards on every launch. Fall back to
        // building/compiling JSON shards only on a cold or incomplete store.
        {
            let manager_clone = manager.clone();
            let cache_dir = filter_cache_dir.clone();
            gtk4::glib::MainContext::default().spawn_local(async move {
                let loaded = manager_clone
                    .pipeline
                    .load_precompiled_shards(|| manager_clone.apply_filters_to_all())
                    .await;
                if !loaded {
                    let (tx, rx) = async_channel::bounded::<Vec<String>>(1);
                    let spawn_res = std::thread::Builder::new()
                        .name("cavatina-adblock-init".into())
                        .spawn(move || match load_or_build_webkit_shards(&cache_dir) {
                            Ok(shards) => {
                                let _ = tx.send_blocking(shards);
                            }
                            Err(err) => {
                                let safe_err = redact_error_for_log(&err.to_string(), false);
                                tracing::warn!(
                                    err = %safe_err,
                                    "failed to load/compile initial adblock shards"
                                );
                            }
                        });

                    if let Err(err) = spawn_res {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, "failed to spawn adblock init thread");
                    } else if let Ok(shards) = rx.recv().await {
                        let _ = manager_clone
                            .pipeline
                            .compile_and_apply_shards(shards, false, || {
                                manager_clone.apply_filters_to_all()
                            })
                            .await;
                    }
                }
                manager_clone.finish_writer_and_run_pending();
            });
        }

        if !manager.list_urls.is_empty() {
            // Keep filter lists fresh automatically even when Cavatina stays open for days.
            let weak_state = Rc::downgrade(&manager.pipeline.state);
            let periodic_cache_dir = filter_cache_dir;
            let periodic_webkit_dir = webkit_store_dir;
            let periodic_urls = manager.list_urls.clone();
            let periodic_store = manager.pipeline.store.clone();
            gtk4::glib::timeout_add_seconds_local(PERIODIC_REFRESH_CHECK_SECS, move || {
                let Some(state) = weak_state.upgrade() else {
                    return gtk4::glib::ControlFlow::Break;
                };
                if needs_refresh(&periodic_cache_dir, REFRESH_MAX_AGE) {
                    let mgr = Self {
                        list_urls: periodic_urls.clone(),
                        pipeline: AdblockPipeline {
                            filter_cache_dir: periodic_cache_dir.clone(),
                            webkit_store_dir: periodic_webkit_dir.clone(),
                            store: periodic_store.clone(),
                            state,
                        },
                    };
                    mgr.refresh_remote_lists();
                }
                gtk4::glib::ControlFlow::Continue
            });
        }

        manager
    }

    /// Registers a tab's `UserContentManager` (via `WeakRef`) and applies active filters immediately if enabled.
    pub fn attach(&self, ucm: &webkit6::UserContentManager) {
        let mut st = self.pipeline.state.borrow_mut();
        st.managers.retain(|entry| entry.ucm.upgrade().is_some());
        let applied = st.enabled && !st.filters.is_empty();
        st.managers.push(AttachedManager {
            ucm: ucm.downgrade(),
            host: None,
            force_paused: false,
            ignore_global_allowlist: false,
            filters_applied: applied,
        });
        if applied {
            for filter in &st.filters {
                ucm.add_filter(filter);
            }
        }
    }

    /// Updates the tracked host and pause flags for `ucm`, adding or removing compiled
    /// content filters only when the effective state changes (zero-cost no-op on SPA routes).
    pub fn sync_ucm_for_uri(
        &self,
        ucm: &webkit6::UserContentManager,
        uri: Option<&str>,
        force_paused: bool,
        ignore_global_allowlist: bool,
    ) {
        let host = uri.and_then(extract_adblock_host);
        let action: Option<(bool, Vec<webkit6::UserContentFilter>)> = {
            let mut st = self.pipeline.state.borrow_mut();
            st.managers.retain(|entry| entry.ucm.upgrade().is_some());
            let host_in_allowlist = host.as_deref().is_some_and(|h| st.paused_hosts.contains(h));
            let should_apply = should_apply_adblock_filters(
                st.enabled,
                force_paused,
                ignore_global_allowlist,
                host_in_allowlist,
            );
            let want_applied = should_apply && !st.filters.is_empty();

            if let Some(entry) = st
                .managers
                .iter_mut()
                .find(|entry| entry.ucm.upgrade().as_ref() == Some(ucm))
            {
                entry.host = host;
                entry.force_paused = force_paused;
                entry.ignore_global_allowlist = ignore_global_allowlist;
                if entry.filters_applied == want_applied {
                    None
                } else {
                    entry.filters_applied = want_applied;
                    Some((want_applied, st.filters.clone()))
                }
            } else {
                st.managers.push(AttachedManager {
                    ucm: ucm.downgrade(),
                    host,
                    force_paused,
                    ignore_global_allowlist,
                    filters_applied: want_applied,
                });
                Some((want_applied, st.filters.clone()))
            }
        };

        if let Some((apply, filters)) = action {
            ucm.remove_all_filters();
            if apply {
                for filter in &filters {
                    ucm.add_filter(filter);
                }
            }
        }
    }

    /// Returns whether adblocking is globally enabled.
    pub fn is_enabled(&self) -> bool {
        self.pipeline.state.borrow().enabled
    }

    /// Returns a snapshot of global adblock enablement, loaded shard count, and refresh activity.
    pub fn status(&self) -> AdblockStatus {
        let st = self.pipeline.state.borrow();
        AdblockStatus {
            enabled: st.enabled,
            active_shards: st.active_shard_count,
            busy: st.writer_busy,
        }
    }

    /// Registers a listener invoked whenever adblock status changes (load/refresh/toggle/pause).
    ///
    /// Returns an ID that must be passed to [`Self::unsubscribe_status`] on window destroy.
    pub fn subscribe_status(&self, cb: Rc<dyn Fn()>) -> u64 {
        self.pipeline.subscribe_status(cb)
    }

    /// Removes a previously registered status listener.
    pub fn unsubscribe_status(&self, id: u64) {
        self.pipeline.unsubscribe_status(id);
    }

    /// Returns whether adblocking is paused for `host` in the persistent allowlist.
    pub fn is_host_paused(&self, host: &str) -> bool {
        let Some(norm) = normalize_adblock_host(host) else {
            return false;
        };
        self.pipeline.state.borrow().paused_hosts.contains(&norm)
    }

    /// Updates per-host pause state and immediately refreshes filters on all live tabs.
    pub fn set_host_paused(&self, host: &str, paused: bool) {
        let Some(norm) = normalize_adblock_host(host) else {
            return;
        };
        {
            let mut st = self.pipeline.state.borrow_mut();
            if paused {
                st.paused_hosts.insert(norm);
            } else {
                st.paused_hosts.remove(&norm);
            }
        }
        self.apply_filters_to_all();
        self.pipeline.notify_status_listeners();
    }

    /// Sets global adblock enabled state and immediately refreshes filters across all live tabs.
    pub fn set_enabled(&self, enabled: bool) -> bool {
        {
            let mut st = self.pipeline.state.borrow_mut();
            st.enabled = enabled;
        }
        self.apply_filters_to_all();
        self.pipeline.notify_status_listeners();
        tracing::info!(enabled, "updated global adblock content filters");
        enabled
    }

    /// Toggles adblocking on/off and immediately applies or removes filters across all live tabs.
    pub fn toggle(&self) -> bool {
        let next = !self.is_enabled();
        self.set_enabled(next)
    }

    /// Fetches configured HTTPS filter lists in a background thread and atomically
    /// compiles + activates a new generation into live tabs.
    ///
    /// Serialized behind startup initialization and any active refresh job; only marks
    /// the refresh stamp fresh after all shards compile and activate cleanly.
    pub fn refresh_remote_lists(&self) {
        if self.list_urls.is_empty() {
            return;
        }
        if !self.pipeline.state.borrow_mut().request_refresh() {
            tracing::debug!("queued adblock refresh behind active writer");
            return;
        }
        self.pipeline.notify_status_listeners();
        self.run_remote_refresh_locked();
    }

    fn finish_writer_and_run_pending(&self) {
        let run_next = self.pipeline.finish_writer_and_notify();
        if run_next && !self.list_urls.is_empty() {
            self.run_remote_refresh_locked();
        } else if run_next {
            let _ = self.pipeline.finish_writer_and_notify();
        }
    }

    fn run_remote_refresh_locked(&self) {
        let manager = self.clone();
        let cache_dir = self.pipeline.filter_cache_dir.clone();
        let urls = self.list_urls.clone();
        let (tx, rx) = async_channel::bounded::<Option<Vec<String>>>(1);

        let spawn_res = std::thread::Builder::new()
            .name("cavatina-adblock-refresh".into())
            .spawn(move || {
                tracing::info!(count = urls.len(), "refreshing remote adblock filter lists");
                match refresh_filter_lists(&cache_dir, &urls) {
                    Ok(shards) => {
                        let _ = tx.send_blocking(Some(shards));
                    }
                    Err(err) => {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, "background adblock list refresh failed");
                        let _ = tx.send_blocking(None);
                    }
                }
            });

        if let Err(err) = spawn_res {
            let safe_err = redact_error_for_log(&err.to_string(), false);
            tracing::warn!(err = %safe_err, "failed to spawn adblock refresh thread");
            self.finish_writer_and_run_pending();
            return;
        }

        gtk4::glib::MainContext::default().spawn_local(async move {
            if let Ok(Some(shards)) = rx.recv().await {
                tracing::info!(
                    shards = shards.len(),
                    "compiling refreshed adblock shards into WebKit"
                );
                let _ = manager
                    .pipeline
                    .compile_and_apply_shards(shards, true, || manager.apply_filters_to_all())
                    .await;
            }
            manager.finish_writer_and_run_pending();
        });
    }

    fn apply_filters_to_all(&self) {
        let mut st = self.pipeline.state.borrow_mut();
        st.managers.retain(|entry| entry.ucm.upgrade().is_some());
        let enabled = st.enabled;
        let filters: Vec<webkit6::UserContentFilter> = st.filters.clone();
        let has_filters = !filters.is_empty();
        let paused_hosts = st.paused_hosts.clone();
        let mut targets: Vec<(webkit6::UserContentManager, bool)> =
            Vec::with_capacity(st.managers.len());
        for entry in &mut st.managers {
            if let Some(ucm) = entry.ucm.upgrade() {
                let host_in_allowlist = entry
                    .host
                    .as_deref()
                    .is_some_and(|h| paused_hosts.contains(h));
                let active = should_apply_adblock_filters(
                    enabled,
                    entry.force_paused,
                    entry.ignore_global_allowlist,
                    host_in_allowlist,
                );
                entry.filters_applied = active && has_filters;
                targets.push((ucm, active));
            }
        }
        drop(st);

        for (ucm, active) in targets {
            ucm.remove_all_filters();
            if active {
                for filter in &filters {
                    ucm.add_filter(filter);
                }
            }
        }
    }
}

/// Extracts a normalized lowercase hostname for per-site adblocking (`http`/`https` only).
pub fn extract_adblock_host(uri: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    if !matches!(parsed.scheme(), "http" | "https") {
        return None;
    }
    let host = parsed.host_str()?;
    normalize_adblock_host(host)
}

pub fn shard_identifier(index: usize) -> String {
    format!("cavatina-adblock-{index}")
}

pub fn generation_shard_identifier(generation: u64, index: usize) -> String {
    format!("cavatina-adblock-g{generation}-{index}")
}

fn parse_webkit_generation_manifest(raw: &str) -> Option<(u64, usize)> {
    let mut parts = raw.split_whitespace();
    let gen_id = parts.next()?.parse::<u64>().ok()?;
    let count = parts.next()?.parse::<usize>().ok()?;
    if parts.next().is_some() || gen_id == 0 || count == 0 || count > MAX_ADBLOCK_SHARDS {
        return None;
    }
    Some((gen_id, count))
}

fn read_webkit_generation_manifest(webkit_store_dir: &Path) -> Option<(u64, usize)> {
    let raw = std::fs::read_to_string(webkit_store_dir.join(WEBKIT_ACTIVE_GEN_FILE)).ok()?;
    parse_webkit_generation_manifest(&raw)
}

fn write_webkit_generation_manifest(
    webkit_store_dir: &Path,
    generation: u64,
    shard_count: usize,
) -> std::io::Result<()> {
    std::fs::create_dir_all(webkit_store_dir)?;
    let path = webkit_store_dir.join(WEBKIT_ACTIVE_GEN_FILE);
    let pid = std::process::id();
    let seq = WEBKIT_MANIFEST_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = webkit_store_dir.join(format!(".{WEBKIT_ACTIVE_GEN_FILE}.{pid}.{seq}.tmp"));

    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp_path)?;
    let payload = format!("{generation} {shard_count}\n");
    let write_res = (|| -> std::io::Result<()> {
        file.write_all(payload.as_bytes())?;
        file.sync_all()?;
        Ok(())
    })();
    drop(file);

    if let Err(err) = write_res {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = std::fs::rename(&tmp_path, &path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub fn needs_refresh(filter_cache_dir: &Path, max_age: Duration) -> bool {
    let stamp = filter_cache_dir.join(REFRESH_STAMP_FILE);
    let Ok(meta) = std::fs::metadata(&stamp) else {
        return true;
    };
    let Ok(modified) = meta.modified() else {
        return true;
    };
    match SystemTime::now().duration_since(modified) {
        Ok(age) => age >= max_age,
        Err(_) => false,
    }
}

fn touch_refresh_stamp(filter_cache_dir: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(filter_cache_dir)?;
    let stamp = filter_cache_dir.join(REFRESH_STAMP_FILE);
    std::fs::write(&stamp, b"ok\n")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&stamp, std::fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_identifier_formats_consistently() {
        assert_eq!(shard_identifier(0), "cavatina-adblock-0");
        assert_eq!(shard_identifier(3), "cavatina-adblock-3");
        assert_eq!(generation_shard_identifier(2, 0), "cavatina-adblock-g2-0");
        assert_eq!(generation_shard_identifier(7, 3), "cavatina-adblock-g7-3");
    }

    #[test]
    fn webkit_generation_manifest_round_trip_and_rejects_corrupt_input()
    -> Result<(), Box<dyn std::error::Error>> {
        let unique = format!(
            "cavatina-adblock-gen-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir)?;

        assert_eq!(read_webkit_generation_manifest(&dir), None);
        write_webkit_generation_manifest(&dir, 4, 3)?;
        assert_eq!(read_webkit_generation_manifest(&dir), Some((4, 3)));

        assert_eq!(parse_webkit_generation_manifest("0 2\n"), None);
        assert_eq!(parse_webkit_generation_manifest("2 0\n"), None);
        assert_eq!(parse_webkit_generation_manifest("2 999\n"), None);
        assert_eq!(parse_webkit_generation_manifest("corrupt"), None);

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn refresh_overlap_guard_prevents_concurrent_jobs_and_resets_cleanly() {
        let mut st = AdblockState::<String> {
            enabled: true,
            paused_hosts: HashSet::new(),
            filters: Vec::new(),
            managers: Vec::new(),
            active_generation: 1,
            active_shard_count: 2,
            writer_busy: false,
            pending_refresh: false,
            status_listeners: Vec::new(),
            next_listener_id: 1,
        };
        st.begin_startup_writer(false);
        assert!(st.writer_busy);
        assert!(!st.request_refresh());
        assert!(st.pending_refresh);
        assert!(st.finish_writer_take_pending_refresh());
        assert!(st.writer_busy);
        assert!(!st.pending_refresh);
        assert!(!st.finish_writer_take_pending_refresh());
        assert!(!st.writer_busy);
        assert!(st.request_refresh());
        assert!(!st.request_refresh());
        assert!(st.finish_writer_take_pending_refresh());
        assert!(!st.finish_writer_take_pending_refresh());
    }

    #[derive(Clone, Default)]
    struct DelayedMockFilterStore {
        entries: Rc<RefCell<std::collections::HashMap<String, String>>>,
        save_gate: Rc<RefCell<Option<async_channel::Receiver<()>>>>,
        entered_tx: Rc<RefCell<Option<async_channel::Sender<String>>>>,
        active_saves: Rc<std::cell::Cell<usize>>,
        max_concurrent_saves: Rc<std::cell::Cell<usize>>,
    }

    impl FilterStoreBackend for DelayedMockFilterStore {
        type Filter = String;

        fn load<'a>(&'a self, id: String) -> BoxFuture<'a, Result<Self::Filter, String>> {
            let entries = Rc::clone(&self.entries);
            Box::pin(async move {
                entries
                    .borrow()
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| "not found".to_owned())
            })
        }

        fn save<'a>(
            &'a self,
            id: String,
            json: String,
        ) -> BoxFuture<'a, Result<Self::Filter, String>> {
            let entries = Rc::clone(&self.entries);
            let save_gate = Rc::clone(&self.save_gate);
            let entered_tx = Rc::clone(&self.entered_tx);
            let active_saves = Rc::clone(&self.active_saves);
            let max_concurrent = Rc::clone(&self.max_concurrent_saves);
            Box::pin(async move {
                let active = active_saves.get() + 1;
                active_saves.set(active);
                if active > max_concurrent.get() {
                    max_concurrent.set(active);
                }

                if let Some(tx) = entered_tx.borrow().clone() {
                    let _ = tx.try_send(id.clone());
                }
                let gate = save_gate.borrow_mut().take();
                if let Some(rx) = gate {
                    let _ = rx.recv().await;
                }

                entries.borrow_mut().insert(id, json.clone());
                active_saves.set(active_saves.get().saturating_sub(1));
                Ok(json)
            })
        }

        fn remove<'a>(&'a self, id: String) -> BoxFuture<'a, Result<(), String>> {
            let entries = Rc::clone(&self.entries);
            Box::pin(async move {
                entries
                    .borrow_mut()
                    .remove(&id)
                    .map(|_| ())
                    .ok_or_else(|| "not found".to_owned())
            })
        }
    }

    fn make_unique_adblock_test_dir(tag: &str) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!(
            "cavatina-adblock-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    fn new_mock_state() -> Rc<RefCell<AdblockState<String>>> {
        Rc::new(RefCell::new(AdblockState {
            enabled: true,
            paused_hosts: HashSet::new(),
            filters: Vec::new(),
            managers: Vec::new(),
            active_generation: 0,
            active_shard_count: 0,
            writer_busy: false,
            pending_refresh: false,
            status_listeners: Vec::new(),
            next_listener_id: 1,
        }))
    }

    #[test]
    fn overlapping_startup_and_refresh_serialize_with_delayed_store_and_survive_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_unique_adblock_test_dir("serial")?;
        let cache_dir = root.join("filters");
        let store_dir = root.join("webkit");
        let store = DelayedMockFilterStore::default();
        let (entered_tx, entered_rx) = async_channel::bounded::<String>(4);
        let (gate_tx, gate_rx) = async_channel::bounded::<()>(1);
        *store.entered_tx.borrow_mut() = Some(entered_tx);
        *store.save_gate.borrow_mut() = Some(gate_rx);

        let state = new_mock_state();
        let pipeline = AdblockPipeline {
            filter_cache_dir: cache_dir.clone(),
            webkit_store_dir: store_dir.clone(),
            store: store.clone(),
            state: Rc::clone(&state),
        };

        let ctx = gtk4::glib::MainContext::new();
        let outcome: Result<(), String> = ctx.block_on(async {
            // Startup acquires the single writer lock with a due refresh queued.
            pipeline.state.borrow_mut().begin_startup_writer(true);

            let (startup_done_tx, startup_done_rx) = async_channel::bounded::<()>(1);
            let p_startup = pipeline.clone();
            ctx.spawn_local(async move {
                let loaded = p_startup.load_precompiled_shards(|| {}).await;
                assert!(!loaded);
                let ok = p_startup
                    .compile_and_apply_shards(
                        vec!["[{\"src\":\"startup\",\"i\":0}]".to_owned()],
                        false,
                        || {},
                    )
                    .await;
                assert!(ok);

                // Hand off the retained writer lock to the queued refresh.
                let run_next = p_startup
                    .state
                    .borrow_mut()
                    .finish_writer_take_pending_refresh();
                assert!(run_next);
                let ok_refresh = p_startup
                    .compile_and_apply_shards(
                        vec![
                            "[{\"src\":\"refresh\",\"i\":0}]".to_owned(),
                            "[{\"src\":\"refresh\",\"i\":1}]".to_owned(),
                        ],
                        true,
                        || {},
                    )
                    .await;
                assert!(ok_refresh);
                let run_more = p_startup
                    .state
                    .borrow_mut()
                    .finish_writer_take_pending_refresh();
                assert!(!run_more);
                let _ = startup_done_tx.send(()).await;
            });

            // Wait until startup is paused mid-save on gen 1 shard 0.
            let first_saved = entered_rx.recv().await.map_err(|e| e.to_string())?;
            if first_saved != "cavatina-adblock-g1-0" {
                return Err(format!("expected g1-0 first, got {first_saved}"));
            }

            // A refresh requested while startup is paused must queue instead of overlapping.
            if pipeline.state.borrow_mut().request_refresh() {
                return Err("refresh must not acquire writer while startup is in flight".into());
            }

            // Release the delayed startup save and wait for startup + queued refresh to finish.
            gate_tx.send(()).await.map_err(|e| e.to_string())?;
            startup_done_rx.recv().await.map_err(|e| e.to_string())?;
            Ok(())
        });
        outcome?;

        assert_eq!(store.max_concurrent_saves.get(), 1);
        assert!(!state.borrow().writer_busy);
        assert_eq!(state.borrow().active_generation, 2);
        assert_eq!(state.borrow().active_shard_count, 2);
        assert!(!needs_refresh(&cache_dir, Duration::from_secs(3600)));
        assert!(!store.entries.borrow().contains_key("cavatina-adblock-g1-0"));

        // Simulate restart: a fresh pipeline over the same store must load gen 2 intact.
        let restart_state = new_mock_state();
        let restart_pipeline = AdblockPipeline {
            filter_cache_dir: cache_dir,
            webkit_store_dir: store_dir,
            store,
            state: Rc::clone(&restart_state),
        };
        let loaded = ctx.block_on(restart_pipeline.load_precompiled_shards(|| {}));
        assert!(loaded);
        assert_eq!(restart_state.borrow().active_generation, 2);
        assert_eq!(restart_state.borrow().active_shard_count, 2);
        assert_eq!(
            restart_state.borrow().filters,
            vec![
                "[{\"src\":\"refresh\",\"i\":0}]".to_owned(),
                "[{\"src\":\"refresh\",\"i\":1}]".to_owned(),
            ]
        );

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn oversized_generation_33_shards_rejected_as_unit_preserving_32_shard_generation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = make_unique_adblock_test_dir("oversized")?;
        let cache_dir = root.join("filters");
        let store_dir = root.join("webkit");
        let store = DelayedMockFilterStore::default();
        let state = new_mock_state();
        let pipeline = AdblockPipeline {
            filter_cache_dir: cache_dir.clone(),
            webkit_store_dir: store_dir.clone(),
            store: store.clone(),
            state: Rc::clone(&state),
        };

        let ctx = gtk4::glib::MainContext::new();
        let gen1: Vec<String> = (0..MAX_ADBLOCK_SHARDS)
            .map(|i| format!("[{{\"g\":1,\"i\":{i}}}]"))
            .collect();
        let ok_32 = ctx.block_on(pipeline.compile_and_apply_shards(gen1.clone(), false, || {}));
        assert!(ok_32);
        assert_eq!(state.borrow().active_generation, 1);
        assert_eq!(state.borrow().active_shard_count, 32);
        assert_eq!(read_webkit_generation_manifest(&store_dir), Some((1, 32)));
        assert!(!cache_dir.join(REFRESH_STAMP_FILE).exists());

        // Attempt an oversized 33-shard refresh with mark_refreshed=true: must reject as a unit.
        let gen2_oversized: Vec<String> = (0..=MAX_ADBLOCK_SHARDS)
            .map(|i| format!("[{{\"g\":2,\"i\":{i}}}]"))
            .collect();
        let ok_33 = ctx.block_on(pipeline.compile_and_apply_shards(gen2_oversized, true, || {}));
        assert!(!ok_33);
        assert_eq!(state.borrow().active_generation, 1);
        assert_eq!(state.borrow().active_shard_count, 32);
        assert_eq!(state.borrow().filters, gen1);
        assert_eq!(read_webkit_generation_manifest(&store_dir), Some((1, 32)));
        assert!(!cache_dir.join(REFRESH_STAMP_FILE).exists());
        assert!(
            store
                .entries
                .borrow()
                .keys()
                .all(|k| !k.starts_with("cavatina-adblock-g2-"))
        );

        // Excessive manifest count must fail cleanly without loading.
        std::fs::write(store_dir.join(WEBKIT_ACTIVE_GEN_FILE), "9 999999999\n")?;
        assert_eq!(read_webkit_generation_manifest(&store_dir), None);
        let restart_pipeline = AdblockPipeline {
            filter_cache_dir: cache_dir,
            webkit_store_dir: store_dir,
            store,
            state: new_mock_state(),
        };
        assert!(!ctx.block_on(restart_pipeline.load_precompiled_shards(|| {})));

        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn needs_refresh_detects_missing_and_fresh_stamps() -> Result<(), Box<dyn std::error::Error>> {
        let unique = format!(
            "cavatina-adblock-ui-test-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos())
        );
        let dir = std::env::temp_dir().join(unique);
        std::fs::create_dir_all(&dir)?;

        // Missing stamp -> needs refresh.
        assert!(needs_refresh(&dir, Duration::from_secs(3600)));

        // After touching stamp -> fresh for 1 hour, stale for 0s.
        touch_refresh_stamp(&dir)?;
        assert!(!needs_refresh(&dir, Duration::from_secs(3600)));
        assert!(needs_refresh(&dir, Duration::from_secs(0)));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn extract_adblock_host_allows_only_http_and_https_hosts() {
        assert_eq!(
            extract_adblock_host("https://Example.COM/path?q=1"),
            Some("example.com".to_owned())
        );
        assert_eq!(
            extract_adblock_host("http://sub.site.org:8080/page"),
            Some("sub.site.org".to_owned())
        );
        assert_eq!(extract_adblock_host("cavatina://speeddial"), None);
        assert_eq!(extract_adblock_host("about:blank"), None);
        assert_eq!(extract_adblock_host("file:///etc/passwd"), None);
        assert_eq!(extract_adblock_host("https://"), None);
    }

    #[test]
    fn should_apply_adblock_filters_isolates_private_windows_from_normal_allowlist() {
        // Normal window: global on, not in allowlist -> active.
        assert!(should_apply_adblock_filters(true, false, false, false));
        // Normal window: host in persistent allowlist -> paused.
        assert!(!should_apply_adblock_filters(true, false, false, true));
        // Private window: ignores Normal allowlist -> stays active!
        assert!(should_apply_adblock_filters(true, false, true, true));
        // Private window: ephemeral per-window pause -> paused.
        assert!(!should_apply_adblock_filters(true, true, true, false));
        // Global disabled -> always off.
        assert!(!should_apply_adblock_filters(false, false, true, false));
    }

    #[test]
    fn format_shield_status_covers_enabled_updating_paused_private_off_and_empty() {
        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: false,
                active_shards: 4,
                busy: false,
            },
            Some("example.com"),
            false,
            false,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: Off");
        assert_eq!(cap, "Protection is turned off");

        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: true,
                active_shards: 4,
                busy: false,
            },
            Some("example.com"),
            true,
            true,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: Paused on example.com");
        assert_eq!(cap, "Paused on example.com (this Private window)");

        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: true,
                active_shards: 0,
                busy: true,
            },
            None,
            false,
            false,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: Loading filters…");
        assert_eq!(cap, "Compiling filter shards…");
        assert!(!shield_is_actively_blocking(
            AdblockStatus {
                enabled: true,
                active_shards: 0,
                busy: true,
            },
            false,
        ));

        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: true,
                active_shards: 2,
                busy: true,
            },
            None,
            false,
            false,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: On (updating…)");
        assert_eq!(cap, "Active (2 filter shards) · Updating…");
        assert!(shield_is_actively_blocking(
            AdblockStatus {
                enabled: true,
                active_shards: 2,
                busy: true,
            },
            false,
        ));

        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: true,
                active_shards: 0,
                busy: false,
            },
            None,
            false,
            false,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: On (no filters loaded)");
        assert_eq!(cap, "Filter lists unavailable");
        assert!(!shield_is_actively_blocking(
            AdblockStatus {
                enabled: true,
                active_shards: 0,
                busy: false,
            },
            false,
        ));

        let (tip, cap) = format_shield_status(
            AdblockStatus {
                enabled: true,
                active_shards: 1,
                busy: false,
            },
            None,
            false,
            false,
        );
        assert_eq!(tip, "Ad & Tracker Blocker: On");
        assert_eq!(cap, "Active (1 filter shard)");
        assert!(shield_is_actively_blocking(
            AdblockStatus {
                enabled: true,
                active_shards: 1,
                busy: false,
            },
            false,
        ));
        assert!(!shield_is_actively_blocking(
            AdblockStatus {
                enabled: true,
                active_shards: 1,
                busy: false,
            },
            true,
        ));
    }

    #[test]
    fn adblock_status_listeners_track_loading_to_active_and_loading_to_unavailable_without_navigation()
    -> Result<(), Box<dyn std::error::Error>> {
        // Case 1: loading (0 shards, busy) -> active (2 shards, idle)
        {
            let root = make_unique_adblock_test_dir("status-active")?;
            let state = new_mock_state();
            state.borrow_mut().begin_startup_writer(false);
            let pipeline = AdblockPipeline {
                filter_cache_dir: root.join("filters"),
                webkit_store_dir: root.join("webkit"),
                store: DelayedMockFilterStore::default(),
                state,
            };

            let observed = Rc::new(RefCell::new(Vec::<AdblockStatus>::new()));
            let listener_id = {
                let p = pipeline.clone();
                let obs = Rc::clone(&observed);
                pipeline.subscribe_status(Rc::new(move || {
                    let st = p.state.borrow();
                    obs.borrow_mut().push(AdblockStatus {
                        enabled: st.enabled,
                        active_shards: st.active_shard_count,
                        busy: st.writer_busy,
                    });
                }))
            };

            let ctx = gtk4::glib::MainContext::new();
            ctx.block_on(async {
                let ok = pipeline
                    .compile_and_apply_shards(vec!["[]".to_owned(), "[]".to_owned()], false, || {})
                    .await;
                assert!(ok);
                assert!(!pipeline.finish_writer_and_notify());
            });

            let events = observed.borrow().clone();
            assert_eq!(events.len(), 2);
            assert_eq!(
                events[0],
                AdblockStatus {
                    enabled: true,
                    active_shards: 2,
                    busy: true,
                }
            );
            assert_eq!(
                events[1],
                AdblockStatus {
                    enabled: true,
                    active_shards: 2,
                    busy: false,
                }
            );
            assert!(shield_is_actively_blocking(events[1], false));
            let (_, cap) = format_shield_status(events[1], None, false, false);
            assert_eq!(cap, "Active (2 filter shards)");

            // Unsubscribing stops further notifications.
            pipeline.unsubscribe_status(listener_id);
            pipeline.notify_status_listeners();
            assert_eq!(observed.borrow().len(), 2);

            let _ = std::fs::remove_dir_all(&root);
        }

        // Case 2: loading (0 shards, busy) -> unavailable (0 shards, idle)
        {
            let root = make_unique_adblock_test_dir("status-unavailable")?;
            let state = new_mock_state();
            state.borrow_mut().begin_startup_writer(false);
            let pipeline = AdblockPipeline {
                filter_cache_dir: root.join("filters"),
                webkit_store_dir: root.join("webkit"),
                store: DelayedMockFilterStore::default(),
                state,
            };

            let observed = Rc::new(RefCell::new(Vec::<AdblockStatus>::new()));
            {
                let p = pipeline.clone();
                let obs = Rc::clone(&observed);
                let _ = pipeline.subscribe_status(Rc::new(move || {
                    let st = p.state.borrow();
                    obs.borrow_mut().push(AdblockStatus {
                        enabled: st.enabled,
                        active_shards: st.active_shard_count,
                        busy: st.writer_busy,
                    });
                }));
            }

            let ctx = gtk4::glib::MainContext::new();
            ctx.block_on(async {
                // Simulate failed load/compile: empty shards rejected, then writer finishes.
                let ok = pipeline
                    .compile_and_apply_shards(Vec::new(), false, || {})
                    .await;
                assert!(!ok);
                assert!(!pipeline.finish_writer_and_notify());
            });

            let events = observed.borrow().clone();
            assert_eq!(events.len(), 1);
            assert_eq!(
                events[0],
                AdblockStatus {
                    enabled: true,
                    active_shards: 0,
                    busy: false,
                }
            );
            assert!(!shield_is_actively_blocking(events[0], false));
            let (_, cap) = format_shield_status(events[0], None, false, false);
            assert_eq!(cap, "Filter lists unavailable");

            let _ = std::fs::remove_dir_all(&root);
        }
        Ok(())
    }
}
