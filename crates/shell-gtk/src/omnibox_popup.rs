use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

use browser_core::omnibox::{OmniboxSuggestion, SuggestionSource, rank_suggestions};
use browser_core::{Bookmark, HistoryEntry, Storage, redact_error_for_log};
use gtk4::prelude::*;

const MAX_SUGGESTIONS: usize = 7;
const HISTORY_QUERY_LIMIT: usize = 40;

/// Single address-bar autocomplete suggestion (history or bookmark).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AddressSuggestion {
    pub title: String,
    pub url: String,
    pub is_bookmark: bool,
    pub is_history: bool,
    pub history_id: Option<i64>,
}

fn is_unsafe_display_char(ch: char) -> bool {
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

fn sanitize_display(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_display_char(*ch))
        .collect()
}

fn is_safe_http_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

/// Builds ranked address-bar autocomplete suggestions from visited history and bookmarks.
///
/// Privacy invariant: returns an empty list whenever `is_private` is `true` so Private
/// windows never auto-populate or leak visited history.
pub fn build_omnibox_suggestions(
    query: &str,
    bookmarks: &[Bookmark],
    history: &[HistoryEntry],
    is_private: bool,
    limit: usize,
) -> Vec<AddressSuggestion> {
    if is_private || limit == 0 {
        return Vec::new();
    }

    let trimmed = query.trim();
    if trimmed.is_empty() || trimmed.starts_with("cavatina://") || trimmed.starts_with("about:") {
        return Vec::new();
    }

    let bookmark_urls: HashSet<&str> = bookmarks
        .iter()
        .filter(|bm| is_safe_http_url(&bm.url))
        .map(|bm| bm.url.as_str())
        .collect();

    let history_ids_by_url: HashMap<&str, i64> = history
        .iter()
        .filter(|h| is_safe_http_url(&h.url))
        .map(|h| (h.url.as_str(), h.id))
        .collect();

    let mut seen_urls: HashSet<&str> = HashSet::new();
    let mut candidates: Vec<OmniboxSuggestion> = Vec::new();
    let mut lookup: HashMap<(String, String), VecDeque<AddressSuggestion>> = HashMap::new();

    for entry in history {
        if !is_safe_http_url(&entry.url) || !seen_urls.insert(entry.url.as_str()) {
            continue;
        }
        let clean_title = sanitize_display(&entry.title);
        let clean_url = sanitize_display(&entry.url);
        let is_bookmark = bookmark_urls.contains(entry.url.as_str());
        let bonus = entry.visit_count.clamp(0, 100) + if is_bookmark { 40 } else { 0 };
        let suggestion = OmniboxSuggestion {
            title: clean_title.clone(),
            url: entry.url.clone(),
            score: bonus,
            source: SuggestionSource::History,
        };
        lookup
            .entry((clean_title.clone(), entry.url.clone()))
            .or_default()
            .push_back(AddressSuggestion {
                title: clean_title,
                url: clean_url,
                is_bookmark,
                is_history: true,
                history_id: Some(entry.id),
            });
        candidates.push(suggestion);
    }

    for bm in bookmarks {
        if !is_safe_http_url(&bm.url) || !seen_urls.insert(bm.url.as_str()) {
            continue;
        }
        let clean_title = sanitize_display(&bm.title);
        let clean_url = sanitize_display(&bm.url);
        let history_id = history_ids_by_url.get(bm.url.as_str()).copied();
        let is_history = history_id.is_some();
        let suggestion = OmniboxSuggestion {
            title: clean_title.clone(),
            url: bm.url.clone(),
            score: 40,
            source: SuggestionSource::Bookmark,
        };
        lookup
            .entry((clean_title.clone(), bm.url.clone()))
            .or_default()
            .push_back(AddressSuggestion {
                title: clean_title,
                url: clean_url,
                is_bookmark: true,
                is_history,
                history_id,
            });
        candidates.push(suggestion);
    }

    let ranked = rank_suggestions(trimmed, &candidates, limit);
    let mut out = Vec::with_capacity(ranked.len());
    for item in ranked {
        let key = (item.title, item.url);
        if let Some(queue) = lookup.get_mut(&key)
            && let Some(sug) = queue.pop_front()
        {
            out.push(sug);
        }
    }
    out
}

struct AutocompleteInner {
    omnibox: gtk4::Entry,
    popover: gtk4::Popover,
    list_box: gtk4::ListBox,
    footer: gtk4::Box,
    storage: Rc<Storage>,
    is_private: bool,
    programmatic: Cell<bool>,
    items: RefCell<Vec<AddressSuggestion>>,
    selected_index: Cell<Option<usize>>,
    on_navigate: Rc<dyn Fn(String)>,
    on_manage_history: Rc<dyn Fn()>,
    on_clear_history: Rc<dyn Fn() -> browser_core::Result<usize>>,
}

/// Non-intrusive address-bar autocomplete dropdown backed by visited history & bookmarks.
///
/// Automatically disabled in Private windows so history is never queried or populated.
#[derive(Clone)]
pub struct OmniboxAutocomplete {
    inner: Rc<AutocompleteInner>,
}

impl OmniboxAutocomplete {
    /// Attaches an autocomplete dropdown popover to `omnibox`.
    pub fn attach(
        omnibox: &gtk4::Entry,
        storage: Rc<Storage>,
        is_private: bool,
        on_navigate: Rc<dyn Fn(String)>,
        on_manage_history: Rc<dyn Fn()>,
        on_clear_history: Rc<dyn Fn() -> browser_core::Result<usize>>,
    ) -> Self {
        let popover = gtk4::Popover::new();
        popover.set_autohide(false);
        popover.set_has_arrow(false);
        popover.set_can_focus(false);
        popover.set_position(gtk4::PositionType::Bottom);
        popover.set_width_request(560);
        popover.add_css_class("cavatina-omnibox-popup");
        popover.set_parent(omnibox);

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 4);

        let list_box = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::Single)
            .activate_on_single_click(true)
            .can_focus(false)
            .build();
        list_box.add_css_class("navigation-sidebar");

        let footer = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(8)
            .margin_top(2)
            .margin_bottom(4)
            .margin_start(8)
            .margin_end(8)
            .build();

        let manage_btn = gtk4::Button::with_label("Manage History (F4)");
        manage_btn.add_css_class("flat");
        manage_btn.add_css_class("caption");
        manage_btn.set_can_focus(false);

        let spacer = gtk4::Box::new(gtk4::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);

        let clear_btn = gtk4::Button::with_label("Clear History");
        clear_btn.add_css_class("flat");
        clear_btn.add_css_class("destructive-action");
        clear_btn.add_css_class("caption");
        clear_btn.set_can_focus(false);

        footer.append(&manage_btn);
        footer.append(&spacer);
        footer.append(&clear_btn);

        let footer_box = gtk4::Box::new(gtk4::Orientation::Vertical, 4);
        let footer_sep = gtk4::Separator::new(gtk4::Orientation::Horizontal);
        footer_box.append(&footer_sep);
        footer_box.append(&footer);

        root.append(&list_box);
        root.append(&footer_box);
        popover.set_child(Some(&root));

        let inner = Rc::new(AutocompleteInner {
            omnibox: omnibox.clone(),
            popover: popover.clone(),
            list_box: list_box.clone(),
            footer: footer_box,
            storage,
            is_private,
            programmatic: Cell::new(false),
            items: RefCell::new(Vec::new()),
            selected_index: Cell::new(None),
            on_navigate,
            on_manage_history,
            on_clear_history,
        });

        if !is_private {
            let weak = Rc::downgrade(&inner);
            omnibox.connect_changed(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if inner.programmatic.get() {
                    return;
                }
                Self { inner }.refresh_suggestions();
            });

            let weak = Rc::downgrade(&inner);
            list_box.connect_row_activated(move |_, row| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let url = usize::try_from(row.index())
                    .ok()
                    .and_then(|idx| inner.items.borrow().get(idx).map(|item| item.url.clone()));
                let controller = Self { inner };
                controller.dismiss();
                if let Some(url) = url {
                    (controller.inner.on_navigate)(url);
                }
            });

            let weak = Rc::downgrade(&inner);
            manage_btn.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let controller = Self { inner };
                controller.dismiss();
                (controller.inner.on_manage_history)();
            });

            let weak = Rc::downgrade(&inner);
            clear_btn.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                let controller = Self {
                    inner: Rc::clone(&inner),
                };
                controller.dismiss();
                let weak_confirm = Rc::downgrade(&inner);
                crate::prefs_ui::confirm_destructive_action(
                    &inner.omnibox,
                    "Clear browsing history?",
                    "This removes all saved visit history and session snapshots. Open tabs stay open.",
                    "Clear History",
                    move || {
                        let Some(inner) = weak_confirm.upgrade() else {
                            return;
                        };
                        if let Err(err) = (inner.on_clear_history)() {
                            let safe_err = redact_error_for_log(&err.to_string(), false);
                            tracing::warn!(err = %safe_err, "failed to clear history from omnibox dropdown");
                        }
                        Self { inner }.refresh_suggestions();
                    },
                );
            });

            let key_ctrl = gtk4::EventControllerKey::new();
            key_ctrl.set_propagation_phase(gtk4::PropagationPhase::Capture);
            let weak = Rc::downgrade(&inner);
            key_ctrl.connect_key_pressed(move |_, key, _keycode, modifiers| {
                let Some(inner) = weak.upgrade() else {
                    return gtk4::glib::Propagation::Proceed;
                };
                let controller = Self { inner };
                if !controller.inner.popover.is_visible() {
                    return gtk4::glib::Propagation::Proceed;
                }

                let blocked_mods = modifiers
                    & (gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::ALT_MASK);
                if !blocked_mods.is_empty() {
                    return gtk4::glib::Propagation::Proceed;
                }

                if key == gtk4::gdk::Key::Escape {
                    controller.dismiss();
                    return gtk4::glib::Propagation::Stop;
                }
                if matches!(key, gtk4::gdk::Key::Down | gtk4::gdk::Key::KP_Down) {
                    controller.move_selection(1);
                    return gtk4::glib::Propagation::Stop;
                }
                if matches!(key, gtk4::gdk::Key::Up | gtk4::gdk::Key::KP_Up) {
                    controller.move_selection(-1);
                    return gtk4::glib::Propagation::Stop;
                }
                gtk4::glib::Propagation::Proceed
            });
            omnibox.add_controller(key_ctrl);

            let focus_ctrl = gtk4::EventControllerFocus::new();
            let weak = Rc::downgrade(&inner);
            focus_ctrl.connect_leave(move |_| {
                let weak = weak.clone();
                // Delay slightly so clicks on rows or delete buttons inside the popover complete first.
                gtk4::glib::timeout_add_local_once(Duration::from_millis(160), move || {
                    if let Some(inner) = weak.upgrade()
                        && !inner.omnibox.has_focus()
                    {
                        Self { inner }.dismiss();
                    }
                });
            });
            omnibox.add_controller(focus_ctrl);
        }

        // Clean up child popover before Entry disposal to avoid GTK dispose warnings.
        let pop_weak = popover.downgrade();
        omnibox.connect_destroy(move |_| {
            if let Some(pop) = pop_weak.upgrade() {
                pop.unparent();
            }
        });

        Self { inner }
    }

    /// Updates the omnibox text programmatically without popping open autocomplete.
    pub fn set_programmatic_text(&self, text: &str) {
        self.inner.programmatic.set(true);
        self.inner.omnibox.set_text(text);
        self.inner.programmatic.set(false);
        self.dismiss();
    }

    /// Returns the currently highlighted suggestion URL (if the user arrowed down into the list).
    pub fn selected_url(&self) -> Option<String> {
        if !self.inner.popover.is_visible() {
            return None;
        }
        let idx = self.inner.selected_index.get()?;
        self.inner
            .items
            .borrow()
            .get(idx)
            .map(|item| item.url.clone())
    }

    /// Returns `true` when the autocomplete dropdown popover is currently visible.
    pub fn is_open(&self) -> bool {
        self.inner.popover.is_visible()
    }

    /// Hides the autocomplete dropdown and resets selection.
    pub fn dismiss(&self) {
        self.inner.selected_index.set(None);
        self.inner.list_box.unselect_all();
        if self.inner.popover.is_visible() {
            self.inner.popover.popdown();
        }
    }

    fn move_selection(&self, delta: isize) {
        let len = self.inner.items.borrow().len();
        if len == 0 {
            return;
        }

        let next = match (self.inner.selected_index.get(), delta) {
            (None, d) if d > 0 => Some(0),
            (None, _) => Some(len - 1),
            (Some(cur), d) if d > 0 => {
                if cur + 1 < len {
                    Some(cur + 1)
                } else {
                    None
                }
            }
            (Some(cur), _) => cur.checked_sub(1),
        };

        self.inner.selected_index.set(next);
        if let Some(idx) = next {
            if let Ok(i32_idx) = i32::try_from(idx)
                && let Some(row) = self.inner.list_box.row_at_index(i32_idx)
            {
                self.inner.list_box.select_row(Some(&row));
            }
        } else {
            self.inner.list_box.unselect_all();
        }
    }

    fn refresh_suggestions(&self) {
        if self.inner.is_private {
            self.dismiss();
            return;
        }

        let query = self.inner.omnibox.text();
        let trimmed = query.trim();
        if trimmed.is_empty() || trimmed.starts_with("cavatina://") || trimmed.starts_with("about:")
        {
            self.dismiss();
            return;
        }

        let history = self
            .inner
            .storage
            .search_history(trimmed, HISTORY_QUERY_LIMIT)
            .unwrap_or_default();
        let bookmarks = self.inner.storage.list_bookmarks().unwrap_or_default();
        let suggestions =
            build_omnibox_suggestions(trimmed, &bookmarks, &history, false, MAX_SUGGESTIONS);

        while let Some(child) = self.inner.list_box.first_child() {
            self.inner.list_box.remove(&child);
        }

        if suggestions.is_empty() {
            self.inner.items.borrow_mut().clear();
            self.dismiss();
            return;
        }

        let has_history = suggestions.iter().any(|s| s.is_history);
        self.inner.footer.set_visible(has_history);

        for item in &suggestions {
            let row = self.build_suggestion_row(item);
            self.inner.list_box.append(&row);
        }

        *self.inner.items.borrow_mut() = suggestions;
        self.inner.selected_index.set(None);
        self.inner.list_box.unselect_all();

        let width = self.inner.omnibox.width().max(420);
        self.inner.popover.set_width_request(width);
        if !self.inner.popover.is_visible() {
            self.inner.popover.popup();
        }
    }

    fn build_suggestion_row(&self, item: &AddressSuggestion) -> gtk4::ListBoxRow {
        let row = gtk4::ListBoxRow::new();
        row.set_can_focus(false);

        let hbox = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(10)
            .margin_end(6)
            .build();

        let icon_name = if item.is_bookmark {
            "starred-symbolic"
        } else {
            "document-open-recent-symbolic"
        };
        let icon = gtk4::Image::from_icon_name(icon_name);
        icon.set_valign(gtk4::Align::Center);

        let text_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(1)
            .hexpand(true)
            .valign(gtk4::Align::Center)
            .build();

        let title_text = if item.title.trim().is_empty() {
            item.url.as_str()
        } else {
            item.title.as_str()
        };
        let title_label = gtk4::Label::builder()
            .label(title_text)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .build();

        let url_label = gtk4::Label::builder()
            .label(&item.url)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .xalign(0.0)
            .hexpand(true)
            .build();
        url_label.add_css_class("dim-label");
        url_label.add_css_class("caption");

        text_box.append(&title_label);
        text_box.append(&url_label);

        hbox.append(&icon);
        hbox.append(&text_box);

        if let Some(history_id) = item.history_id {
            let remove_btn = gtk4::Button::from_icon_name("window-close-symbolic");
            remove_btn.add_css_class("flat");
            remove_btn.add_css_class("circular");
            remove_btn.set_valign(gtk4::Align::Center);
            remove_btn.set_can_focus(false);
            remove_btn.set_tooltip_text(Some("Remove from history"));
            remove_btn.update_property(&[gtk4::accessible::Property::Label("Remove from history")]);

            let weak = Rc::downgrade(&self.inner);
            remove_btn.connect_clicked(move |_| {
                let Some(inner) = weak.upgrade() else {
                    return;
                };
                if let Err(err) = inner.storage.delete_history_entry(history_id) {
                    let safe_err = redact_error_for_log(&err.to_string(), false);
                    tracing::warn!(err = %safe_err, "failed to delete history entry from omnibox");
                }
                Self { inner }.refresh_suggestions();
            });
            hbox.append(&remove_btn);
        }

        row.set_child(Some(&hbox));
        row
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_bookmark(id: i64, title: &str, url: &str) -> Bookmark {
        Bookmark {
            id,
            title: title.to_string(),
            url: url.to_string(),
            folder: String::new(),
            is_speed_dial: false,
            position: id,
        }
    }

    fn sample_history(id: i64, title: &str, url: &str, visit_count: i64) -> HistoryEntry {
        HistoryEntry {
            id,
            url: url.to_string(),
            title: title.to_string(),
            visit_count,
            last_visited: 1_700_000_000 + id,
        }
    }

    #[test]
    fn private_window_never_returns_autocomplete_suggestions() {
        let bookmarks = vec![sample_bookmark(1, "GitHub", "https://github.com")];
        let history = vec![sample_history(
            1,
            "GitHub",
            "https://github.com/titanmaru",
            20,
        )];

        let private_out = build_omnibox_suggestions("git", &bookmarks, &history, true, 10);
        assert!(private_out.is_empty());

        let normal_out = build_omnibox_suggestions("git", &bookmarks, &history, false, 10);
        assert_eq!(normal_out.len(), 2);
    }

    #[test]
    fn suggests_visited_urls_deduplicates_and_marks_bookmarks() {
        let bookmarks = vec![sample_bookmark(1, "Docs.rs", "https://docs.rs/")];
        let history = vec![
            sample_history(1, "Docs.rs", "https://docs.rs/", 15),
            sample_history(2, "Docs Guide", "https://docs.example.com/guide", 3),
        ];

        let out = build_omnibox_suggestions("docs", &bookmarks, &history, false, 10);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].url, "https://docs.rs/");
        assert!(out[0].is_bookmark);
        assert!(out[0].is_history);
        assert_eq!(out[1].url, "https://docs.example.com/guide");
        assert!(!out[1].is_bookmark);
        assert!(out[1].is_history);
    }

    #[test]
    fn skips_empty_internal_queries_and_filters_unsafe_urls() {
        let bookmarks = vec![
            sample_bookmark(1, "XSS", "javascript:alert(1)"),
            sample_bookmark(2, "Local", "file:///etc/passwd"),
        ];
        let history = vec![
            sample_history(1, "Data", "data:text/html,hi", 10),
            sample_history(2, "Safe\u{202E}Site", "https://safe.example/path", 5),
        ];

        assert!(build_omnibox_suggestions("", &bookmarks, &history, false, 10).is_empty());
        assert!(
            build_omnibox_suggestions("cavatina://speeddial", &bookmarks, &history, false, 10)
                .is_empty()
        );

        let out = build_omnibox_suggestions("a", &bookmarks, &history, false, 10);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].url, "https://safe.example/path");
        assert_eq!(out[0].title, "SafeSite");
        assert_eq!(out[0].history_id, Some(2));
    }

    #[test]
    fn suggestion_carries_exact_history_id_even_when_display_url_is_sanitized() {
        let history = vec![sample_history(
            42,
            "Example",
            "https://example.com/\u{202E}docs",
            5,
        )];
        let out = build_omnibox_suggestions("example", &[], &history, false, 10);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].url, "https://example.com/docs");
        assert_eq!(out[0].history_id, Some(42));
    }
}
