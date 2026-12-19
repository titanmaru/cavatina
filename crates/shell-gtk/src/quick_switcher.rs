use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::rc::Rc;

use adw::prelude::*;
use browser_core::omnibox::{OmniboxSuggestion, SuggestionSource, rank_suggestions};
use browser_core::{Bookmark, HistoryEntry, Storage, TabId};
use gtk4::prelude::*;
use libadwaita as adw;

const DEFAULT_RESULT_LIMIT: usize = 30;
const HISTORY_PRELOAD_LIMIT: usize = 200;

/// Action dispatched when a user activates an item in the quick switcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickAction {
    FocusTab(TabId),
    Navigate(String),
    NewWindow,
    NewPrivateWindow,
    ReopenLastSession,
    ToggleAdblock,
    RefreshFilters,
    HibernateBackgroundTabs,
    PrintPage,
    CopyCurrentUrl,
    OpenDevTools,
    ToggleTabOverview,
}

/// Lightweight snapshot of an open browser tab for quick-switcher filtering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenTabSnapshot {
    pub id: TabId,
    pub title: String,
    pub url: String,
    pub hibernated: bool,
}

/// Rendered entry in the quick switcher results list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickItem {
    pub title: String,
    pub subtitle: String,
    pub badge: &'static str,
    pub icon_name: &'static str,
    pub action: QuickAction,
}

struct CommandDef {
    title: &'static str,
    subtitle: &'static str,
    icon_name: &'static str,
    action: QuickAction,
}

const COMMANDS: [CommandDef; 10] = [
    CommandDef {
        title: "New Window",
        subtitle: "Ctrl+N — Open a new browser window",
        icon_name: "window-new-symbolic",
        action: QuickAction::NewWindow,
    },
    CommandDef {
        title: "New Private Window",
        subtitle: "Ctrl+Shift+N — Ephemeral session",
        icon_name: "window-new-symbolic",
        action: QuickAction::NewPrivateWindow,
    },
    CommandDef {
        title: "Reopen All Windows from Last Session",
        subtitle: "Restore windows and tabs from the previous session",
        icon_name: "document-open-recent-symbolic",
        action: QuickAction::ReopenLastSession,
    },
    CommandDef {
        title: "Toggle Ad & Tracker Blocker",
        subtitle: "Enable or pause content blocking",
        icon_name: "security-high-symbolic",
        action: QuickAction::ToggleAdblock,
    },
    CommandDef {
        title: "Refresh Adblock Filter Lists",
        subtitle: "Download latest EasyList & EasyPrivacy",
        icon_name: "view-refresh-symbolic",
        action: QuickAction::RefreshFilters,
    },
    CommandDef {
        title: "Hibernate Background Tabs",
        subtitle: "Unload idle tabs to free memory",
        icon_name: "weather-clear-night-symbolic",
        action: QuickAction::HibernateBackgroundTabs,
    },
    CommandDef {
        title: "Toggle Tab Overview",
        subtitle: "Ctrl+Shift+O — Visual tab grid",
        icon_name: "view-grid-symbolic",
        action: QuickAction::ToggleTabOverview,
    },
    CommandDef {
        title: "Print Page",
        subtitle: "Ctrl+P — Print or save page as PDF",
        icon_name: "printer-symbolic",
        action: QuickAction::PrintPage,
    },
    CommandDef {
        title: "Copy Current URL",
        subtitle: "Ctrl+Shift+C — Copy address bar link",
        icon_name: "edit-copy-symbolic",
        action: QuickAction::CopyCurrentUrl,
    },
    CommandDef {
        title: "Open Developer Tools",
        subtitle: "F12 — WebKit Inspector",
        icon_name: "utilities-terminal-symbolic",
        action: QuickAction::OpenDevTools,
    },
];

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

fn is_safe_quick_nav_url(raw: &str) -> bool {
    let Ok(parsed) = url::Url::parse(raw) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

fn sanitize_display_text(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_display_char(*ch))
        .collect()
}

fn source_tag(source: SuggestionSource) -> u8 {
    match source {
        SuggestionSource::OpenTab => 0,
        SuggestionSource::Bookmark => 1,
        SuggestionSource::History => 2,
    }
}

fn build_command_items(cmd_query: &str, is_private: bool, limit: usize) -> Vec<QuickItem> {
    let available: Vec<&CommandDef> = COMMANDS
        .iter()
        .filter(|cmd| !(is_private && cmd.action == QuickAction::ReopenLastSession))
        .collect();

    let candidates: Vec<OmniboxSuggestion> = available
        .iter()
        .map(|cmd| OmniboxSuggestion {
            title: cmd.title.to_string(),
            url: cmd.subtitle.to_string(),
            score: 0,
            source: SuggestionSource::OpenTab,
        })
        .collect();

    rank_suggestions(cmd_query, &candidates, limit)
        .into_iter()
        .filter_map(|ranked| {
            available
                .iter()
                .find(|cmd| cmd.title == ranked.title)
                .map(|cmd| QuickItem {
                    title: sanitize_display_text(cmd.title),
                    subtitle: sanitize_display_text(cmd.subtitle),
                    badge: "Command",
                    icon_name: cmd.icon_name,
                    action: cmd.action.clone(),
                })
        })
        .collect()
}

fn push_candidate(
    candidates: &mut Vec<OmniboxSuggestion>,
    lookup: &mut HashMap<(u8, String, String), VecDeque<QuickItem>>,
    suggestion: OmniboxSuggestion,
    item: QuickItem,
) {
    let key = (
        source_tag(suggestion.source),
        suggestion.title.clone(),
        suggestion.url.clone(),
    );
    lookup.entry(key).or_default().push_back(item);
    candidates.push(suggestion);
}

/// Builds and ranks quick-switcher items from open tabs, bookmarks, history, or `>` commands.
pub fn build_quick_items(
    query: &str,
    open_tabs: &[OpenTabSnapshot],
    bookmarks: &[Bookmark],
    history: &[HistoryEntry],
    is_private: bool,
    limit: usize,
) -> Vec<QuickItem> {
    if limit == 0 {
        return Vec::new();
    }

    let trimmed = query.trim();
    if let Some(cmd_raw) = trimmed.strip_prefix('>') {
        return build_command_items(cmd_raw.trim(), is_private, limit);
    }

    let mut seen_urls: HashSet<&str> = HashSet::with_capacity(open_tabs.len() + bookmarks.len());
    let mut candidates: Vec<OmniboxSuggestion> = Vec::new();
    let mut lookup: HashMap<(u8, String, String), VecDeque<QuickItem>> = HashMap::new();

    for tab in open_tabs {
        seen_urls.insert(tab.url.as_str());
        let clean_title = sanitize_display_text(&tab.title);
        let clean_subtitle = sanitize_display_text(&tab.url);
        let badge = if tab.hibernated { "Sleeping" } else { "Tab" };
        let suggestion = OmniboxSuggestion {
            title: clean_title.clone(),
            url: tab.url.clone(),
            score: 300,
            source: SuggestionSource::OpenTab,
        };
        let item = QuickItem {
            title: clean_title,
            subtitle: clean_subtitle,
            badge,
            icon_name: "tab-new-symbolic",
            action: QuickAction::FocusTab(tab.id),
        };
        push_candidate(&mut candidates, &mut lookup, suggestion, item);
    }

    for bookmark in bookmarks {
        if !is_safe_quick_nav_url(&bookmark.url) || !seen_urls.insert(bookmark.url.as_str()) {
            continue;
        }
        let clean_title = sanitize_display_text(&bookmark.title);
        let clean_subtitle = sanitize_display_text(&bookmark.url);
        let suggestion = OmniboxSuggestion {
            title: clean_title.clone(),
            url: bookmark.url.clone(),
            score: 150,
            source: SuggestionSource::Bookmark,
        };
        let item = QuickItem {
            title: clean_title,
            subtitle: clean_subtitle,
            badge: "Bookmark",
            icon_name: "starred-symbolic",
            action: QuickAction::Navigate(bookmark.url.clone()),
        };
        push_candidate(&mut candidates, &mut lookup, suggestion, item);
    }

    if !is_private {
        for entry in history {
            if !is_safe_quick_nav_url(&entry.url) || !seen_urls.insert(entry.url.as_str()) {
                continue;
            }
            let clean_title = sanitize_display_text(&entry.title);
            let clean_subtitle = sanitize_display_text(&entry.url);
            let visit_bonus = entry.visit_count.clamp(0, 100);
            let suggestion = OmniboxSuggestion {
                title: clean_title.clone(),
                url: entry.url.clone(),
                score: 50 + visit_bonus,
                source: SuggestionSource::History,
            };
            let item = QuickItem {
                title: clean_title,
                subtitle: clean_subtitle,
                badge: "History",
                icon_name: "document-open-recent-symbolic",
                action: QuickAction::Navigate(entry.url.clone()),
            };
            push_candidate(&mut candidates, &mut lookup, suggestion, item);
        }
    }

    let ranked = rank_suggestions(trimmed, &candidates, limit);
    let mut items = Vec::with_capacity(ranked.len());
    for suggestion in ranked {
        let key = (
            source_tag(suggestion.source),
            suggestion.title,
            suggestion.url,
        );
        if let Some(queue) = lookup.get_mut(&key)
            && let Some(item) = queue.pop_front()
        {
            items.push(item);
        }
    }
    items
}

fn build_result_row(item: &QuickItem) -> gtk4::ListBoxRow {
    let row = gtk4::ListBoxRow::new();

    let hbox = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(10)
        .margin_top(6)
        .margin_bottom(6)
        .margin_start(10)
        .margin_end(10)
        .build();

    let icon = gtk4::Image::from_icon_name(item.icon_name);
    icon.set_valign(gtk4::Align::Center);

    let text_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(2)
        .hexpand(true)
        .valign(gtk4::Align::Center)
        .build();

    let title_label = gtk4::Label::builder()
        .label(&item.title)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .xalign(0.0)
        .hexpand(true)
        .build();
    title_label.add_css_class("heading");

    let subtitle_label = gtk4::Label::builder()
        .label(&item.subtitle)
        .ellipsize(gtk4::pango::EllipsizeMode::End)
        .xalign(0.0)
        .hexpand(true)
        .build();
    subtitle_label.add_css_class("dim-label");
    subtitle_label.add_css_class("caption");

    text_box.append(&title_label);
    text_box.append(&subtitle_label);

    let badge_label = gtk4::Label::builder()
        .label(item.badge)
        .valign(gtk4::Align::Center)
        .build();
    badge_label.add_css_class("cavatina-quick-badge");
    badge_label.add_css_class("caption");

    hbox.append(&icon);
    hbox.append(&text_box);
    hbox.append(&badge_label);
    row.set_child(Some(&hbox));
    row
}

fn ensure_row_visible(
    scrolled: &gtk4::ScrolledWindow,
    list_box: &gtk4::ListBox,
    row: &gtk4::ListBoxRow,
) {
    let Some(bounds) = row.compute_bounds(list_box) else {
        return;
    };
    let adj = scrolled.vadjustment();
    let top = f64::from(bounds.y());
    let bottom = top + f64::from(bounds.height());
    let view_top = adj.value();
    let view_bottom = view_top + adj.page_size();
    if top < view_top {
        adj.set_value(top);
    } else if bottom > view_bottom {
        adj.set_value((bottom - adj.page_size()).max(0.0));
    }
}

/// Opens the centered `Ctrl+K` quick switcher dialog for tabs, bookmarks, history, and `>` commands.
pub fn show_quick_switcher(
    parent: &adw::ApplicationWindow,
    open_tabs: Vec<OpenTabSnapshot>,
    storage: &Rc<Storage>,
    is_private: bool,
    on_action: Rc<dyn Fn(QuickAction)>,
    on_dismiss: Rc<dyn Fn()>,
) {
    let bookmarks = Rc::new(storage.list_bookmarks().unwrap_or_default());
    let history = Rc::new(if is_private {
        Vec::new()
    } else {
        storage
            .search_history("", HISTORY_PRELOAD_LIMIT)
            .unwrap_or_default()
    });
    let open_tabs = Rc::new(open_tabs);
    let current_items: Rc<RefCell<Vec<QuickItem>>> = Rc::new(RefCell::new(Vec::new()));

    let dialog = adw::Dialog::builder()
        .title("Quick Switcher")
        .content_width(560)
        .content_height(420)
        .build();
    dialog.add_css_class("cavatina-quick-switcher");

    let root = gtk4::Box::new(gtk4::Orientation::Vertical, 0);

    let search_entry = gtk4::SearchEntry::builder()
        .placeholder_text("Switch tab, search bookmarks & history, or > command…")
        .margin_top(12)
        .margin_bottom(12)
        .margin_start(12)
        .margin_end(12)
        .hexpand(true)
        .build();
    search_entry.update_property(&[gtk4::accessible::Property::Label("Quick Switcher search")]);

    let separator = gtk4::Separator::new(gtk4::Orientation::Horizontal);

    let list_box = gtk4::ListBox::builder()
        .selection_mode(gtk4::SelectionMode::Single)
        .activate_on_single_click(true)
        .build();
    list_box.add_css_class("navigation-sidebar");

    let scrolled = gtk4::ScrolledWindow::builder()
        .vexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&list_box)
        .build();

    root.append(&search_entry);
    root.append(&separator);
    root.append(&scrolled);
    dialog.set_child(Some(&root));

    let refresh_results: Rc<dyn Fn(&str)> = {
        let open_tabs = Rc::clone(&open_tabs);
        let bookmarks = Rc::clone(&bookmarks);
        let history = Rc::clone(&history);
        let current_items = Rc::clone(&current_items);
        let list_box = list_box.clone();
        let scrolled = scrolled.clone();
        Rc::new(move |query: &str| {
            let items = build_quick_items(
                query,
                &open_tabs,
                &bookmarks,
                &history,
                is_private,
                DEFAULT_RESULT_LIMIT,
            );
            while let Some(child) = list_box.first_child() {
                list_box.remove(&child);
            }
            for item in &items {
                list_box.append(&build_result_row(item));
            }
            *current_items.borrow_mut() = items;
            if let Some(first_row) = list_box.row_at_index(0) {
                list_box.select_row(Some(&first_row));
            }
            scrolled.vadjustment().set_value(0.0);
        })
    };

    let action_triggered = Rc::new(Cell::new(false));
    let trigger_row: Rc<dyn Fn(i32)> = {
        let current_items = Rc::clone(&current_items);
        let dialog_weak = dialog.downgrade();
        let on_action = Rc::clone(&on_action);
        let action_triggered = Rc::clone(&action_triggered);
        Rc::new(move |idx: i32| {
            let action = usize::try_from(idx).ok().and_then(|i| {
                current_items
                    .borrow()
                    .get(i)
                    .map(|item| item.action.clone())
            });
            if let Some(action) = action {
                action_triggered.set(true);
                if let Some(dialog) = dialog_weak.upgrade() {
                    dialog.close();
                }
                on_action(action);
            }
        })
    };

    {
        let action_triggered = Rc::clone(&action_triggered);
        dialog.connect_closed(move |_| {
            if !action_triggered.get() {
                on_dismiss();
            }
        });
    }

    refresh_results("");

    {
        let refresh_results = Rc::clone(&refresh_results);
        search_entry.connect_search_changed(move |entry| {
            refresh_results(&entry.text());
        });
    }

    {
        let list_box = list_box.clone();
        let trigger_row = Rc::clone(&trigger_row);
        search_entry.connect_activate(move |_| {
            if let Some(row) = list_box.selected_row() {
                trigger_row(row.index());
            } else if list_box.row_at_index(0).is_some() {
                trigger_row(0);
            }
        });
    }

    {
        let trigger_row = Rc::clone(&trigger_row);
        list_box.connect_row_activated(move |_, row| {
            trigger_row(row.index());
        });
    }

    let key_controller = gtk4::EventControllerKey::new();
    key_controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
    {
        let dialog_weak = dialog.downgrade();
        let list_box = list_box.clone();
        let scrolled = scrolled.clone();
        key_controller.connect_key_pressed(move |_, key, _keycode, modifiers| {
            let blocked_mods = modifiers
                & (gtk4::gdk::ModifierType::CONTROL_MASK | gtk4::gdk::ModifierType::ALT_MASK);
            if !blocked_mods.is_empty() {
                return gtk4::glib::Propagation::Proceed;
            }

            if key == gtk4::gdk::Key::Escape {
                if let Some(dialog) = dialog_weak.upgrade() {
                    dialog.close();
                }
                return gtk4::glib::Propagation::Stop;
            }

            if matches!(key, gtk4::gdk::Key::Down | gtk4::gdk::Key::KP_Down) {
                let next_idx = list_box
                    .selected_row()
                    .map_or(0, |row| row.index().saturating_add(1));
                if let Some(next_row) = list_box.row_at_index(next_idx) {
                    list_box.select_row(Some(&next_row));
                    ensure_row_visible(&scrolled, &list_box, &next_row);
                }
                return gtk4::glib::Propagation::Stop;
            }

            if matches!(key, gtk4::gdk::Key::Up | gtk4::gdk::Key::KP_Up) {
                if let Some(current_row) = list_box.selected_row() {
                    let current_idx = current_row.index();
                    if current_idx > 0
                        && let Some(prev_row) = list_box.row_at_index(current_idx - 1)
                    {
                        list_box.select_row(Some(&prev_row));
                        ensure_row_visible(&scrolled, &list_box, &prev_row);
                    }
                } else if let Some(first_row) = list_box.row_at_index(0) {
                    list_box.select_row(Some(&first_row));
                    ensure_row_visible(&scrolled, &list_box, &first_row);
                }
                return gtk4::glib::Propagation::Stop;
            }

            gtk4::glib::Propagation::Proceed
        });
    }
    dialog.add_controller(key_controller);

    dialog.present(Some(parent));
    search_entry.grab_focus();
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
    fn command_mode_lists_and_filters_builtin_commands() {
        let all = build_quick_items(">", &[], &[], &[], false, 20);
        assert_eq!(all.len(), 10);
        assert!(all.iter().all(|item| item.badge == "Command"));
        assert_eq!(all[0].action, QuickAction::NewWindow);
        assert_eq!(all[1].action, QuickAction::NewPrivateWindow);
        assert_eq!(all[2].action, QuickAction::ReopenLastSession);
        assert_eq!(all[9].action, QuickAction::OpenDevTools);

        let print_matches = build_quick_items("> print", &[], &[], &[], false, 10);
        assert!(!print_matches.is_empty());
        assert_eq!(print_matches[0].action, QuickAction::PrintPage);

        let copy_matches = build_quick_items("> copy", &[], &[], &[], false, 10);
        assert!(!copy_matches.is_empty());
        assert_eq!(copy_matches[0].action, QuickAction::CopyCurrentUrl);

        let priv_matches = build_quick_items("  >priv ", &[], &[], &[], false, 10);
        assert!(!priv_matches.is_empty());
        assert_eq!(priv_matches[0].action, QuickAction::NewPrivateWindow);
        assert_eq!(priv_matches[0].badge, "Command");

        let hiber_matches = build_quick_items(">hiber", &[], &[], &[], false, 10);
        assert_eq!(hiber_matches.len(), 1);
        assert_eq!(
            hiber_matches[0].action,
            QuickAction::HibernateBackgroundTabs
        );
        assert_eq!(hiber_matches[0].badge, "Command");
    }

    #[test]
    fn command_mode_new_window_and_reopen_session_isolation() {
        let new_win = build_quick_items("> new window", &[], &[], &[], false, 10);
        assert!(!new_win.is_empty());
        assert_eq!(new_win[0].action, QuickAction::NewWindow);
        assert_eq!(new_win[0].badge, "Command");

        let reopen_normal = build_quick_items("> reopen", &[], &[], &[], false, 10);
        assert!(!reopen_normal.is_empty());
        assert_eq!(reopen_normal[0].action, QuickAction::ReopenLastSession);
        assert_eq!(reopen_normal[0].badge, "Command");

        let reopen_private = build_quick_items("> reopen", &[], &[], &[], true, 10);
        assert!(
            reopen_private
                .iter()
                .all(|item| item.action != QuickAction::ReopenLastSession)
        );

        let all_private = build_quick_items(">", &[], &[], &[], true, 20);
        assert_eq!(all_private.len(), 9);
        assert!(
            all_private
                .iter()
                .all(|item| item.action != QuickAction::ReopenLastSession)
        );
    }

    #[test]
    fn open_tabs_prioritized_and_identical_urls_deduplicated() {
        let tabs = vec![
            OpenTabSnapshot {
                id: TabId(11),
                title: "Docs.rs Active".to_string(),
                url: "https://docs.rs/".to_string(),
                hibernated: false,
            },
            OpenTabSnapshot {
                id: TabId(12),
                title: "Sleeping Crate".to_string(),
                url: "https://crates.io/".to_string(),
                hibernated: true,
            },
        ];
        let bookmarks = vec![
            sample_bookmark(1, "Docs.rs Bookmark", "https://docs.rs/"),
            sample_bookmark(2, "Docs Unique", "https://doc.rust-lang.org/"),
        ];
        let history = vec![
            sample_history(1, "Docs.rs History", "https://docs.rs/", 99),
            sample_history(2, "Rust Lang History", "https://doc.rust-lang.org/", 80),
            sample_history(3, "Docs Old Visit", "https://docs.example.org/", 5),
        ];

        let items = build_quick_items("docs", &tabs, &bookmarks, &history, false, 10);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].action, QuickAction::FocusTab(TabId(11)));
        assert_eq!(items[0].badge, "Tab");
        assert_eq!(
            items[1].action,
            QuickAction::Navigate("https://doc.rust-lang.org/".to_string())
        );
        assert_eq!(items[1].badge, "Bookmark");
        assert_eq!(
            items[2].action,
            QuickAction::Navigate("https://docs.example.org/".to_string())
        );
        assert_eq!(items[2].badge, "History");

        let sleeping = build_quick_items("sleeping", &tabs, &bookmarks, &history, false, 10);
        assert_eq!(sleeping.len(), 1);
        assert_eq!(sleeping[0].badge, "Sleeping");
        assert_eq!(sleeping[0].action, QuickAction::FocusTab(TabId(12)));
    }

    #[test]
    fn private_mode_omits_history_entries() {
        let tabs = vec![OpenTabSnapshot {
            id: TabId(1),
            title: "Rust Home".to_string(),
            url: "https://www.rust-lang.org/".to_string(),
            hibernated: false,
        }];
        let bookmarks = vec![sample_bookmark(
            1,
            "Rust Book",
            "https://doc.rust-lang.org/book/",
        )];
        let history = vec![sample_history(
            1,
            "Rust Secret Search",
            "https://secret.example/rust",
            50,
        )];

        let public_items = build_quick_items("rust", &tabs, &bookmarks, &history, false, 10);
        assert!(public_items.iter().any(|item| item.badge == "History"));

        let private_items = build_quick_items("rust", &tabs, &bookmarks, &history, true, 10);
        assert!(private_items.iter().all(|item| item.badge != "History"));
        assert_eq!(private_items.len(), 2);

        let private_empty = build_quick_items("", &tabs, &bookmarks, &history, true, 10);
        assert!(private_empty.iter().all(|item| item.badge != "History"));
        assert_eq!(private_empty.len(), 2);
    }

    #[test]
    fn strips_bidi_and_control_characters_from_titles_and_subtitles() {
        let tabs = vec![OpenTabSnapshot {
            id: TabId(7),
            title: "\u{202E}Evil\u{2066}\tTab\nTitle\u{FEFF}".to_string(),
            url: "https://example.com/\u{200E}\u{200F}\u{061C}\r\npath".to_string(),
            hibernated: false,
        }];
        let bookmarks = vec![sample_bookmark(
            1,
            "\u{202A}Book\u{202C}mark\u{2069}",
            "https://bm.example/\u{202D}foo\0bar",
        )];
        let history = vec![sample_history(
            1,
            "His\u{202B}tory\u{2067}",
            "https://hist.example/\u{2068}baz",
            10,
        )];

        let items = build_quick_items("", &tabs, &bookmarks, &history, false, 10);
        assert_eq!(items.len(), 3);
        assert_eq!(items[0].title, "EvilTabTitle");
        assert_eq!(items[0].subtitle, "https://example.com/path");
        assert_eq!(items[1].title, "Bookmark");
        assert_eq!(items[1].subtitle, "https://bm.example/foobar");
        assert_eq!(items[2].title, "History");
        assert_eq!(items[2].subtitle, "https://hist.example/baz");
    }

    #[test]
    fn empty_query_ordering_and_limit_cap() {
        let tabs = vec![
            OpenTabSnapshot {
                id: TabId(1),
                title: "Tab One".to_string(),
                url: "https://one.example".to_string(),
                hibernated: false,
            },
            OpenTabSnapshot {
                id: TabId(2),
                title: "Tab Two".to_string(),
                url: "https://two.example".to_string(),
                hibernated: true,
            },
        ];
        let bookmarks = vec![
            sample_bookmark(1, "BM One", "https://bm1.example"),
            sample_bookmark(2, "BM Two", "https://bm2.example"),
        ];
        let history = vec![
            sample_history(1, "Hist One", "https://h1.example", 20),
            sample_history(2, "Hist Two", "https://h2.example", 5),
        ];

        let all = build_quick_items("   ", &tabs, &bookmarks, &history, false, 10);
        let badges: Vec<&str> = all.iter().map(|i| i.badge).collect();
        assert_eq!(
            badges,
            vec![
                "Tab", "Sleeping", "Bookmark", "Bookmark", "History", "History"
            ]
        );

        let capped = build_quick_items("", &tabs, &bookmarks, &history, false, 3);
        assert_eq!(capped.len(), 3);
        assert_eq!(capped[0].title, "Tab One");
        assert_eq!(capped[1].title, "Tab Two");
        assert_eq!(capped[2].title, "BM One");

        assert!(build_quick_items("", &tabs, &bookmarks, &history, false, 0).is_empty());
        assert!(build_quick_items(">", &tabs, &bookmarks, &history, false, 0).is_empty());
    }

    #[test]
    fn filters_unsafe_bookmark_and_history_schemes() {
        let bookmarks = vec![
            sample_bookmark(1, "Safe", "https://example.com"),
            sample_bookmark(2, "JS XSS", "javascript:alert(1)"),
            sample_bookmark(3, "Local File", "file:///etc/passwd"),
            sample_bookmark(4, "Internal", "cavatina://speeddial"),
        ];
        let history = vec![
            sample_history(1, "Data URI", "data:text/html,hi", 10),
            sample_history(2, "Safe HTTP", "http://localhost:3000", 5),
        ];

        let items = build_quick_items("", &[], &bookmarks, &history, false, 20);
        assert_eq!(items.len(), 2);
        assert_eq!(
            items[0].action,
            QuickAction::Navigate("https://example.com".to_string())
        );
        assert_eq!(
            items[1].action,
            QuickAction::Navigate("http://localhost:3000".to_string())
        );
    }
}
