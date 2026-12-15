use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, SystemTime};

use browser_core::{
    load_or_build_webkit_shards, normalize_adblock_host, redact_error_for_log, refresh_filter_lists,
};
use webkit6::prelude::*;

const REFRESH_STAMP_FILE: &str = ".refreshed";
const REFRESH_MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);
const PERIODIC_REFRESH_CHECK_SECS: u32 = 6 * 60 * 60;
const MAX_ADBLOCK_SHARDS: usize = 32;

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

struct AdblockState {
    enabled: bool,
    paused_hosts: HashSet<String>,
    filters: Vec<webkit6::UserContentFilter>,
    managers: Vec<AttachedManager>,
}

/// Manages WebKitGTK `UserContentFilterStore` shards and live adblock toggling across open tabs.
#[derive(Clone)]
pub struct AdblockManager {
    filter_cache_dir: PathBuf,
    list_urls: Vec<String>,
    store: webkit6::UserContentFilterStore,
    state: Rc<RefCell<AdblockState>>,
}

impl AdblockManager {
    /// Creates an `AdblockManager`, compiles/loads cached or baseline shards asynchronously,
    /// and kicks off a background remote refresh if the cache stamp is missing or stale (>24h).
    pub fn new(
        filter_cache_dir: PathBuf,
        webkit_store_dir: PathBuf,
        enabled: bool,
        list_urls: Vec<String>,
        initial_paused_hosts: HashSet<String>,
    ) -> Self {
        if let Err(err) = std::fs::create_dir_all(&webkit_store_dir) {
            tracing::warn!(%err, path = %webkit_store_dir.display(), "failed to create WebKit filter store dir");
        } else {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(
                    &webkit_store_dir,
                    std::fs::Permissions::from_mode(0o700),
                );
            }
        }
        let store = webkit6::UserContentFilterStore::new(&webkit_store_dir.to_string_lossy());
        let state = Rc::new(RefCell::new(AdblockState {
            enabled,
            paused_hosts: initial_paused_hosts,
            filters: Vec::new(),
            managers: Vec::new(),
        }));

        let manager = Self {
            filter_cache_dir: filter_cache_dir.clone(),
            list_urls,
            store,
            state,
        };

        // Fast-path startup: mmap already-compiled WebKit binary DFAs (<2ms) without
        // re-reading or recompiling EasyList JSON shards on every launch. Fall back to
        // building/compiling JSON shards only on a cold store.
        {
            let manager_clone = manager.clone();
            let cache_dir = filter_cache_dir.clone();
            gtk4::glib::MainContext::default().spawn_local(async move {
                if manager_clone.load_precompiled_shards().await {
                    return;
                }

                let (tx, rx) = async_channel::bounded::<Vec<String>>(1);
                let _ = std::thread::Builder::new()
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

                if let Ok(shards) = rx.recv().await {
                    manager_clone.compile_and_apply_shards(shards).await;
                }
            });
        }

        if !manager.list_urls.is_empty() {
            if needs_refresh(&filter_cache_dir, REFRESH_MAX_AGE) {
                manager.refresh_remote_lists();
            }

            // Keep filter lists fresh automatically even when Cavatina stays open for days.
            let weak_state = Rc::downgrade(&manager.state);
            let periodic_cache_dir = filter_cache_dir;
            let periodic_urls = manager.list_urls.clone();
            let periodic_store = manager.store.clone();
            gtk4::glib::timeout_add_seconds_local(PERIODIC_REFRESH_CHECK_SECS, move || {
                let Some(state) = weak_state.upgrade() else {
                    return gtk4::glib::ControlFlow::Break;
                };
                if needs_refresh(&periodic_cache_dir, REFRESH_MAX_AGE) {
                    let mgr = Self {
                        filter_cache_dir: periodic_cache_dir.clone(),
                        list_urls: periodic_urls.clone(),
                        store: periodic_store.clone(),
                        state,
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
        let mut st = self.state.borrow_mut();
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
            let mut st = self.state.borrow_mut();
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
        self.state.borrow().enabled
    }

    /// Returns whether adblocking is paused for `host` in the persistent allowlist.
    pub fn is_host_paused(&self, host: &str) -> bool {
        let Some(norm) = normalize_adblock_host(host) else {
            return false;
        };
        self.state.borrow().paused_hosts.contains(&norm)
    }

    /// Updates per-host pause state and immediately refreshes filters on all live tabs.
    pub fn set_host_paused(&self, host: &str, paused: bool) {
        let Some(norm) = normalize_adblock_host(host) else {
            return;
        };
        {
            let mut st = self.state.borrow_mut();
            if paused {
                st.paused_hosts.insert(norm);
            } else {
                st.paused_hosts.remove(&norm);
            }
        }
        self.apply_filters_to_all();
    }

    /// Sets global adblock enabled state and immediately refreshes filters across all live tabs.
    pub fn set_enabled(&self, enabled: bool) -> bool {
        {
            let mut st = self.state.borrow_mut();
            st.enabled = enabled;
        }
        self.apply_filters_to_all();
        tracing::info!(enabled, "updated global adblock content filters");
        enabled
    }

    /// Toggles adblocking on/off and immediately applies or removes filters across all live tabs.
    pub fn toggle(&self) -> bool {
        let next = !self.is_enabled();
        self.set_enabled(next)
    }

    /// Fetches configured HTTPS filter lists in a background thread and hot-swaps compiled shards into live tabs.
    pub fn refresh_remote_lists(&self) {
        if self.list_urls.is_empty() {
            return;
        }
        let manager = self.clone();
        let cache_dir = self.filter_cache_dir.clone();
        let urls = self.list_urls.clone();
        let (tx, rx) = async_channel::bounded::<Vec<String>>(1);

        let _ = std::thread::Builder::new()
            .name("cavatina-adblock-refresh".into())
            .spawn(move || {
                tracing::info!(count = urls.len(), "refreshing remote adblock filter lists");
                match refresh_filter_lists(&cache_dir, &urls) {
                    Ok(shards) => {
                        let _ = touch_refresh_stamp(&cache_dir);
                        let _ = tx.send_blocking(shards);
                    }
                    Err(err) => {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, "background adblock list refresh failed");
                    }
                }
            });

        gtk4::glib::MainContext::default().spawn_local(async move {
            if let Ok(shards) = rx.recv().await {
                tracing::info!(
                    shards = shards.len(),
                    "compiling refreshed adblock shards into WebKit"
                );
                manager.compile_and_apply_shards(shards).await;
            }
        });
    }

    async fn load_precompiled_shards(&self) -> bool {
        let mut loaded = Vec::new();
        for idx in 0..MAX_ADBLOCK_SHARDS {
            let id = shard_identifier(idx);
            match self.store.load_future(&id).await {
                Ok(filter) => loaded.push(filter),
                Err(_) => break,
            }
        }

        if loaded.is_empty() {
            return false;
        }

        let count = loaded.len();
        {
            let mut st = self.state.borrow_mut();
            st.filters = loaded;
        }
        self.apply_filters_to_all();
        tracing::info!(
            shards = count,
            "loaded precompiled WebKit adblock filters (fast path)"
        );
        true
    }

    async fn compile_and_apply_shards(&self, shards: Vec<String>) {
        let mut compiled = Vec::with_capacity(shards.len());
        for (idx, json) in shards.into_iter().take(MAX_ADBLOCK_SHARDS).enumerate() {
            let id = shard_identifier(idx);
            let bytes = webkit6::glib::Bytes::from_owned(json.into_bytes());
            match self.store.save_future(&id, &bytes).await {
                Ok(filter) => compiled.push(filter),
                Err(err) => {
                    let safe_err = redact_error_for_log(&err.to_string(), false);
                    tracing::warn!(
                        err = %safe_err,
                        shard = %id,
                        "WebKit failed to compile adblock shard"
                    );
                }
            }
        }

        if compiled.is_empty() {
            return;
        }

        let count = compiled.len();
        // Prune any leftover trailing shards from a previous larger filter set so the
        // warm-start fast path only loads active shards.
        for stale_idx in count..MAX_ADBLOCK_SHARDS {
            let id = shard_identifier(stale_idx);
            if self.store.remove_future(&id).await.is_err() {
                break;
            }
        }

        {
            let mut st = self.state.borrow_mut();
            st.filters = compiled;
        }
        self.apply_filters_to_all();
        tracing::info!(shards = count, "applied compiled WebKit adblock filters");
    }

    fn apply_filters_to_all(&self) {
        let mut st = self.state.borrow_mut();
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
}
