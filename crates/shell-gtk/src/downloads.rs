use std::cell::{Cell, RefCell};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use browser_core::redact_error_for_log;
use directories::UserDirs;
use gtk4::glib;
use gtk4::prelude::*;
use libadwaita as adw;

const MAX_FILENAME_BYTES: usize = 180;
const FALLBACK_FILENAME: &str = "download";
const MAX_UNIQUE_ATTEMPTS: u32 = 10_000;
const MAX_ACTIVE_DOWNLOADS: usize = 6;
const MAX_FINISHED_DOWNLOADS: usize = 50;
const STATS_REFRESH_INTERVAL: Duration = Duration::from_millis(250);

fn is_unsafe_display_char(ch: char) -> bool {
    ch == '\0'
        || ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200B}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{061C}'
                | '\u{FEFF}'
        )
}

type WebViewMatcher = Rc<dyn Fn(&webkit6::WebView) -> bool>;

struct RegisteredDownloadWindow {
    window_id: u64,
    window: glib::WeakRef<adw::ApplicationWindow>,
    ui: DownloadsUiWeak,
    owns_webview: WebViewMatcher,
}

/// Process-wide coordinator that attaches a single `download-started` handler to
/// WebKitGTK's shared default [`webkit6::NetworkSession`] and routes each download
/// to exactly one live Normal window (preventing duplicate destination decisions
/// across multiple Normal windows).
#[derive(Clone, Default)]
pub struct NormalDownloadRouter {
    inner: Rc<RefCell<NormalDownloadRouterState>>,
}

#[derive(Default)]
struct NormalDownloadRouterState {
    attached_session: bool,
    windows: Vec<RegisteredDownloadWindow>,
}

/// Selects the single Normal window that should own an incoming download.
///
/// Priority:
/// 1. The live window whose tab (`WebView`) initiated the download.
/// 2. The currently active (focused) live Normal window.
/// 3. The most recently registered live Normal window.
pub fn select_download_target_window(
    originating_window_id: Option<u64>,
    active_window_id: Option<u64>,
    live_window_ids: &[u64],
) -> Option<u64> {
    if let Some(id) = originating_window_id
        && live_window_ids.contains(&id)
    {
        return Some(id);
    }
    if let Some(id) = active_window_id
        && live_window_ids.contains(&id)
    {
        return Some(id);
    }
    live_window_ids.last().copied()
}

impl NormalDownloadRouter {
    /// Creates a new empty router.
    pub fn new() -> Self {
        Self::default()
    }

    fn ensure_attached_to_default_session(&self) {
        let should_attach = {
            let mut st = self.inner.borrow_mut();
            if st.attached_session {
                false
            } else {
                st.attached_session = true;
                true
            }
        };
        if !should_attach {
            return;
        }

        let Some(session) = webkit6::NetworkSession::default() else {
            self.inner.borrow_mut().attached_session = false;
            tracing::warn!(
                "no default WebKit NetworkSession; normal downloads will not be tracked"
            );
            return;
        };

        let router_weak = Rc::downgrade(&self.inner);
        session.connect_download_started(move |_, download| {
            let Some(inner) = router_weak.upgrade() else {
                download.cancel();
                return;
            };
            let target_ui = {
                let mut st = inner.borrow_mut();
                st.windows.retain(|entry| {
                    entry.window.upgrade().is_some() && entry.ui.upgrade().is_some()
                });

                let source_view = download.web_view();
                let originating_id = source_view.as_ref().and_then(|view| {
                    st.windows
                        .iter()
                        .find(|entry| (entry.owns_webview)(view))
                        .map(|entry| entry.window_id)
                });
                let active_id = st
                    .windows
                    .iter()
                    .find(|entry| entry.window.upgrade().is_some_and(|w| w.is_active()))
                    .map(|entry| entry.window_id);
                let live_ids: Vec<u64> = st.windows.iter().map(|entry| entry.window_id).collect();

                select_download_target_window(originating_id, active_id, &live_ids).and_then(
                    |target_id| {
                        st.windows
                            .iter()
                            .find(|entry| entry.window_id == target_id)
                            .and_then(|entry| entry.ui.upgrade())
                    },
                )
            };

            if let Some(ui) = target_ui {
                attach_download(&ui, download);
            } else {
                download.cancel();
            }
        });
    }

    fn register_window(
        &self,
        window_id: u64,
        window: &adw::ApplicationWindow,
        ui: DownloadsUiWeak,
        owns_webview: WebViewMatcher,
    ) {
        self.ensure_attached_to_default_session();
        let mut st = self.inner.borrow_mut();
        st.windows
            .retain(|entry| entry.window_id != window_id && entry.window.upgrade().is_some());
        st.windows.push(RegisteredDownloadWindow {
            window_id,
            window: window.downgrade(),
            ui,
            owns_webview,
        });
    }

    /// Removes a closing/destroyed Normal window from download routing immediately.
    pub fn unregister_window(&self, window_id: u64) {
        self.inner
            .borrow_mut()
            .windows
            .retain(|entry| entry.window_id != window_id && entry.window.upgrade().is_some());
    }

    pub(crate) fn live_registered_count(&self) -> usize {
        self.inner.borrow().windows.len()
    }
}

struct PrivateSessionHook {
    session: glib::WeakRef<webkit6::NetworkSession>,
    handler_id: RefCell<Option<glib::SignalHandlerId>>,
}

/// Manages browser file downloads and exposes a compact header bar [`gtk4::MenuButton`]
/// with a progress popover.
#[derive(Clone)]
pub struct DownloadsManager {
    button: gtk4::MenuButton,
    entries: Rc<RefCell<Vec<DownloadEntry>>>,
    normal_registration: Option<(NormalDownloadRouter, u64)>,
    private_hook: Option<Rc<PrivateSessionHook>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DownloadStatus {
    Active,
    Cancelled,
    Failed,
    Complete,
}

struct DownloadEntry {
    row: gtk4::Box,
    status: Rc<Cell<DownloadStatus>>,
    download: glib::WeakRef<webkit6::Download>,
}

#[derive(Clone)]
struct DownloadsUi {
    button: gtk4::MenuButton,
    popover: gtk4::Popover,
    list_box: gtk4::Box,
    empty_label: gtk4::Label,
    clear_btn: gtk4::Button,
    entries: Rc<RefCell<Vec<DownloadEntry>>>,
    reserved_paths: Rc<RefCell<HashSet<PathBuf>>>,
    parent_weak: glib::WeakRef<adw::ApplicationWindow>,
}

#[derive(Clone)]
struct DownloadsUiWeak {
    button: glib::WeakRef<gtk4::MenuButton>,
    popover: glib::WeakRef<gtk4::Popover>,
    list_box: glib::WeakRef<gtk4::Box>,
    empty_label: glib::WeakRef<gtk4::Label>,
    clear_btn: glib::WeakRef<gtk4::Button>,
    entries: Weak<RefCell<Vec<DownloadEntry>>>,
    reserved_paths: Weak<RefCell<HashSet<PathBuf>>>,
    parent_weak: glib::WeakRef<adw::ApplicationWindow>,
}

/// Formats the tooltip and accessible name for the Downloads header button.
pub fn format_downloads_button_label(active: usize, failed: usize, total: usize) -> String {
    if active > 0 {
        format!("Downloads ({active} active)")
    } else if failed > 0 {
        format!("Downloads ({failed} failed)")
    } else if total > 0 {
        format!("Downloads ({total})")
    } else {
        "Downloads".to_owned()
    }
}

/// Formats a download error message with sensitive URL/credential components redacted.
pub fn format_download_failure_message(raw_message: &str) -> String {
    let safe = redact_error_for_log(raw_message, false);
    if safe.is_empty() {
        "Failed".to_owned()
    } else {
        format!("Failed: {safe}")
    }
}

impl DownloadsUi {
    fn downgrade(&self) -> DownloadsUiWeak {
        DownloadsUiWeak {
            button: self.button.downgrade(),
            popover: self.popover.downgrade(),
            list_box: self.list_box.downgrade(),
            empty_label: self.empty_label.downgrade(),
            clear_btn: self.clear_btn.downgrade(),
            entries: Rc::downgrade(&self.entries),
            reserved_paths: Rc::downgrade(&self.reserved_paths),
            parent_weak: self.parent_weak.clone(),
        }
    }

    fn active_count(&self) -> usize {
        self.entries
            .borrow()
            .iter()
            .filter(|entry| entry.status.get() == DownloadStatus::Active)
            .count()
    }

    fn prune_finished_entries(&self) {
        let mut entries = self.entries.borrow_mut();
        let mut finished_count = entries
            .iter()
            .filter(|e| e.status.get() != DownloadStatus::Active)
            .count();
        if finished_count <= MAX_FINISHED_DOWNLOADS {
            return;
        }
        entries.retain(|entry| {
            if finished_count > MAX_FINISHED_DOWNLOADS
                && entry.status.get() != DownloadStatus::Active
            {
                if entry.row.parent().is_some() {
                    self.list_box.remove(&entry.row);
                }
                finished_count -= 1;
                false
            } else {
                true
            }
        });
    }

    fn refresh_chrome(&self) {
        let entries = self.entries.borrow();
        let total = entries.len();
        let active = entries
            .iter()
            .filter(|entry| entry.status.get() == DownloadStatus::Active)
            .count();
        let failed = entries
            .iter()
            .filter(|entry| entry.status.get() == DownloadStatus::Failed)
            .count();
        let has_active = active > 0;
        let has_finished = total > active;

        let label = format_downloads_button_label(active, failed, total);
        self.button.set_tooltip_text(Some(&label));
        self.button
            .update_property(&[gtk4::accessible::Property::Label(&label)]);

        self.empty_label.set_visible(entries.is_empty());
        self.clear_btn.set_sensitive(has_finished);
        // Safari-style progressive disclosure: only show the Downloads toolbar icon
        // when there are active or un-cleared downloads.
        self.button.set_visible(!entries.is_empty());

        if has_active {
            self.button.add_css_class("accent");
        } else {
            self.button.remove_css_class("accent");
        }
    }
}

impl DownloadsUiWeak {
    fn upgrade(&self) -> Option<DownloadsUi> {
        Some(DownloadsUi {
            button: self.button.upgrade()?,
            popover: self.popover.upgrade()?,
            list_box: self.list_box.upgrade()?,
            empty_label: self.empty_label.upgrade()?,
            clear_btn: self.clear_btn.upgrade()?,
            entries: self.entries.upgrade()?,
            reserved_paths: self.reserved_paths.upgrade()?,
            parent_weak: self.parent_weak.clone(),
        })
    }
}

impl DownloadsManager {
    /// Creates a Downloads manager for a Normal window routed through the process-wide
    /// [`NormalDownloadRouter`] so multiple Normal windows never duplicate download handling.
    pub fn new_normal(
        parent_window: &adw::ApplicationWindow,
        window_id: u64,
        router: &NormalDownloadRouter,
        owns_webview: WebViewMatcher,
    ) -> Self {
        let (button, ui) = build_downloads_chrome(parent_window);
        let entries = Rc::clone(&ui.entries);
        router.register_window(window_id, parent_window, ui.downgrade(), owns_webview);
        Self {
            button,
            entries,
            normal_registration: Some((router.clone(), window_id)),
            private_hook: None,
        }
    }

    /// Creates an isolated Downloads manager attached solely to a Private window's
    /// ephemeral [`webkit6::NetworkSession`].
    pub fn new_private(
        parent_window: &adw::ApplicationWindow,
        ephemeral_session: &webkit6::NetworkSession,
    ) -> Self {
        let (button, ui) = build_downloads_chrome(parent_window);
        let entries = Rc::clone(&ui.entries);
        let ui_weak = ui.downgrade();
        let handler_id = ephemeral_session.connect_download_started(move |_, download| {
            let Some(ui) = ui_weak.upgrade() else {
                download.cancel();
                return;
            };
            attach_download(&ui, download);
        });
        Self {
            button,
            entries,
            normal_registration: None,
            private_hook: Some(Rc::new(PrivateSessionHook {
                session: ephemeral_session.downgrade(),
                handler_id: RefCell::new(Some(handler_id)),
            })),
        }
    }

    /// Cleans up download routing and signal handlers when the owning window closes.
    ///
    /// - Normal windows unregister from [`NormalDownloadRouter`] while allowing any
    ///   already-decided background download to finish cleanly without UI panics.
    /// - Private windows disconnect their ephemeral session handler and cancel any
    ///   in-flight private downloads so closing a Private window leaves no background transfer.
    pub fn cleanup_on_window_close(&self) {
        if let Some((router, window_id)) = &self.normal_registration {
            router.unregister_window(*window_id);
        }
        if let Some(hook) = &self.private_hook {
            if let (Some(session), Some(id)) =
                (hook.session.upgrade(), hook.handler_id.borrow_mut().take())
            {
                session.disconnect(id);
            }
            let active_downloads: Vec<webkit6::Download> = self
                .entries
                .borrow()
                .iter()
                .filter(|entry| entry.status.get() == DownloadStatus::Active)
                .filter_map(|entry| entry.download.upgrade())
                .collect();
            for dl in active_downloads {
                dl.cancel();
            }
        }
        self.entries.borrow_mut().clear();
    }

    /// Returns the compact header bar `MenuButton` (with `folder-download-symbolic`).
    pub fn button(&self) -> &gtk4::MenuButton {
        &self.button
    }
}

fn build_downloads_chrome(
    parent_window: &adw::ApplicationWindow,
) -> (gtk4::MenuButton, DownloadsUi) {
    let button = gtk4::MenuButton::new();
    button.set_icon_name("folder-download-symbolic");
    button.add_css_class("flat");
    button.set_visible(false);
    button.set_tooltip_text(Some("Downloads"));
    button.update_property(&[gtk4::accessible::Property::Label("Downloads")]);

    let popover = gtk4::Popover::new();
    popover.add_css_class("cavatina-downloads-popover");
    popover.set_width_request(320);

    let root_box = gtk4::Box::new(gtk4::Orientation::Vertical, 8);
    root_box.set_margin_top(10);
    root_box.set_margin_bottom(10);
    root_box.set_margin_start(10);
    root_box.set_margin_end(10);

    let header_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
    let title_label = gtk4::Label::new(Some("Downloads"));
    title_label.set_xalign(0.0);
    title_label.set_hexpand(true);
    title_label.add_css_class("heading");

    let clear_btn = gtk4::Button::with_label("Clear");
    clear_btn.add_css_class("flat");
    clear_btn.set_tooltip_text(Some("Clear finished downloads"));
    clear_btn.set_sensitive(false);

    header_row.append(&title_label);
    header_row.append(&clear_btn);
    root_box.append(&header_row);

    let list_box = gtk4::Box::new(gtk4::Orientation::Vertical, 6);
    let empty_label = gtk4::Label::new(Some("No downloads yet"));
    empty_label.add_css_class("dim-label");
    empty_label.set_margin_top(18);
    empty_label.set_margin_bottom(18);
    list_box.append(&empty_label);

    let scrolled = gtk4::ScrolledWindow::new();
    scrolled.set_max_content_height(300);
    scrolled.set_propagate_natural_height(true);
    scrolled.set_policy(gtk4::PolicyType::Never, gtk4::PolicyType::Automatic);
    scrolled.set_child(Some(&list_box));
    root_box.append(&scrolled);

    popover.set_child(Some(&root_box));
    button.set_popover(Some(&popover));

    let entries = Rc::new(RefCell::new(Vec::new()));
    let ui = DownloadsUi {
        button: button.clone(),
        popover,
        list_box,
        empty_label,
        clear_btn: clear_btn.clone(),
        entries,
        reserved_paths: Rc::new(RefCell::new(HashSet::new())),
        parent_weak: parent_window.downgrade(),
    };

    let ui_for_clear = ui.downgrade();
    clear_btn.connect_clicked(move |_| {
        let Some(ui) = ui_for_clear.upgrade() else {
            return;
        };
        {
            let mut entries = ui.entries.borrow_mut();
            entries.retain(|entry| {
                if entry.status.get() == DownloadStatus::Active {
                    true
                } else {
                    if entry.row.parent().is_some() {
                        ui.list_box.remove(&entry.row);
                    }
                    false
                }
            });
        }
        ui.refresh_chrome();
    });

    // Re-hide the Downloads toolbar icon when an empty popover opened from the menu closes.
    let ui_for_closed = ui.downgrade();
    ui.popover.connect_closed(move |_| {
        if let Some(ui) = ui_for_closed.upgrade() {
            ui.refresh_chrome();
        }
    });

    (button, ui)
}

/// Sanitizes a server-suggested download filename to prevent path traversal,
/// hidden dotfiles, control characters, and overlong names.
pub fn sanitize_filename(suggested: &str) -> String {
    let last_segment = suggested
        .rsplit(['/', '\\'])
        .find(|seg| !seg.is_empty())
        .unwrap_or("");

    let filtered: String = last_segment
        .chars()
        .filter(|ch| !is_unsafe_display_char(*ch))
        .collect();

    let mut trimmed = filtered.as_str();
    loop {
        let next = trimmed.trim().trim_start_matches('.').trim_end_matches('.');
        if next.len() == trimmed.len() {
            break;
        }
        trimmed = next;
    }

    if trimmed.is_empty() {
        return FALLBACK_FILENAME.to_string();
    }

    let mut result = trimmed.to_string();
    if result.len() > MAX_FILENAME_BYTES {
        // Preserve the final extension (e.g. `.txt`) when truncating so a server
        // cannot turn `payload_<long>.sh.txt` into an executable `.sh` file.
        let preserved_ext = Path::new(&result)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.len() <= 16)
            .map(ToOwned::to_owned);

        if let Some(ext) = preserved_ext {
            let suffix = format!(".{ext}");
            let stem_budget = MAX_FILENAME_BYTES.saturating_sub(suffix.len());
            if stem_budget > 0 {
                let raw_stem = &result[..result.len().saturating_sub(suffix.len())];
                let mut end = stem_budget.min(raw_stem.len());
                while end > 0 && !raw_stem.is_char_boundary(end) {
                    end -= 1;
                }
                let stem = raw_stem[..end].trim_end().trim_end_matches('.');
                if stem.is_empty() {
                    return FALLBACK_FILENAME.to_string();
                }
                return format!("{stem}{suffix}");
            }
        }

        let mut end = MAX_FILENAME_BYTES;
        while !result.is_char_boundary(end) {
            end -= 1;
        }
        result.truncate(end);
        let trimmed_end = result.trim_end().trim_end_matches('.');
        if trimmed_end.is_empty() {
            return FALLBACK_FILENAME.to_string();
        }
        result.truncate(trimmed_end.len());
    }

    result
}

/// Resolves a non-colliding destination path inside `dir` for `filename`,
/// appending ` ({n})` before the extension when needed.
#[cfg(test)]
pub fn unique_destination_path(dir: &Path, filename: &str) -> PathBuf {
    let empty = HashSet::new();
    unique_destination_path_with_reserved(dir, filename, &empty)
}

/// Resolves a non-colliding destination path inside `dir` for `filename`, avoiding
/// both existing filesystem entries and currently reserved in-flight destination paths.
pub fn unique_destination_path_with_reserved(
    dir: &Path,
    filename: &str,
    reserved: &HashSet<PathBuf>,
) -> PathBuf {
    let safe_name = if filename.is_empty() {
        FALLBACK_FILENAME
    } else {
        filename
    };

    let direct = dir.join(safe_name);
    if !path_occupied(&direct) && !reserved.contains(&direct) {
        return direct;
    }

    let path = Path::new(safe_name);
    let stem = path
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or(FALLBACK_FILENAME);
    let ext = path.extension().and_then(|e| e.to_str());

    for n in 1..MAX_UNIQUE_ATTEMPTS {
        let candidate_name = match ext {
            Some(ext) if !ext.is_empty() => format!("{stem} ({n}).{ext}"),
            _ => format!("{stem} ({n})"),
        };
        let candidate = dir.join(candidate_name);
        if !path_occupied(&candidate) && !reserved.contains(&candidate) {
            return candidate;
        }
    }

    let fallback_name = match ext {
        Some(ext) if !ext.is_empty() => format!("{stem} ({MAX_UNIQUE_ATTEMPTS}).{ext}"),
        _ => format!("{stem} ({MAX_UNIQUE_ATTEMPTS})"),
    };
    dir.join(fallback_name)
}

fn path_occupied(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

fn resolve_downloads_dir() -> PathBuf {
    if let Some(preferred) = UserDirs::new().and_then(|u| u.download_dir().map(Path::to_path_buf))
        && std::fs::create_dir_all(&preferred).is_ok()
    {
        return preferred;
    }

    let private_fallback = browser_core::Config::default_data_dir()
        .map(|d| d.join("downloads"))
        .unwrap_or_else(|_| std::env::temp_dir().join("cavatina-downloads"));
    if let Err(err) = std::fs::create_dir_all(&private_fallback) {
        let safe_err = redact_error_for_log(&err.to_string(), false);
        tracing::warn!(
            err = %safe_err,
            "failed to create private fallback downloads directory"
        );
    } else {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ =
                std::fs::set_permissions(&private_fallback, std::fs::Permissions::from_mode(0o700));
        }
    }
    private_fallback
}

/// Formats a byte count into a compact human-readable string (e.g. `14.2 MB`).
pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;

    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

/// Formats remaining seconds into a compact ETA string (e.g. `6s`, `2m 14s`, `1h 05m`).
pub fn format_eta(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem:02}s")
        }
    } else {
        let hours = secs / 3600;
        let mins = (secs % 3600) / 60;
        format!("{hours}h {mins:02}m")
    }
}

/// Builds a compact single-line download status string showing size, speed, and ETA.
pub fn format_download_status(received: u64, total: Option<u64>, bytes_per_sec: f64) -> String {
    let size_part = match total.filter(|&t| t > 0) {
        Some(t) => format!("{} / {}", format_bytes(received), format_bytes(t)),
        None => format_bytes(received),
    };

    if !bytes_per_sec.is_finite() || bytes_per_sec < 1.0 {
        return size_part;
    }

    let speed_part = format!("{}/s", format_bytes(bytes_per_sec as u64));

    if let Some(t) = total.filter(|&t| t > received) {
        let remaining_secs = ((t - received) as f64 / bytes_per_sec).ceil().max(1.0) as u64;
        format!(
            "{size_part} · {speed_part} · {} left",
            format_eta(remaining_secs)
        )
    } else {
        format!("{size_part} · {speed_part}")
    }
}

struct SpeedTracker {
    started_at: Instant,
    last_sample: Instant,
    last_bytes: u64,
    smoothed_bps: f64,
}

impl SpeedTracker {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            started_at: now,
            last_sample: now,
            last_bytes: 0,
            smoothed_bps: 0.0,
        }
    }

    /// Updates speed EMA when the refresh interval has elapsed; returns `Some(bps)` when UI should refresh.
    fn sample(&mut self, received: u64) -> Option<f64> {
        let now = Instant::now();
        let dt = now.duration_since(self.last_sample);
        if dt < STATS_REFRESH_INTERVAL {
            return None;
        }
        let delta_bytes = received.saturating_sub(self.last_bytes);
        let instant_bps = delta_bytes as f64 / dt.as_secs_f64();
        self.smoothed_bps = if self.smoothed_bps <= 0.0 {
            let total_dt = now.duration_since(self.started_at).as_secs_f64().max(0.05);
            (received as f64 / total_dt).max(instant_bps)
        } else {
            self.smoothed_bps * 0.7 + instant_bps * 0.3
        };
        self.last_sample = now;
        self.last_bytes = received;
        Some(self.smoothed_bps)
    }
}

fn attach_download(ui: &DownloadsUi, download: &webkit6::Download) {
    let ui_weak = ui.downgrade();
    let row_created = Rc::new(Cell::new(false));

    download.connect_decide_destination(move |dl, suggested| {
        if row_created.replace(true) {
            return true;
        }
        let Some(ui) = ui_weak.upgrade() else {
            dl.cancel();
            return true;
        };
        if ui.active_count() >= MAX_ACTIVE_DOWNLOADS {
            tracing::warn!(
                limit = MAX_ACTIVE_DOWNLOADS,
                "cancelled download exceeding concurrent download cap"
            );
            dl.cancel();
            return true;
        }

        let dir = resolve_downloads_dir();
        let safe_name = sanitize_filename(suggested);
        let dest = {
            let mut reserved = ui.reserved_paths.borrow_mut();
            let candidate = unique_destination_path_with_reserved(&dir, &safe_name, &reserved);
            reserved.insert(candidate.clone());
            candidate
        };
        dl.set_allow_overwrite(false);
        dl.set_destination(&dest.to_string_lossy());
        add_download_row(&ui, dl, &safe_name, &dest);
        true
    });
}

fn remove_cancel_button(
    top_row_weak: &glib::WeakRef<gtk4::Box>,
    cancel_weak: &glib::WeakRef<gtk4::Button>,
) {
    if let (Some(top), Some(cancel)) = (
        top_row_weak.upgrade(),
        cancel_weak.upgrade().filter(|btn| btn.parent().is_some()),
    ) {
        top.remove(&cancel);
    }
}

fn add_download_row(ui: &DownloadsUi, dl: &webkit6::Download, filename: &str, dest: &Path) {
    let row = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
    row.set_margin_top(4);
    row.set_margin_bottom(4);
    row.set_margin_start(4);
    row.set_margin_end(4);

    let top_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);

    let name_label = gtk4::Label::new(Some(filename));
    name_label.set_ellipsize(gtk4::pango::EllipsizeMode::Middle);
    name_label.set_xalign(0.0);
    name_label.set_hexpand(true);
    name_label.set_tooltip_text(Some(&dest.to_string_lossy()));

    let cancel_btn = gtk4::Button::from_icon_name("process-stop-symbolic");
    cancel_btn.add_css_class("flat");
    cancel_btn.set_tooltip_text(Some("Cancel download"));
    cancel_btn.update_property(&[gtk4::accessible::Property::Label("Cancel download")]);
    cancel_btn.set_valign(gtk4::Align::Center);

    let open_btn = gtk4::Button::from_icon_name("folder-open-symbolic");
    open_btn.add_css_class("flat");
    open_btn.set_tooltip_text(Some("Open containing folder"));
    open_btn.update_property(&[gtk4::accessible::Property::Label("Open containing folder")]);
    open_btn.set_valign(gtk4::Align::Center);
    open_btn.set_visible(false);

    top_row.append(&name_label);
    top_row.append(&cancel_btn);
    top_row.append(&open_btn);

    let progress = gtk4::ProgressBar::new();
    progress.set_hexpand(true);

    let status_label = gtk4::Label::new(Some("Downloading…"));
    status_label.set_xalign(0.0);
    status_label.add_css_class("dim-label");
    status_label.add_css_class("caption");
    status_label.set_ellipsize(gtk4::pango::EllipsizeMode::End);

    row.append(&top_row);
    row.append(&progress);
    row.append(&status_label);

    let status = Rc::new(Cell::new(DownloadStatus::Active));
    ui.list_box.prepend(&row);
    ui.entries.borrow_mut().push(DownloadEntry {
        row,
        status: Rc::clone(&status),
        download: dl.downgrade(),
    });
    ui.refresh_chrome();

    if ui.button.is_mapped() && ui.parent_weak.upgrade().is_some_and(|w| w.is_active()) {
        ui.popover.popup();
    }

    let dl_weak = dl.downgrade();
    cancel_btn.connect_clicked(move |_| {
        if let Some(dl) = dl_weak.upgrade() {
            dl.cancel();
        }
    });

    let dest_path = dest.to_path_buf();
    let parent_weak = ui.parent_weak.clone();
    open_btn.connect_clicked(move |_| {
        let file = gtk4::gio::File::for_path(&dest_path);
        let launcher = gtk4::FileLauncher::new(Some(&file));
        let parent = parent_weak.upgrade();
        launcher.open_containing_folder(parent.as_ref(), gtk4::gio::Cancellable::NONE, |res| {
            if let Err(err) = res {
                let safe_err = redact_error_for_log(&err.to_string(), false);
                tracing::warn!(err = %safe_err, "failed to open containing folder");
            }
        });
    });

    let progress_weak = progress.downgrade();
    dl.connect_estimated_progress_notify(move |dl| {
        if let Some(bar) = progress_weak.upgrade() {
            bar.set_fraction(dl.estimated_progress().clamp(0.0, 1.0));
        }
    });

    {
        let tracker = Rc::new(RefCell::new(SpeedTracker::new()));
        let status_for_stats = Rc::clone(&status);
        let status_label_weak = status_label.downgrade();
        let progress_weak = progress.downgrade();
        dl.connect_received_data(move |dl, _| {
            if status_for_stats.get() != DownloadStatus::Active {
                return;
            }
            let received = dl.received_data_length();
            let Some(bps) = tracker.borrow_mut().sample(received) else {
                return;
            };
            let total = dl
                .response()
                .map(|r| r.content_length())
                .filter(|&len| len > 0);
            if total.is_none()
                && let Some(bar) = progress_weak.upgrade()
            {
                bar.pulse();
            }
            if let Some(lbl) = status_label_weak.upgrade() {
                lbl.set_text(&format_download_status(received, total, bps));
            }
        });
    }

    let status_for_fail = Rc::clone(&status);
    let status_label_weak = status_label.downgrade();
    let cancel_weak = cancel_btn.downgrade();
    let top_row_weak = top_row.downgrade();
    let ui_weak_fail = ui.downgrade();
    let dest_for_fail = dest.to_path_buf();
    dl.connect_failed(move |_, err| {
        if err.matches(webkit6::DownloadError::CancelledByUser) {
            status_for_fail.set(DownloadStatus::Cancelled);
            if let Some(lbl) = status_label_weak.upgrade() {
                lbl.set_text("Cancelled");
            }
        } else {
            status_for_fail.set(DownloadStatus::Failed);
            if let Some(lbl) = status_label_weak.upgrade() {
                lbl.add_css_class("error");
                lbl.set_text(&format_download_failure_message(err.message()));
            }
        }
        remove_cancel_button(&top_row_weak, &cancel_weak);
        if let Some(ui) = ui_weak_fail.upgrade() {
            ui.reserved_paths.borrow_mut().remove(&dest_for_fail);
            ui.prune_finished_entries();
            ui.refresh_chrome();
        }
    });

    let status_for_done = Rc::clone(&status);
    let status_label_weak = status_label.downgrade();
    let progress_weak = progress.downgrade();
    let cancel_weak = cancel_btn.downgrade();
    let open_weak = open_btn.downgrade();
    let top_row_weak = top_row.downgrade();
    let ui_weak_done = ui.downgrade();
    let dest_for_done = dest.to_path_buf();
    dl.connect_finished(move |dl| {
        remove_cancel_button(&top_row_weak, &cancel_weak);
        if status_for_done.get() == DownloadStatus::Active {
            status_for_done.set(DownloadStatus::Complete);
            if let Some(bar) = progress_weak.upgrade() {
                bar.set_fraction(1.0);
            }
            if let Some(lbl) = status_label_weak.upgrade() {
                let bytes = dl.received_data_length();
                if bytes > 0 {
                    lbl.set_text(&format!("{} · Complete", format_bytes(bytes)));
                } else {
                    lbl.set_text("Complete");
                }
            }
            if let Some(open) = open_weak.upgrade() {
                open.set_visible(true);
            }
        }
        if let Some(ui) = ui_weak_done.upgrade() {
            ui.reserved_paths.borrow_mut().remove(&dest_for_done);
            ui.prune_finished_entries();
            ui.refresh_chrome();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static TEST_COUNTER: AtomicU64 = AtomicU64::new(0);

    fn create_temp_test_dir() -> Result<PathBuf, Box<dyn std::error::Error>> {
        let seq = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "cavatina-downloads-test-{}-{seq}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    #[test]
    fn sanitize_filename_preserves_extension_on_truncation_and_strips_trailing_dots() {
        let overlong = format!("{}.sh.txt", "a".repeat(MAX_FILENAME_BYTES + 20));
        let sanitized = sanitize_filename(&overlong);
        assert!(sanitized.len() <= MAX_FILENAME_BYTES);
        assert!(
            sanitized.ends_with(".txt"),
            "lost safe extension: {sanitized}"
        );
        assert!(
            !sanitized.ends_with(".sh"),
            "flipped extension to .sh: {sanitized}"
        );

        assert_eq!(sanitize_filename("report.pdf..."), "report.pdf");
        assert_eq!(
            sanitize_filename("foo\u{2028}bar\u{200B}.txt"),
            "foobar.txt"
        );
    }

    #[test]
    fn unique_destination_path_respects_reserved_inflight_paths()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = create_temp_test_dir()?;
        let mut reserved = HashSet::new();
        let first = unique_destination_path_with_reserved(&dir, "archive.tar.gz", &reserved);
        reserved.insert(first.clone());
        let second = unique_destination_path_with_reserved(&dir, "archive.tar.gz", &reserved);
        assert_ne!(first, second);
        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn select_download_target_window_routes_to_single_predictable_window() {
        // 1. Originating window takes priority even when another window is active.
        assert_eq!(
            select_download_target_window(Some(1), Some(2), &[1, 2]),
            Some(1)
        );
        // 2. If originating window closed, fall back to active window.
        assert_eq!(
            select_download_target_window(Some(1), Some(2), &[2, 3]),
            Some(2)
        );
        // 3. If neither originating nor active is known/live, fall back to most recent live window.
        assert_eq!(
            select_download_target_window(None, None, &[10, 20]),
            Some(20)
        );
        // 4. When no live normal windows remain, return None (download gets cancelled).
        assert_eq!(select_download_target_window(Some(1), Some(2), &[]), None);
    }

    #[test]
    fn format_downloads_button_label_tracks_active_failed_and_total_counts() {
        assert_eq!(format_downloads_button_label(0, 0, 0), "Downloads");
        assert_eq!(
            format_downloads_button_label(2, 1, 5),
            "Downloads (2 active)"
        );
        assert_eq!(
            format_downloads_button_label(0, 1, 3),
            "Downloads (1 failed)"
        );
        assert_eq!(format_downloads_button_label(0, 0, 4), "Downloads (4)");
    }

    #[test]
    fn format_download_failure_message_redacts_sensitive_urls() {
        let msg = format_download_failure_message(
            "failed GET https://alice:secret@files.example.com/private.zip?token=abc",
        );
        assert!(msg.starts_with("Failed: "));
        assert!(!msg.contains("alice"));
        assert!(!msg.contains("secret"));
        assert!(!msg.contains("token=abc"));
        assert_eq!(format_download_failure_message(""), "Failed");
    }

    #[test]
    fn normal_download_router_starts_empty_and_unregister_is_idempotent() {
        let router = NormalDownloadRouter::new();
        assert_eq!(router.live_registered_count(), 0);
        router.unregister_window(42);
        assert_eq!(router.live_registered_count(), 0);
    }

    #[test]
    fn sanitize_filename_handles_traversal_and_hidden_files() {
        assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
        assert_eq!(sanitize_filename("C:\\evil\\file.exe"), "file.exe");
        assert_eq!(sanitize_filename(".bashrc"), "bashrc");
        assert_eq!(sanitize_filename("..."), "download");
        assert_eq!(sanitize_filename(""), "download");
        assert_eq!(sanitize_filename("archive.tar.gz"), "archive.tar.gz");
    }

    #[test]
    fn sanitize_filename_strips_control_chars_and_caps_length() {
        assert_eq!(
            sanitize_filename("dir/\0\x1f  ..secret.txt  "),
            "secret.txt"
        );
        // Unicode BiDi Right-to-Left Override (U+202E) spoofing must be stripped.
        assert_eq!(
            sanitize_filename("invoice_\u{202E}fdp.sh"),
            "invoice_fdp.sh"
        );
        assert_eq!(
            sanitize_filename("\u{FEFF}\u{2066}report.pdf\u{2069}"),
            "report.pdf"
        );

        let long_ascii = "a".repeat(250);
        let sanitized = sanitize_filename(&long_ascii);
        assert_eq!(sanitized.len(), MAX_FILENAME_BYTES);

        let long_utf8 = "é".repeat(120);
        let sanitized_utf8 = sanitize_filename(&long_utf8);
        assert!(sanitized_utf8.len() <= MAX_FILENAME_BYTES);
        assert!(std::str::from_utf8(sanitized_utf8.as_bytes()).is_ok());
    }

    #[test]
    fn unique_destination_path_deduplicates_existing_files()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = create_temp_test_dir()?;

        let first = unique_destination_path(&dir, "report.pdf");
        assert_eq!(first, dir.join("report.pdf"));
        std::fs::write(&first, b"first")?;

        let second = unique_destination_path(&dir, "report.pdf");
        assert_eq!(second, dir.join("report (1).pdf"));
        std::fs::write(&second, b"second")?;

        let third = unique_destination_path(&dir, "report.pdf");
        assert_eq!(third, dir.join("report (2).pdf"));

        let no_ext_first = unique_destination_path(&dir, "README");
        assert_eq!(no_ext_first, dir.join("README"));
        std::fs::write(&no_ext_first, b"readme")?;

        let no_ext_second = unique_destination_path(&dir, "README");
        assert_eq!(no_ext_second, dir.join("README (1)"));

        let _ = std::fs::remove_dir_all(&dir);
        Ok(())
    }

    #[test]
    fn format_bytes_and_eta_are_compact_and_readable() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(15 * 1024 * 1024), "15.0 MB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GB");

        assert_eq!(format_eta(6), "6s");
        assert_eq!(format_eta(60), "1m");
        assert_eq!(format_eta(134), "2m 14s");
        assert_eq!(format_eta(3900), "1h 05m");
    }

    #[test]
    fn format_download_status_handles_known_and_unknown_totals() {
        let with_total = format_download_status(
            10 * 1024 * 1024,
            Some(40 * 1024 * 1024),
            5.0 * 1024.0 * 1024.0,
        );
        assert_eq!(with_total, "10.0 MB / 40.0 MB · 5.0 MB/s · 6s left");

        let unknown_total = format_download_status(10 * 1024 * 1024, None, 2.0 * 1024.0 * 1024.0);
        assert_eq!(unknown_total, "10.0 MB · 2.0 MB/s");

        let zero_speed = format_download_status(1024, Some(2048), 0.0);
        assert_eq!(zero_speed, "1.0 KB / 2.0 KB");
    }
}
