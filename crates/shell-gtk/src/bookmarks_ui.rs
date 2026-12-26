use std::cell::{Cell, RefCell};
use std::rc::Rc;

use browser_core::{CoreError, Storage, redact_error_for_log};
use gtk4::prelude::*;

type ActiveTabFn = Rc<dyn Fn() -> Option<(String, String)>>;

const ICON_STARRED: &str = "starred-symbolic";
const ICON_NON_STARRED: &str = "non-starred-symbolic";
const CSS_STAR_ACTIVE: &str = "cavatina-star-active";

fn should_auto_bookmark_on_show(is_private: bool) -> bool {
    !is_private
}

/// Strips control characters and Unicode BiDi/BOM format characters from bookmark titles.
pub fn sanitize_bookmark_title(raw: &str) -> String {
    raw.chars()
        .filter(|ch| {
            !ch.is_control()
                && !matches!(
                    *ch,
                    '\u{202A}'..='\u{202E}'
                        | '\u{2066}'..='\u{2069}'
                        | '\u{200E}'
                        | '\u{200F}'
                        | '\u{061C}'
                        | '\u{FEFF}'
                )
        })
        .collect::<String>()
        .trim()
        .to_owned()
}

/// Returns `true` iff `uri` is an `http` or `https` URL with a non-empty host.
pub fn is_bookmarkable_url(uri: &str) -> bool {
    let Ok(parsed) = url::Url::parse(uri) else {
        return false;
    };
    matches!(parsed.scheme(), "http" | "https")
        && parsed.host_str().is_some_and(|host| !host.is_empty())
}

/// Inserts a new bookmark or updates an existing bookmark matching `url`.
///
/// Rejects non-bookmarkable URLs with [`CoreError::InvalidState`].
pub fn upsert_bookmark(
    storage: &Storage,
    url: &str,
    title: &str,
    is_speed_dial: bool,
) -> browser_core::Result<i64> {
    if !is_bookmarkable_url(url) {
        return Err(CoreError::InvalidState("URL is not bookmarkable".into()));
    }

    let cleaned = sanitize_bookmark_title(title);
    let effective_title = if cleaned.is_empty() {
        url
    } else {
        cleaned.as_str()
    };

    if let Some(existing) = storage.find_bookmark_by_url(url)? {
        storage.update_bookmark(existing.id, effective_title, is_speed_dial)?;
        Ok(existing.id)
    } else {
        storage.add_bookmark(effective_title, url, "", is_speed_dial)
    }
}

struct SyncGuard {
    flag: Rc<Cell<bool>>,
}

impl SyncGuard {
    fn enter(flag: &Rc<Cell<bool>>) -> Self {
        flag.set(true);
        Self {
            flag: Rc::clone(flag),
        }
    }
}

impl Drop for SyncGuard {
    fn drop(&mut self) {
        self.flag.set(false);
    }
}

struct BookmarkButtonInner {
    button: gtk4::MenuButton,
    popover: gtk4::Popover,
    heading: gtk4::Label,
    title_entry: gtk4::Entry,
    speed_dial_check: gtk4::CheckButton,
    storage: Rc<Storage>,
    is_private: bool,
    get_active_tab: ActiveTabFn,
    active_url: RefCell<Option<String>>,
    syncing: Rc<Cell<bool>>,
}

/// Header bar bookmark star button and compact bookmark editor popover (`Ctrl+D`).
#[derive(Clone)]
pub struct BookmarkButton {
    inner: Rc<BookmarkButtonInner>,
}

impl BookmarkButton {
    /// Creates a new header bar bookmark star [`gtk4::MenuButton`] with an attached compact editor popover.
    pub fn new(storage: Rc<Storage>, is_private: bool, get_active_tab: ActiveTabFn) -> Self {
        let button = gtk4::MenuButton::new();
        button.set_icon_name(ICON_NON_STARRED);
        button.add_css_class("flat");
        button.add_css_class("circular");
        button.add_css_class("cavatina-omnibox-star");
        button.set_halign(gtk4::Align::End);
        button.set_valign(gtk4::Align::Center);
        button.set_margin_end(4);
        button.set_visible(false);
        button.set_tooltip_text(Some("Bookmark this page (Ctrl+D)"));
        button.update_property(&[gtk4::accessible::Property::Label("Bookmark this page")]);

        let popover = gtk4::Popover::new();
        popover.set_width_request(290);
        popover.add_css_class("cavatina-bookmark-popover");

        let root = gtk4::Box::new(gtk4::Orientation::Vertical, 10);
        root.set_margin_top(12);
        root.set_margin_bottom(12);
        root.set_margin_start(12);
        root.set_margin_end(12);

        let heading = gtk4::Label::new(Some("Bookmark"));
        heading.add_css_class("heading");
        heading.set_xalign(0.0);

        let title_entry = gtk4::Entry::builder().placeholder_text("Title").build();

        let speed_dial_check = gtk4::CheckButton::with_label("Pin to Speed Dial");

        let actions = gtk4::Box::new(gtk4::Orientation::Horizontal, 8);
        actions.set_halign(gtk4::Align::End);

        let remove_btn = gtk4::Button::with_label("Remove");
        remove_btn.add_css_class("flat");
        remove_btn.add_css_class("destructive-action");

        let done_btn = gtk4::Button::with_label("Done");
        done_btn.add_css_class("suggested-action");

        actions.append(&remove_btn);
        actions.append(&done_btn);

        root.append(&heading);
        root.append(&title_entry);
        root.append(&speed_dial_check);
        root.append(&actions);

        popover.set_child(Some(&root));
        button.set_popover(Some(&popover));

        let inner = Rc::new(BookmarkButtonInner {
            button,
            popover: popover.clone(),
            heading,
            title_entry: title_entry.clone(),
            speed_dial_check: speed_dial_check.clone(),
            storage,
            is_private,
            get_active_tab,
            active_url: RefCell::new(None),
            syncing: Rc::new(Cell::new(false)),
        });

        let weak = Rc::downgrade(&inner);
        popover.connect_show(move |pop| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            let controller = BookmarkButton { inner };
            let Some((url, page_title)) = (controller.inner.get_active_tab)() else {
                *controller.inner.active_url.borrow_mut() = None;
                pop.popdown();
                return;
            };
            if !is_bookmarkable_url(&url) {
                *controller.inner.active_url.borrow_mut() = None;
                pop.popdown();
                return;
            }

            let _guard = SyncGuard::enter(&controller.inner.syncing);
            *controller.inner.active_url.borrow_mut() = Some(url.clone());

            match controller.inner.storage.find_bookmark_by_url(&url) {
                Ok(Some(saved)) => {
                    controller.inner.heading.set_text("Edit Bookmark");
                    controller.inner.title_entry.set_text(&saved.title);
                    controller
                        .inner
                        .speed_dial_check
                        .set_active(saved.is_speed_dial);
                }
                Ok(None) => {
                    if should_auto_bookmark_on_show(controller.inner.is_private)
                        && let Err(err) =
                            upsert_bookmark(&controller.inner.storage, &url, &page_title, false)
                    {
                        let safe_err =
                            redact_error_for_log(&err.to_string(), controller.inner.is_private);
                        tracing::warn!(err = %safe_err, "failed to auto-bookmark active page");
                    }
                    let cleaned = sanitize_bookmark_title(&page_title);
                    let effective_title = if cleaned.is_empty() {
                        url.as_str()
                    } else {
                        cleaned.as_str()
                    };
                    controller.inner.heading.set_text("Bookmark");
                    controller.inner.title_entry.set_text(effective_title);
                    controller.inner.speed_dial_check.set_active(false);
                }
                Err(err) => {
                    let safe_err =
                        redact_error_for_log(&err.to_string(), controller.inner.is_private);
                    tracing::warn!(err = %safe_err, "failed to query bookmark state");
                    controller.inner.heading.set_text("Bookmark");
                    controller
                        .inner
                        .title_entry
                        .set_text(&sanitize_bookmark_title(&page_title));
                    controller.inner.speed_dial_check.set_active(false);
                }
            }

            controller.sync_for_url(&url);
            controller.inner.title_entry.grab_focus();
        });

        let weak = Rc::downgrade(&inner);
        popover.connect_closed(move |_| {
            if let Some(inner) = weak.upgrade() {
                *inner.active_url.borrow_mut() = None;
            }
        });

        let weak = Rc::downgrade(&inner);
        speed_dial_check.connect_toggled(move |check| {
            let Some(inner) = weak.upgrade() else {
                return;
            };
            if inner.syncing.get() {
                return;
            }
            let controller = BookmarkButton { inner };
            let Some(url) = controller.current_target_url() else {
                return;
            };
            if let Ok(Some(existing)) = controller.inner.storage.find_bookmark_by_url(&url) {
                let entry_title = controller.inner.title_entry.text();
                let effective_title = if entry_title.trim().is_empty() {
                    existing.title.as_str()
                } else {
                    entry_title.trim()
                };
                if let Err(err) = controller.inner.storage.update_bookmark(
                    existing.id,
                    effective_title,
                    check.is_active(),
                ) {
                    let safe_err =
                        redact_error_for_log(&err.to_string(), controller.inner.is_private);
                    tracing::warn!(err = %safe_err, "failed to update speed dial pin state");
                }
            }
        });

        let weak = Rc::downgrade(&inner);
        done_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                BookmarkButton { inner }.save_and_close();
            }
        });

        let weak = Rc::downgrade(&inner);
        title_entry.connect_activate(move |_| {
            if let Some(inner) = weak.upgrade() {
                BookmarkButton { inner }.save_and_close();
            }
        });

        let weak = Rc::downgrade(&inner);
        remove_btn.connect_clicked(move |_| {
            if let Some(inner) = weak.upgrade() {
                BookmarkButton { inner }.remove_and_close();
            }
        });

        Self { inner }
    }

    /// Returns the underlying header bar [`gtk4::MenuButton`].
    pub fn button(&self) -> &gtk4::MenuButton {
        &self.inner.button
    }

    /// Synchronizes the star icon, CSS state, and visibility for `uri`.
    ///
    /// Hides the star entirely on internal/non-bookmarkable pages (e.g. Speed Dial)
    /// to keep the URL bar visually calm.
    pub fn sync_for_url(&self, uri: &str) {
        if !is_bookmarkable_url(uri) {
            self.inner.button.set_icon_name(ICON_NON_STARRED);
            self.inner.button.remove_css_class(CSS_STAR_ACTIVE);
            self.inner.button.set_visible(false);
            return;
        }

        self.inner.button.set_visible(true);
        self.inner.button.set_sensitive(true);
        match self.inner.storage.find_bookmark_by_url(uri) {
            Ok(Some(_)) => {
                self.inner.button.set_icon_name(ICON_STARRED);
                self.inner.button.add_css_class(CSS_STAR_ACTIVE);
                self.inner
                    .button
                    .set_tooltip_text(Some("Edit bookmark (Ctrl+D)"));
                self.inner
                    .button
                    .update_property(&[gtk4::accessible::Property::Label("Edit bookmark")]);
            }
            Ok(None) => {
                self.inner.button.set_icon_name(ICON_NON_STARRED);
                self.inner.button.remove_css_class(CSS_STAR_ACTIVE);
                self.inner
                    .button
                    .set_tooltip_text(Some("Bookmark this page (Ctrl+D)"));
                self.inner
                    .button
                    .update_property(&[gtk4::accessible::Property::Label("Bookmark this page")]);
            }
            Err(err) => {
                let safe_err = redact_error_for_log(&err.to_string(), self.inner.is_private);
                tracing::warn!(err = %safe_err, "failed to check bookmark status for URL");
                self.inner.button.set_icon_name(ICON_NON_STARRED);
                self.inner.button.remove_css_class(CSS_STAR_ACTIVE);
                self.inner
                    .button
                    .set_tooltip_text(Some("Bookmark this page (Ctrl+D)"));
                self.inner
                    .button
                    .update_property(&[gtk4::accessible::Property::Label("Bookmark this page")]);
            }
        }
    }

    /// Opens (or closes if already open) the bookmark popover for the active tab (`Ctrl+D`).
    pub fn toggle_or_open(&self) {
        let Some((url, _)) = (self.inner.get_active_tab)() else {
            return;
        };
        if !is_bookmarkable_url(&url) {
            return;
        }
        if self.inner.popover.is_visible() {
            self.inner.popover.popdown();
        } else {
            self.inner.button.set_visible(true);
            self.inner.button.popup();
        }
    }

    fn current_target_url(&self) -> Option<String> {
        let stored = self.inner.active_url.borrow().clone();
        stored.or_else(|| (self.inner.get_active_tab)().map(|(url, _)| url))
    }

    fn save_and_close(&self) {
        if let Some(url) = self.current_target_url()
            && is_bookmarkable_url(&url)
        {
            let title = self.inner.title_entry.text();
            let is_speed_dial = self.inner.speed_dial_check.is_active();
            if let Err(err) = upsert_bookmark(&self.inner.storage, &url, &title, is_speed_dial) {
                let safe_err = redact_error_for_log(&err.to_string(), self.inner.is_private);
                tracing::warn!(err = %safe_err, "failed to save bookmark");
            }
            self.sync_for_url(&url);
        }
        self.inner.popover.popdown();
    }

    fn remove_and_close(&self) {
        if let Some(url) = self.current_target_url() {
            if let Err(err) = self.inner.storage.delete_bookmark_by_url(&url) {
                let safe_err = redact_error_for_log(&err.to_string(), self.inner.is_private);
                tracing::warn!(err = %safe_err, "failed to remove bookmark");
            }
            self.sync_for_url(&url);
        }
        self.inner.popover.popdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_is_bookmarkable_url() {
        assert!(is_bookmarkable_url("https://example.com/path?q=1"));
        assert!(is_bookmarkable_url("http://localhost:8080"));
        assert!(!is_bookmarkable_url("cavatina://speeddial"));
        assert!(!is_bookmarkable_url("about:blank"));
        assert!(!is_bookmarkable_url("javascript:alert(1)"));
        assert!(!is_bookmarkable_url("file:///etc/passwd"));
        assert!(!is_bookmarkable_url("data:text/html,<h1>Hi</h1>"));
        assert!(!is_bookmarkable_url(""));
    }

    #[test]
    fn test_upsert_bookmark_creates_updates_and_rejects() -> browser_core::Result<()> {
        let storage = Storage::open_in_memory()?;

        let first_id = upsert_bookmark(&storage, "https://example.com", "  Example Site  ", false)?;
        let saved = storage
            .find_bookmark_by_url("https://example.com")?
            .ok_or_else(|| CoreError::NotFound("expected inserted bookmark".into()))?;
        assert_eq!(saved.id, first_id);
        assert_eq!(saved.title, "Example Site");
        assert!(!saved.is_speed_dial);

        let second_id = upsert_bookmark(&storage, "https://example.com", "Renamed", true)?;
        assert_eq!(second_id, first_id);
        let updated = storage
            .find_bookmark_by_url("https://example.com")?
            .ok_or_else(|| CoreError::NotFound("expected updated bookmark".into()))?;
        assert_eq!(updated.title, "Renamed");
        assert!(updated.is_speed_dial);
        assert_eq!(storage.list_bookmarks()?.len(), 1);

        let fallback_id = upsert_bookmark(&storage, "https://rust-lang.org", "   ", false)?;
        let fallback = storage
            .find_bookmark_by_url("https://rust-lang.org")?
            .ok_or_else(|| CoreError::NotFound("expected fallback-title bookmark".into()))?;
        assert_eq!(fallback.id, fallback_id);
        assert_eq!(fallback.title, "https://rust-lang.org");

        assert!(upsert_bookmark(&storage, "cavatina://speeddial", "Speed Dial", false).is_err());
        assert!(upsert_bookmark(&storage, "about:blank", "Blank", false).is_err());
        assert!(upsert_bookmark(&storage, "", "Empty", false).is_err());
        assert_eq!(storage.list_bookmarks()?.len(), 2);

        Ok(())
    }

    #[test]
    fn private_bookmark_popover_does_not_auto_bookmark_and_sanitizes_title() {
        assert!(should_auto_bookmark_on_show(false));
        assert!(!should_auto_bookmark_on_show(true));
        assert_eq!(
            sanitize_bookmark_title("  Hello\u{202E}World\u{0007}\n "),
            "HelloWorld"
        );
    }

    #[test]
    fn upsert_bookmark_error_does_not_leak_url() -> Result<(), Box<dyn std::error::Error>> {
        let storage = Storage::open_in_memory()?;
        let secret = "file:///home/victim/secret.html?token=abc";
        let err = upsert_bookmark(&storage, secret, "Title", false)
            .err()
            .ok_or("expected error for non-bookmarkable URL")?
            .to_string();
        assert!(!err.contains("victim"));
        assert!(!err.contains("token"));
        assert!(!err.contains("secret.html"));
        Ok(())
    }
}
