use std::cell::{Cell, RefCell};
use std::rc::Rc;

use browser_core::{Bookmark, HistoryEntry, Storage, redact_error_for_log};
use gtk4::prelude::*;

const HISTORY_PRELOAD_LIMIT: usize = 200;
const MAX_PANEL_ITEMS: usize = 200;
const PANEL_WIDTH_PX: i32 = 290;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PanelMode {
    Bookmarks,
    History,
}

/// Returns `true` only for valid `http://` or `https://` URLs with a non-empty host.
pub fn is_safe_panel_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

fn is_unsafe_panel_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{202A}'..='\u{202E}'
                | '\u{2066}'..='\u{2069}'
                | '\u{200E}'
                | '\u{200F}'
                | '\u{061C}'
                | '\u{FEFF}'
        )
}

/// Strips control characters and Unicode BiDi/BOM overrides from panel display text.
pub fn sanitize_panel_text(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_panel_char(*ch))
        .collect()
}

/// Filters `items` by case-insensitive substring match against title or URL,
/// returning matching indices up to `limit`.
///
/// When `query.trim().is_empty()`, returns `0..items.len().min(limit)`.
pub fn filter_panel_items<T>(
    query: &str,
    items: &[T],
    title_fn: impl Fn(&T) -> &str,
    url_fn: impl Fn(&T) -> &str,
    limit: usize,
) -> Vec<usize> {
    if limit == 0 {
        return Vec::new();
    }

    let trimmed = query.trim();
    if trimmed.is_empty() {
        return (0..items.len().min(limit)).collect();
    }

    let needle = trimmed.to_lowercase();
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| {
            title_fn(item).to_lowercase().contains(&needle)
                || url_fn(item).to_lowercase().contains(&needle)
        })
        .map(|(idx, _)| idx)
        .take(limit)
        .collect()
}

struct SidePanelInner {
    root: gtk4::Box,
    history_btn: gtk4::ToggleButton,
    search_entry: gtk4::SearchEntry,
    list_box: gtk4::ListBox,
    placeholder_label: gtk4::Label,
    scrolled: gtk4::ScrolledWindow,
    clear_history_btn: gtk4::Button,
    storage: Rc<Storage>,
    is_private: bool,
    mode: Cell<PanelMode>,
    bookmarks: RefCell<Vec<Bookmark>>,
    history: RefCell<Vec<HistoryEntry>>,
    displayed_urls: RefCell<Vec<String>>,
    on_open_url: Rc<dyn Fn(String)>,
    on_close: Rc<dyn Fn()>,
    on_clear_history: Rc<dyn Fn() -> browser_core::Result<usize>>,
}

/// Classic Opera `F4` collapsible side panel for Bookmarks and History.
#[derive(Clone)]
pub struct SidePanel {
    inner: Rc<SidePanelInner>,
}

impl SidePanel {
    /// Creates a new [`SidePanel`] backed by `storage`.
    ///
    /// When `is_private` is `true`, the History tab is hidden and history queries are skipped.
    pub fn new(
        storage: Rc<Storage>,
        is_private: bool,
        on_open_url: Rc<dyn Fn(String)>,
        on_close: Rc<dyn Fn()>,
        on_clear_history: Rc<dyn Fn() -> browser_core::Result<usize>>,
    ) -> Self {
        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);
        root.set_width_request(PANEL_WIDTH_PX);
        root.add_css_class("cavatina-side-panel");

        let header = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        header.set_margin_top(10);
        header.set_margin_bottom(10);
        header.set_margin_start(12);
        header.set_margin_end(12);

        let bookmarks_btn = gtk4::ToggleButton::with_label("Bookmarks");
        bookmarks_btn.add_css_class("flat");
        bookmarks_btn.set_active(true);

        let history_btn = gtk4::ToggleButton::with_label("History");
        history_btn.add_css_class("flat");
        history_btn.set_group(Some(&bookmarks_btn));
        if is_private {
            history_btn.set_visible(false);
        }

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);

        let close_btn = gtk4::Button::from_icon_name("window-close-symbolic");
        close_btn.add_css_class("flat");
        close_btn.set_tooltip_text(Some("Close Side Panel (F4)"));
        close_btn.update_property(&[gtk4::accessible::Property::Label("Close Side Panel")]);

        header.append(&bookmarks_btn);
        header.append(&history_btn);
        header.append(&spacer);
        header.append(&close_btn);

        let search_entry = gtk4::SearchEntry::builder()
            .placeholder_text("Filter…")
            .build();
        search_entry.update_property(&[gtk4::accessible::Property::Label(
            "Filter bookmarks and history",
        )]);
        search_entry.set_margin_top(0);
        search_entry.set_margin_end(12);
        search_entry.set_margin_bottom(8);
        search_entry.set_margin_start(12);

        let separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);

        let list_box = gtk4::ListBox::new();
        list_box.set_selection_mode(gtk4::SelectionMode::None);
        list_box.add_css_class("navigation-sidebar");

        let placeholder_label = gtk4::Label::new(Some("No bookmarks yet"));
        placeholder_label.add_css_class("dim-label");
        placeholder_label.set_margin_top(24);
        placeholder_label.set_margin_bottom(24);
        placeholder_label.set_margin_start(12);
        placeholder_label.set_margin_end(12);
        list_box.set_placeholder(Some(&placeholder_label));

        let scrolled = gtk4::ScrolledWindow::builder()
            .vexpand(true)
            .hscrollbar_policy(gtk4::PolicyType::Never)
            .child(&list_box)
            .build();

        let clear_history_btn = gtk4::Button::with_label("Clear All History");
        clear_history_btn.add_css_class("flat");
        clear_history_btn.add_css_class("destructive-action");
        clear_history_btn.set_margin_top(6);
        clear_history_btn.set_margin_bottom(8);
        clear_history_btn.set_margin_start(12);
        clear_history_btn.set_margin_end(12);
        clear_history_btn.set_visible(false);

        root.append(&header);
        root.append(&search_entry);
        root.append(&separator);
        root.append(&scrolled);
        root.append(&clear_history_btn);

        let inner = Rc::new(SidePanelInner {
            root,
            history_btn: history_btn.clone(),
            search_entry: search_entry.clone(),
            list_box: list_box.clone(),
            placeholder_label,
            scrolled,
            clear_history_btn: clear_history_btn.clone(),
            storage,
            is_private,
            mode: Cell::new(PanelMode::Bookmarks),
            bookmarks: RefCell::new(Vec::new()),
            history: RefCell::new(Vec::new()),
            displayed_urls: RefCell::new(Vec::new()),
            on_open_url,
            on_close,
            on_clear_history,
        });

        let weak = Rc::downgrade(&inner);
        clear_history_btn.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.is_private {
                return;
            }
            let weak_confirm = Rc::downgrade(&inner);
            crate::prefs_ui::confirm_destructive_action(
                &inner.root,
                "Clear all browsing history?",
                "This removes all saved visit history and session snapshots. Open tabs stay open.",
                "Clear History",
                move || {
                    let Some(inner) = weak_confirm.upgrade() else {
                        return;
                    };
                    if let Err(err) = (inner.on_clear_history)() {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(err = %safe_err, "failed to clear history from side panel");
                    }
                    Self { inner }.refresh();
                },
            );
        });

        let weak = Rc::downgrade(&inner);
        bookmarks_btn.connect_toggled(move |btn| {
            if !btn.is_active() {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                inner.mode.set(PanelMode::Bookmarks);
                Self { inner }.refresh();
            }
        });

        let weak = Rc::downgrade(&inner);
        history_btn.connect_toggled(move |btn| {
            if !btn.is_active() {
                return;
            }
            if let Some(inner) = weak.upgrade() {
                if inner.is_private {
                    inner.mode.set(PanelMode::Bookmarks);
                } else {
                    inner.mode.set(PanelMode::History);
                }
                Self { inner }.refresh();
            }
        });

        let weak = Rc::downgrade(&inner);
        close_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                (inner.on_close)();
            }
        });

        let weak = Rc::downgrade(&inner);
        search_entry.connect_search_changed(move |_| {
            if let Some(inner) = weak.upgrade() {
                Self { inner }.render_rows();
            }
        });

        let weak = Rc::downgrade(&inner);
        list_box.connect_row_activated(move |_, row| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let url = usize::try_from(row.index())
                .ok()
                .and_then(|idx| inner.displayed_urls.borrow().get(idx).cloned());
            if let Some(url) = url {
                (inner.on_open_url)(url);
            }
        });

        let panel = Self { inner };
        panel.refresh();
        panel
    }

    /// Returns the root [`gtk4::Box`] widget for embedding in the browser window.
    pub fn widget(&self) -> &gtk4::Box {
        &self.inner.root
    }

    /// Reloads bookmarks/history from storage and re-renders the current tab and filter.
    pub fn refresh(&self) {
        match self.inner.storage.list_bookmarks() {
            Ok(items) => {
                let safe: Vec<Bookmark> = items
                    .into_iter()
                    .filter(|bm| is_safe_panel_url(&bm.url))
                    .collect();
                *self.inner.bookmarks.borrow_mut() = safe;
            }
            Err(err) => {
                let safe_err = redact_error_for_log(&err.to_string(), self.inner.is_private);
                tracing::warn!(err = %safe_err, "failed to load bookmarks for side panel");
                self.inner.bookmarks.borrow_mut().clear();
            }
        }

        if self.inner.is_private {
            self.inner.history.borrow_mut().clear();
        } else {
            match self.inner.storage.search_history("", HISTORY_PRELOAD_LIMIT) {
                Ok(items) => {
                    let safe: Vec<HistoryEntry> = items
                        .into_iter()
                        .filter(|entry| is_safe_panel_url(&entry.url))
                        .collect();
                    *self.inner.history.borrow_mut() = safe;
                }
                Err(err) => {
                    let safe_err = redact_error_for_log(&err.to_string(), false);
                    tracing::warn!(err = %safe_err, "failed to load history for side panel");
                    self.inner.history.borrow_mut().clear();
                }
            }
        }

        self.render_rows();
    }

    /// Focuses the side panel's filter search entry.
    pub fn focus_search(&self) {
        self.inner.search_entry.grab_focus();
    }

    /// Switches the side panel to the History tab (no-op in Private windows) and refreshes.
    pub fn select_history(&self) {
        if self.inner.is_private {
            return;
        }
        self.inner.mode.set(PanelMode::History);
        self.inner.history_btn.set_active(true);
        self.refresh();
    }

    fn render_rows(&self) {
        while let Some(row) = self.inner.list_box.row_at_index(0) {
            self.inner.list_box.remove(&row);
        }

        let query = self.inner.search_entry.text();
        let mode = if self.inner.is_private {
            PanelMode::Bookmarks
        } else {
            self.inner.mode.get()
        };

        let mut urls = Vec::new();
        match mode {
            PanelMode::Bookmarks => {
                let bookmarks = self.inner.bookmarks.borrow();
                let indices = filter_panel_items(
                    &query,
                    &bookmarks,
                    |bm| &bm.title,
                    |bm| &bm.url,
                    MAX_PANEL_ITEMS,
                );
                for idx in indices {
                    let bm = &bookmarks[idx];
                    urls.push(bm.url.clone());
                    let row = self.build_bookmark_row(bm);
                    self.inner.list_box.append(&row);
                }
                let empty_msg = if query.trim().is_empty() {
                    "No bookmarks yet"
                } else {
                    "No matching bookmarks"
                };
                self.inner.placeholder_label.set_text(empty_msg);
                self.inner.clear_history_btn.set_visible(false);
            }
            PanelMode::History => {
                let history = self.inner.history.borrow();
                let indices = filter_panel_items(
                    &query,
                    &history,
                    |entry| &entry.title,
                    |entry| &entry.url,
                    MAX_PANEL_ITEMS,
                );
                for idx in indices {
                    let entry = &history[idx];
                    urls.push(entry.url.clone());
                    let row = self.build_history_row(entry);
                    self.inner.list_box.append(&row);
                }
                let empty_msg = if query.trim().is_empty() {
                    "No history yet"
                } else {
                    "No matching history"
                };
                self.inner.placeholder_label.set_text(empty_msg);
                self.inner
                    .clear_history_btn
                    .set_visible(!self.inner.is_private && !history.is_empty());
            }
        }

        *self.inner.displayed_urls.borrow_mut() = urls;
        self.inner.scrolled.vadjustment().set_value(0.0);
    }

    fn build_bookmark_row(&self, bookmark: &Bookmark) -> gtk4::ListBoxRow {
        let row = gtk4::ListBoxRow::new();

        let hbox = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(8)
            .build();

        let text_box = build_entry_text_box(&bookmark.title, &bookmark.url, bookmark.is_speed_dial);

        let remove_btn = gtk4::Button::from_icon_name("user-trash-symbolic");
        remove_btn.add_css_class("flat");
        remove_btn.set_valign(gtk4::Align::Center);
        remove_btn.set_tooltip_text(Some("Remove bookmark"));

        let bookmark_id = bookmark.id;
        let weak = Rc::downgrade(&self.inner);
        remove_btn.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if let Err(err) = inner.storage.delete_bookmark(bookmark_id) {
                let safe_err = redact_error_for_log(&err.to_string(), inner.is_private);
                tracing::warn!(err = %safe_err, bookmark_id, "failed to remove bookmark from side panel");
            }
            Self { inner }.refresh();
        });

        hbox.append(&text_box);
        hbox.append(&remove_btn);
        row.set_child(Some(&hbox));
        row
    }

    fn build_history_row(&self, entry: &HistoryEntry) -> gtk4::ListBoxRow {
        let row = gtk4::ListBoxRow::new();

        let hbox = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(8)
            .build();

        let text_box = build_entry_text_box(&entry.title, &entry.url, false);

        let remove_btn = gtk4::Button::from_icon_name("user-trash-symbolic");
        remove_btn.add_css_class("flat");
        remove_btn.set_valign(gtk4::Align::Center);
        remove_btn.set_tooltip_text(Some("Remove from history"));

        let entry_id = entry.id;
        let weak = Rc::downgrade(&self.inner);
        remove_btn.connect_clicked(move |_| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if let Err(err) = inner.storage.delete_history_entry(entry_id) {
                let safe_err = redact_error_for_log(&err.to_string(), inner.is_private);
                tracing::warn!(err = %safe_err, entry_id, "failed to remove history entry from side panel");
            }
            Self { inner }.refresh();
        });

        hbox.append(&text_box);
        hbox.append(&remove_btn);
        row.set_child(Some(&hbox));
        row
    }
}

fn build_entry_text_box(raw_title: &str, raw_url: &str, show_speed_dial_star: bool) -> gtk4::Box {
    let clean_url = sanitize_panel_text(raw_url);
    let clean_title = sanitize_panel_text(raw_title);
    let display_title = if clean_title.trim().is_empty() {
        clean_url.clone()
    } else {
        clean_title
    };

    let text_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .valign(gtk4::Align::Center)
        .build();

    let title_row = gtk4::Box::new(gtk4::Orientation::Horizontal, 4);

    let title_label = gtk4::Label::builder()
        .label(&display_title)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .xalign(0.0)
        .hexpand(true)
        .build();
    title_label.add_css_class("heading");
    title_row.append(&title_label);

    if show_speed_dial_star {
        let star = gtk4::Image::from_icon_name("starred-symbolic");
        star.set_pixel_size(12);
        star.set_valign(gtk4::Align::Center);
        star.add_css_class("dim-label");
        star.set_tooltip_text(Some("Speed Dial"));
        title_row.append(&star);
    }

    let url_label = gtk4::Label::builder()
        .label(&clean_url)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .xalign(0.0)
        .hexpand(true)
        .build();
    url_label.add_css_class("dim-label");
    url_label.add_css_class("caption");

    text_box.append(&title_row);
    text_box.append(&url_label);
    text_box
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestItem {
        title: &'static str,
        url: &'static str,
    }

    #[test]
    fn test_is_safe_panel_url() {
        assert!(is_safe_panel_url("http://example.com"));
        assert!(is_safe_panel_url("https://example.com/path?q=1#frag"));
        assert!(is_safe_panel_url("http://localhost:8080"));

        assert!(!is_safe_panel_url("javascript:alert(1)"));
        assert!(!is_safe_panel_url("file:///etc/passwd"));
        assert!(!is_safe_panel_url("data:text/html,<h1>Hi</h1>"));
        assert!(!is_safe_panel_url("cavatina://speeddial"));
        assert!(!is_safe_panel_url("about:blank"));
        assert!(!is_safe_panel_url("https://"));
        assert!(!is_safe_panel_url(""));
    }

    #[test]
    fn test_sanitize_panel_text() {
        let dirty = "Hello\u{202E}World\u{2066}!\u{200E}\u{200F}\u{061C}\u{FEFF}\n\r\t\x00\x1b";
        assert_eq!(sanitize_panel_text(dirty), "HelloWorld!");

        let clean = "Cavatina — Rust & GTK4";
        assert_eq!(sanitize_panel_text(clean), clean);
    }

    #[test]
    fn test_filter_panel_items() {
        let items = vec![
            TestItem {
                title: "Rust Language",
                url: "https://www.rust-lang.org",
            },
            TestItem {
                title: "Docs.rs",
                url: "https://docs.rs/gtk4",
            },
            TestItem {
                title: "GitHub",
                url: "https://github.com/titanmaru/cavatina",
            },
            TestItem {
                title: "Crates.io",
                url: "https://crates.io",
            },
        ];

        assert_eq!(
            filter_panel_items("", &items, |i| i.title, |i| i.url, 10),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            filter_panel_items("   ", &items, |i| i.title, |i| i.url, 2),
            vec![0, 1]
        );
        assert_eq!(
            filter_panel_items("GTK4", &items, |i| i.title, |i| i.url, 10),
            vec![1]
        );
        assert_eq!(
            filter_panel_items("rust", &items, |i| i.title, |i| i.url, 10),
            vec![0]
        );
        assert_eq!(
            filter_panel_items("https://", &items, |i| i.title, |i| i.url, 2),
            vec![0, 1]
        );
        assert_eq!(
            filter_panel_items("rust", &items, |i| i.title, |i| i.url, 0),
            Vec::<usize>::new()
        );
    }
}
