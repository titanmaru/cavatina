//! Native GTK4 + libadwaita crashed-tab recovery view rendered when WebKit's
//! `WebProcess` terminates unexpectedly.

use std::cell::Cell;
use std::rc::Rc;

use gtk4::prelude::*;

/// Maps a WebKit `WebProcessTerminationReason` into a concise user-facing message.
pub fn describe_termination_reason(reason: webkit6::WebProcessTerminationReason) -> &'static str {
    match reason {
        webkit6::WebProcessTerminationReason::Crashed => "The page process crashed unexpectedly.",
        webkit6::WebProcessTerminationReason::ExceededMemoryLimit => {
            "The page used too much memory and was stopped."
        }
        webkit6::WebProcessTerminationReason::TerminatedByApi => "The page process was terminated.",
        _ => "The page process stopped unexpectedly.",
    }
}

/// Strips control and Unicode BiDi/BOM characters from a crashed tab URL for safe display.
pub fn sanitize_crash_url(raw: &str) -> String {
    raw.chars()
        .filter(|&c| {
            !c.is_control()
                && !('\u{202A}'..='\u{202E}').contains(&c)
                && !('\u{2066}'..='\u{2069}').contains(&c)
                && c != '\u{200E}'
                && c != '\u{200F}'
                && c != '\u{061C}'
                && c != '\u{FEFF}'
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Builds the native matte crashed-tab recovery widget with a single-click Reload button.
pub fn build_crashed_tab_page(
    url: &str,
    reason: webkit6::WebProcessTerminationReason,
    on_reload: Rc<dyn Fn()>,
) -> gtk4::Box {
    let root = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(12)
        .halign(gtk4::Align::Center)
        .valign(gtk4::Align::Center)
        .vexpand(true)
        .hexpand(true)
        .margin_top(24)
        .margin_bottom(24)
        .margin_start(24)
        .margin_end(24)
        .build();
    root.add_css_class("cavatina-hibernated-box");

    let icon = gtk4::Image::from_icon_name("dialog-warning-symbolic");
    icon.set_pixel_size(48);
    icon.add_css_class("dim-label");

    let heading = gtk4::Label::builder()
        .label("This tab ran into a problem")
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    heading.add_css_class("title-2");

    let subtitle = gtk4::Label::builder()
        .label(describe_termination_reason(reason))
        .wrap(true)
        .justify(gtk4::Justification::Center)
        .build();
    subtitle.add_css_class("dim-label");

    root.append(&icon);
    root.append(&heading);
    root.append(&subtitle);

    let clean_url = sanitize_crash_url(url);
    if !clean_url.is_empty() {
        let url_label = gtk4::Label::builder()
            .label(&clean_url)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .max_width_chars(64)
            .build();
        url_label.add_css_class("dim-label");
        url_label.add_css_class("caption");
        root.append(&url_label);
    }

    let reload_btn = gtk4::Button::with_label("Reload Tab");
    reload_btn.add_css_class("suggested-action");
    reload_btn.add_css_class("pill");
    reload_btn.set_halign(gtk4::Align::Center);
    reload_btn.set_margin_top(6);

    let clicked = Rc::new(Cell::new(false));
    let btn_weak = reload_btn.downgrade();
    reload_btn.connect_clicked(move |_| {
        if clicked.replace(true) {
            return;
        }
        if let Some(btn) = btn_weak.upgrade() {
            btn.set_sensitive(false);
        }
        on_reload();
    });

    root.append(&reload_btn);
    root
}

#[cfg(test)]
mod tests {
    use super::{describe_termination_reason, sanitize_crash_url};

    #[test]
    fn termination_reasons_map_to_clear_messages() {
        assert!(
            describe_termination_reason(webkit6::WebProcessTerminationReason::Crashed)
                .contains("crashed")
        );
        assert!(
            describe_termination_reason(webkit6::WebProcessTerminationReason::ExceededMemoryLimit)
                .contains("memory")
        );
        assert!(
            describe_termination_reason(webkit6::WebProcessTerminationReason::TerminatedByApi)
                .contains("terminated")
        );
    }

    #[test]
    fn sanitize_crash_url_strips_bidi_and_control_chars() {
        let dirty = "  https://example.com/\u{202E}bad\u{0007}\n ";
        assert_eq!(sanitize_crash_url(dirty), "https://example.com/bad");
        assert_eq!(sanitize_crash_url("  \u{FEFF}\r\n "), "");
    }
}
