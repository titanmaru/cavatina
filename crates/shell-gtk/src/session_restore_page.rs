//! Native GTK4 + libadwaita Session Recovery page rendered when Cavatina
//! restarts after an unexpected exit.

use std::cell::Cell;
use std::rc::Rc;

use adw::prelude::*;
use browser_core::MultiWindowSessionSnapshot;
use gtk4::prelude::*;
use libadwaita as adw;

const MAX_PREVIEW_TABS_PER_WINDOW: usize = 12;

/// Returns `true` when the session recovery page should be presented to the user.
pub fn should_show_recovery_page(crashed: bool, snapshot: &MultiWindowSessionSnapshot) -> bool {
    crashed && snapshot.has_meaningful_content()
}

/// Formats a concise human-readable summary of recoverable windows and tabs.
pub fn format_session_summary(window_count: usize, tab_count: usize) -> String {
    let tab_noun = if tab_count == 1 { "tab" } else { "tabs" };
    if window_count == 1 {
        format!("Your previous session had {tab_count} {tab_noun} in 1 window.")
    } else {
        format!("Your previous session had {tab_count} {tab_noun} across {window_count} windows.")
    }
}

/// Strips control and Unicode bidirectional characters, trims surrounding whitespace,
/// and falls back to `fallback` when the sanitized result is empty.
pub fn sanitize_row_label(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !('\u{202A}'..='\u{202E}').contains(&c)
                && !('\u{2066}'..='\u{2069}').contains(&c)
                && c != '\u{200E}'
                && c != '\u{200F}'
                && c != '\u{061C}'
                && c != '\u{FEFF}'
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        fallback.to_owned()
    } else {
        trimmed.to_owned()
    }
}

/// Builds the native GTK4 + libadwaita Session Recovery page widget.
pub fn build_session_recovery_page(
    snapshot: &MultiWindowSessionSnapshot,
    on_restore: Rc<dyn Fn()>,
    on_start_new: Rc<dyn Fn()>,
) -> gtk4::ScrolledWindow {
    let root_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(20)
        .valign(gtk4::Align::Center)
        .vexpand(true)
        .build();

    // Header
    let header_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(8)
        .halign(gtk4::Align::Center)
        .build();

    let icon = gtk4::Image::from_icon_name("document-open-recent-symbolic");
    icon.set_pixel_size(48);
    icon.add_css_class("dim-label");

    let heading = gtk4::Label::builder()
        .label("Cavatina quit unexpectedly")
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    heading.add_css_class("title-1");

    let summary_text = format!(
        "{} Choose whether to restore your previous session or start fresh.",
        format_session_summary(snapshot.windows.len(), snapshot.total_tabs())
    );
    let subtitle = gtk4::Label::builder()
        .label(&summary_text)
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    subtitle.add_css_class("dim-label");

    header_box.append(&icon);
    header_box.append(&heading);
    header_box.append(&subtitle);
    root_box.append(&header_box);

    // Primary and secondary actions (guarded against double-triggering)
    let actions_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(12)
        .halign(gtk4::Align::Center)
        .margin_top(4)
        .margin_bottom(4)
        .build();

    let restore_btn = gtk4::Button::with_label("Restore Previous Session");
    restore_btn.add_css_class("suggested-action");
    restore_btn.add_css_class("pill");

    let start_new_btn = gtk4::Button::with_label("Start New Session");
    start_new_btn.add_css_class("pill");

    let acted = Rc::new(Cell::new(false));
    wire_single_action_button(&restore_btn, &start_new_btn, &acted, on_restore);
    wire_single_action_button(&start_new_btn, &restore_btn, &acted, on_start_new);

    actions_box.append(&restore_btn);
    actions_box.append(&start_new_btn);
    root_box.append(&actions_box);

    // Recoverable windows & tabs preview
    let multi_window = snapshot.windows.len() > 1;
    let preview_box = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(16)
        .build();

    for (win_idx, win_session) in snapshot.windows.iter().enumerate() {
        let section_box = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Vertical)
            .spacing(8)
            .build();

        if multi_window {
            let tab_noun = if win_session.tabs.len() == 1 {
                "tab"
            } else {
                "tabs"
            };
            let caption = gtk4::Label::builder()
                .label(format!(
                    "Window {} — {} {tab_noun}",
                    win_idx + 1,
                    win_session.tabs.len()
                ))
                .xalign(0.0)
                .build();
            caption.add_css_class("heading");
            section_box.append(&caption);
        }

        let list_box = gtk4::ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        list_box.add_css_class("boxed-list");

        for tab in win_session.tabs.iter().take(MAX_PREVIEW_TABS_PER_WINDOW) {
            let url = sanitize_row_label(&tab.url, "");
            let title_fallback = if url.is_empty() {
                "Untitled Tab"
            } else {
                url.as_str()
            };
            let title = sanitize_row_label(&tab.title, title_fallback);

            let row = adw::ActionRow::builder()
                .use_markup(false)
                .title(title)
                .subtitle(url)
                .build();
            row.set_activatable(false);
            row.set_selectable(false);

            if tab.pinned {
                let pinned_label = gtk4::Label::builder()
                    .label("Pinned")
                    .valign(gtk4::Align::Center)
                    .build();
                pinned_label.add_css_class("dim-label");
                pinned_label.add_css_class("caption");
                row.add_suffix(&pinned_label);
            }

            list_box.append(&row);
        }

        let remaining = win_session
            .tabs
            .len()
            .saturating_sub(MAX_PREVIEW_TABS_PER_WINDOW);
        if remaining > 0 {
            let more_label = if remaining == 1 {
                "+ 1 more tab".to_owned()
            } else {
                format!("+ {remaining} more tabs")
            };
            let more_row = adw::ActionRow::builder()
                .use_markup(false)
                .title(more_label)
                .build();
            more_row.set_activatable(false);
            more_row.set_selectable(false);
            more_row.add_css_class("dim-label");
            list_box.append(&more_row);
        }

        section_box.append(&list_box);
        preview_box.append(&section_box);
    }

    root_box.append(&preview_box);

    // Subtle footnote
    let footnote = gtk4::Label::builder()
        .label("If you start fresh, you can still reopen your last session later from the menu.")
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    footnote.add_css_class("dim-label");
    footnote.add_css_class("caption");
    root_box.append(&footnote);

    let clamp = adw::Clamp::builder()
        .maximum_size(620)
        .margin_top(32)
        .margin_bottom(32)
        .margin_start(24)
        .margin_end(24)
        .child(&root_box)
        .build();

    let scrolled = gtk4::ScrolledWindow::builder()
        .vexpand(true)
        .hexpand(true)
        .hscrollbar_policy(gtk4::PolicyType::Never)
        .child(&clamp)
        .build();
    scrolled.add_css_class("cavatina-recovery-page");
    scrolled
}

fn wire_single_action_button(
    button: &gtk4::Button,
    other: &gtk4::Button,
    acted: &Rc<Cell<bool>>,
    callback: Rc<dyn Fn()>,
) {
    let acted = Rc::clone(acted);
    let button_weak = button.downgrade();
    let other_weak = other.downgrade();
    button.connect_clicked(move |_| {
        if acted.replace(true) {
            return;
        }
        if let Some(btn) = button_weak.upgrade() {
            btn.set_sensitive(false);
        }
        if let Some(btn) = other_weak.upgrade() {
            btn.set_sensitive(false);
        }
        callback();
    });
}

#[cfg(test)]
mod tests {
    use browser_core::{
        MultiWindowSessionSnapshot, SessionTab, WindowSession, config::SPEED_DIAL_URL,
        session::MULTI_WINDOW_SESSION_SCHEMA_VERSION,
    };

    use super::{format_session_summary, sanitize_row_label, should_show_recovery_page};

    fn make_tab(url: &str, title: &str) -> SessionTab {
        SessionTab {
            url: url.to_owned(),
            title: title.to_owned(),
            pinned: false,
        }
    }

    fn make_window(tabs: Vec<SessionTab>) -> WindowSession {
        WindowSession {
            tabs,
            active_index: 0,
            width: None,
            height: None,
        }
    }

    #[test]
    fn should_show_recovery_page_respects_crash_and_meaningful_content() {
        let empty = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: Vec::new(),
            active_window_index: 0,
        };
        assert!(!should_show_recovery_page(true, &empty));
        assert!(!should_show_recovery_page(false, &empty));

        let speed_dial_only = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![make_window(vec![make_tab(SPEED_DIAL_URL, "Speed Dial")])],
            active_window_index: 0,
        };
        assert!(!should_show_recovery_page(true, &speed_dial_only));
        assert!(!should_show_recovery_page(false, &speed_dial_only));

        let two_speed_dial_windows = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![
                make_window(vec![make_tab(SPEED_DIAL_URL, "Speed Dial")]),
                make_window(vec![make_tab("cavatina://speeddial/", "Speed Dial")]),
            ],
            active_window_index: 0,
        };
        assert!(should_show_recovery_page(true, &two_speed_dial_windows));
        assert!(!should_show_recovery_page(false, &two_speed_dial_windows));

        let meaningful = MultiWindowSessionSnapshot {
            version: MULTI_WINDOW_SESSION_SCHEMA_VERSION,
            windows: vec![make_window(vec![make_tab(
                "https://example.com",
                "Example",
            )])],
            active_window_index: 0,
        };
        assert!(should_show_recovery_page(true, &meaningful));
        assert!(!should_show_recovery_page(false, &meaningful));
    }

    #[test]
    fn format_session_summary_handles_singular_and_plural() {
        assert_eq!(
            format_session_summary(1, 1),
            "Your previous session had 1 tab in 1 window."
        );
        assert_eq!(
            format_session_summary(1, 5),
            "Your previous session had 5 tabs in 1 window."
        );
        assert_eq!(
            format_session_summary(2, 7),
            "Your previous session had 7 tabs across 2 windows."
        );
        assert_eq!(
            format_session_summary(2, 1),
            "Your previous session had 1 tab across 2 windows."
        );
    }

    #[test]
    fn sanitize_row_label_strips_bidi_control_and_applies_fallback() {
        let dirty = "\u{202E}\u{2066}  Hello\u{0007}\u{200E} World\u{FEFF}\n\t  ";
        assert_eq!(sanitize_row_label(dirty, "Fallback"), "Hello World");

        let only_bidi_and_controls = " \u{202A}\u{202D}\u{2069}\u{200F}\u{061C}\r\n ";
        assert_eq!(
            sanitize_row_label(only_bidi_and_controls, "Untitled Tab"),
            "Untitled Tab"
        );

        assert_eq!(sanitize_row_label("", "Untitled Tab"), "Untitled Tab");
    }
}
