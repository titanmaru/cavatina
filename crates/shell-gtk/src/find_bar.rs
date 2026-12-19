use std::cell::RefCell;
use std::rc::Rc;

use gtk4::prelude::*;
use webkit6::prelude::*;

const MAX_MATCH_COUNT: u32 = 1000;

type ActiveWebViewFn = Rc<dyn Fn() -> Option<webkit6::WebView>>;
type WiredController = (
    webkit6::FindController,
    gtk4::glib::SignalHandlerId,
    gtk4::glib::SignalHandlerId,
);

struct FindBarInner {
    bar: gtk4::SearchBar,
    entry: gtk4::SearchEntry,
    match_label: gtk4::Label,
    active_webview: ActiveWebViewFn,
    wired_controller: RefCell<Option<WiredController>>,
}

/// Find-in-page `gtk4::SearchBar` controller wired to the active `webkit6::WebView`.
#[derive(Clone)]
pub struct FindBar {
    inner: Rc<FindBarInner>,
}

impl FindBar {
    /// Creates a new `FindBar` targeting whichever `webkit6::WebView` is returned by `active_webview`.
    pub fn new(active_webview: Rc<dyn Fn() -> Option<webkit6::WebView>>) -> Self {
        let bar = gtk4::SearchBar::new();
        bar.add_css_class("cavatina-find-bar");
        bar.set_show_close_button(false);

        let entry = gtk4::SearchEntry::builder()
            .width_chars(28)
            .placeholder_text("Find in page…")
            .build();
        entry.update_property(&[gtk4::accessible::Property::Label("Find in page")]);

        let match_label = gtk4::Label::builder().width_chars(10).build();
        match_label.add_css_class("dim-label");

        let prev_btn = gtk4::Button::from_icon_name("go-up-symbolic");
        prev_btn.add_css_class("flat");
        prev_btn.set_tooltip_text(Some("Previous match (Shift+Enter)"));
        prev_btn.update_property(&[gtk4::accessible::Property::Label("Previous match")]);

        let next_btn = gtk4::Button::from_icon_name("go-down-symbolic");
        next_btn.add_css_class("flat");
        next_btn.set_tooltip_text(Some("Next match (Enter)"));
        next_btn.update_property(&[gtk4::accessible::Property::Label("Next match")]);

        let close_btn = gtk4::Button::from_icon_name("window-close-symbolic");
        close_btn.add_css_class("flat");
        close_btn.set_tooltip_text(Some("Close (Esc)"));
        close_btn.update_property(&[gtk4::accessible::Property::Label("Close find bar")]);

        let row = gtk4::Box::new(gtk4::Orientation::Horizontal, 6);
        row.append(&entry);
        row.append(&match_label);
        row.append(&prev_btn);
        row.append(&next_btn);
        row.append(&close_btn);

        bar.set_child(Some(&row));

        let inner = Rc::new(FindBarInner {
            bar,
            entry: entry.clone(),
            match_label,
            active_webview,
            wired_controller: RefCell::new(None),
        });

        let weak = Rc::downgrade(&inner);
        entry.connect_search_changed(move |search_entry| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let find_bar = Self { inner };
            if search_entry.text().is_empty() || find_bar.is_open() {
                find_bar.run_search();
            }
        });

        let weak = Rc::downgrade(&inner);
        entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                Self { inner }.find_next();
            }
        });

        let key_controller = gtk4::EventControllerKey::new();
        key_controller.set_propagation_phase(gtk4::PropagationPhase::Capture);
        let weak = Rc::downgrade(&inner);
        key_controller.connect_key_pressed(move |_, key, _keycode, modifiers| {
            let relevant = modifiers
                & (gtk4::gdk::ModifierType::CONTROL_MASK
                    | gtk4::gdk::ModifierType::SHIFT_MASK
                    | gtk4::gdk::ModifierType::ALT_MASK);

            if relevant.is_empty() && key == gtk4::gdk::Key::Escape {
                if let Some(inner) = weak.upgrade() {
                    Self { inner }.close();
                }
                return gtk4::glib::Propagation::Stop;
            }

            if relevant == gtk4::gdk::ModifierType::SHIFT_MASK
                && matches!(key, gtk4::gdk::Key::Return | gtk4::gdk::Key::KP_Enter)
            {
                if let Some(inner) = weak.upgrade() {
                    Self { inner }.find_previous();
                }
                return gtk4::glib::Propagation::Stop;
            }

            gtk4::glib::Propagation::Proceed
        });
        entry.add_controller(key_controller);

        let weak = Rc::downgrade(&inner);
        prev_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                Self { inner }.find_previous();
            }
        });

        let weak = Rc::downgrade(&inner);
        next_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                Self { inner }.find_next();
            }
        });

        let weak = Rc::downgrade(&inner);
        close_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                Self { inner }.close();
            }
        });

        Self { inner }
    }

    /// Returns the underlying `gtk4::SearchBar` widget.
    pub fn widget(&self) -> &gtk4::SearchBar {
        &self.inner.bar
    }

    /// Reveals the find bar, focuses and selects the search entry, and refreshes active search.
    pub fn open(&self) {
        self.inner.bar.set_search_mode(true);
        self.inner.entry.grab_focus();
        self.inner.entry.select_region(0, -1);
        if !self.inner.entry.text().is_empty() {
            self.run_search();
        }
    }

    /// Closes the find bar, clears highlights and match count, and returns focus to the page.
    pub fn close(&self) {
        self.disconnect_wired_controller();
        if let Some(view) = (self.inner.active_webview)() {
            if let Some(controller) = view.find_controller() {
                controller.search_finish();
            }
            view.grab_focus();
        }
        self.inner.match_label.set_text("");
        self.inner.bar.set_search_mode(false);
    }

    /// Returns `true` when the find bar is currently open.
    pub fn is_open(&self) -> bool {
        self.inner.bar.is_search_mode()
    }

    /// Advances to the next match in the active page.
    pub fn find_next(&self) {
        self.step_match(true);
    }

    /// Moves to the previous match in the active page.
    pub fn find_previous(&self) {
        self.step_match(false);
    }

    /// Call when switching tabs while the find bar is open so search updates cleanly.
    pub fn on_active_tab_changed(&self) {
        if self.is_open() {
            self.run_search();
        } else {
            self.disconnect_wired_controller();
            self.inner.match_label.set_text("");
        }
    }

    fn run_search(&self) {
        let text = self.inner.entry.text();
        if text.is_empty() {
            if let Some(controller) = self.ensure_controller() {
                controller.search_finish();
            }
            self.inner.match_label.set_text("");
            return;
        }

        if let Some(controller) = self.ensure_controller() {
            let options = find_options();
            controller.search(&text, options, MAX_MATCH_COUNT);
            controller.count_matches(&text, options, MAX_MATCH_COUNT);
        } else {
            self.inner.match_label.set_text("");
        }
    }

    fn step_match(&self, forward: bool) {
        let text = self.inner.entry.text();
        if text.is_empty() {
            return;
        }

        if let Some(controller) = self.ensure_controller() {
            if controller.search_text().as_deref() != Some(text.as_str()) {
                let options = find_options();
                controller.search(&text, options, MAX_MATCH_COUNT);
                controller.count_matches(&text, options, MAX_MATCH_COUNT);
            } else if forward {
                controller.search_next();
            } else {
                controller.search_previous();
            }
        }
    }

    fn ensure_controller(&self) -> Option<webkit6::FindController> {
        let Some(webview) = (self.inner.active_webview)() else {
            self.disconnect_wired_controller();
            return None;
        };

        let Some(controller) = webview.find_controller() else {
            self.disconnect_wired_controller();
            return None;
        };

        let already_wired = self
            .inner
            .wired_controller
            .borrow()
            .as_ref()
            .is_some_and(|(wired, _, _)| wired == &controller);
        if already_wired {
            return Some(controller);
        }

        self.disconnect_wired_controller();

        let weak_counted = Rc::downgrade(&self.inner);
        let counted_id = controller.connect_counted_matches(move |_, count| {
            if let Some(inner) = weak_counted.upgrade() {
                inner
                    .match_label
                    .set_text(&format_match_count(count, MAX_MATCH_COUNT));
            }
        });

        let weak_failed = Rc::downgrade(&self.inner);
        let failed_id = controller.connect_failed_to_find_text(move |_| {
            if let Some(inner) = weak_failed.upgrade() {
                inner
                    .match_label
                    .set_text(&format_match_count(0, MAX_MATCH_COUNT));
            }
        });

        *self.inner.wired_controller.borrow_mut() =
            Some((controller.clone(), counted_id, failed_id));
        Some(controller)
    }

    fn disconnect_wired_controller(&self) {
        let previous = self.inner.wired_controller.borrow_mut().take();
        if let Some((controller, counted_id, failed_id)) = previous {
            controller.disconnect(counted_id);
            controller.disconnect(failed_id);
            controller.search_finish();
        }
    }
}

fn find_options() -> u32 {
    (webkit6::FindOptions::CASE_INSENSITIVE | webkit6::FindOptions::WRAP_AROUND).bits()
}

/// Formats a WebKit match count for display in the find bar.
pub fn format_match_count(count: u32, max: u32) -> String {
    match count {
        0 => String::from("No matches"),
        1 => String::from("1 match"),
        c if c >= max => format!("{max}+ matches"),
        c => format!("{c} matches"),
    }
}

#[cfg(test)]
mod tests {
    use super::format_match_count;

    #[test]
    fn formats_match_counts() {
        assert_eq!(format_match_count(0, 1000), "No matches");
        assert_eq!(format_match_count(1, 1000), "1 match");
        assert_eq!(format_match_count(5, 1000), "5 matches");
        assert_eq!(format_match_count(1000, 1000), "1000+ matches");
        assert_eq!(format_match_count(1500, 1000), "1000+ matches");
    }
}
