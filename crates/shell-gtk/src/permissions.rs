use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use browser_core::TabId;
use gtk4::glib;
use gtk4::prelude::*;
use webkit6::prelude::*;

const SUPERSEDED_ALLOW_COOLDOWN: Duration = Duration::from_millis(300);

/// Optional callback invoked when the user clicks Allow, returning `false` to fail closed
/// if the tab's authoritative committed origin changed while the prompt was visible.
pub type OriginVerifier = Rc<dyn Fn() -> bool>;

/// Supported browser permission categories surfaced in Cavatina's quiet permission banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermissionKind {
    ScreenShare,
    CameraAndMicrophone,
    Camera,
    Microphone,
    DeviceInfo,
    Notifications,
    Clipboard,
    Geolocation,
    PointerLock,
}

impl PermissionKind {
    /// Human-readable label shown in the permission banner prompt.
    pub fn label(self) -> &'static str {
        match self {
            Self::ScreenShare => "Screen Share",
            Self::CameraAndMicrophone => "Camera & Microphone",
            Self::Camera => "Camera",
            Self::Microphone => "Microphone",
            Self::DeviceInfo => "Camera & Microphone device list",
            Self::Notifications => "Notifications",
            Self::Clipboard => "Clipboard",
            Self::Geolocation => "Location",
            Self::PointerLock => "Pointer Lock",
        }
    }

    /// Symbolic GNOME icon name representing this permission category.
    pub fn icon_name(self) -> &'static str {
        match self {
            Self::ScreenShare => "video-display-symbolic",
            Self::CameraAndMicrophone | Self::Camera | Self::DeviceInfo => "camera-web-symbolic",
            Self::Microphone => "audio-input-microphone-symbolic",
            Self::Notifications => "preferences-system-notifications-symbolic",
            Self::Clipboard => "edit-paste-symbolic",
            Self::Geolocation => "find-location-symbolic",
            Self::PointerLock => "input-mouse-symbolic",
        }
    }
}

fn is_unsafe_display_char(ch: char) -> bool {
    ch == '\0'
        || ch.is_control()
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

fn strip_unsafe_display_chars(raw: &str) -> String {
    raw.chars()
        .filter(|ch| !is_unsafe_display_char(*ch))
        .collect::<String>()
        .trim()
        .to_string()
}

/// Validates a WebView page URI and extracts a sanitized display origin (`host` or `host:port`).
///
/// Security invariant: ONLY returns `Some(origin_display)` for `https://` with a non-empty domain
/// host OR `http://localhost` (with optional port). Rejects non-localhost `http://`, IP addresses,
/// empty/opaque hosts, `cavatina://`, `about:`, `file://`, `blob:`, and `data:`.
pub fn extract_permission_origin(uri: &str) -> Option<String> {
    let parsed = url::Url::parse(uri).ok()?;
    let scheme = parsed.scheme();
    let domain = parsed.domain().filter(|d| !d.is_empty() && *d != ".")?;

    let allowed = match scheme {
        "https" => true,
        "http" => domain.eq_ignore_ascii_case("localhost"),
        _ => false,
    };
    if !allowed {
        return None;
    }

    let raw_origin = match parsed.port() {
        Some(port) => format!("{domain}:{port}"),
        None => domain.to_string(),
    };
    let sanitized = strip_unsafe_display_chars(&raw_origin);
    if sanitized.is_empty() {
        None
    } else {
        Some(sanitized)
    }
}

/// Formats the permission banner prompt while stripping control and BiDi override characters.
pub fn format_permission_prompt(origin: &str, kind: PermissionKind) -> String {
    let sanitized_origin = strip_unsafe_display_chars(origin);
    let display_origin = if sanitized_origin.is_empty() {
        "This site"
    } else {
        sanitized_origin.as_str()
    };
    format!("{display_origin} wants to use {}", kind.label())
}

/// Classifies a WebKit `UserMediaPermissionRequest` into a [`PermissionKind`].
pub fn classify_user_media(audio: bool, video: bool, display: bool) -> Option<PermissionKind> {
    if display {
        Some(PermissionKind::ScreenShare)
    } else if video && audio {
        Some(PermissionKind::CameraAndMicrophone)
    } else if video {
        Some(PermissionKind::Camera)
    } else if audio {
        Some(PermissionKind::Microphone)
    } else {
        None
    }
}

fn classify_permission_request(request: &webkit6::PermissionRequest) -> Option<PermissionKind> {
    if let Some(media) = request.downcast_ref::<webkit6::UserMediaPermissionRequest>() {
        let display = webkit6::functions::user_media_permission_is_for_display_device(media);
        let video = webkit6::functions::user_media_permission_is_for_video_device(media);
        let audio = webkit6::functions::user_media_permission_is_for_audio_device(media);
        return classify_user_media(audio, video, display);
    }
    if request
        .downcast_ref::<webkit6::DeviceInfoPermissionRequest>()
        .is_some()
    {
        return Some(PermissionKind::DeviceInfo);
    }
    if request
        .downcast_ref::<webkit6::NotificationPermissionRequest>()
        .is_some()
    {
        return Some(PermissionKind::Notifications);
    }
    if request
        .downcast_ref::<webkit6::ClipboardPermissionRequest>()
        .is_some()
    {
        return Some(PermissionKind::Clipboard);
    }
    if request
        .downcast_ref::<webkit6::GeolocationPermissionRequest>()
        .is_some()
    {
        return Some(PermissionKind::Geolocation);
    }
    if request
        .downcast_ref::<webkit6::PointerLockPermissionRequest>()
        .is_some()
    {
        return Some(PermissionKind::PointerLock);
    }

    // Other subtypes (MediaKeySystemPermissionRequest, WebsiteDataAccessPermissionRequest,
    // XRPermissionRequest, or unknown types) fail closed.
    None
}

struct PendingPermission {
    origin: String,
    kind: PermissionKind,
    request: webkit6::PermissionRequest,
    verify_origin: Option<OriginVerifier>,
    allow_enabled_at: Option<Instant>,
}

#[derive(Default)]
struct PermissionState {
    pending: HashMap<TabId, PendingPermission>,
    active_tab: Option<TabId>,
}

struct PermissionBarInner {
    revealer: gtk4::Revealer,
    icon: gtk4::Image,
    label: gtk4::Label,
    allow_btn: gtk4::Button,
    cooldown_source: RefCell<Option<glib::SourceId>>,
    state: RefCell<PermissionState>,
}

/// Quiet per-origin permission banner rendered below the header bar using a [`gtk4::Revealer`].
///
/// Tracks at most one pending permission request per tab and fails closed on disallowed origins,
/// unknown request types, superseded requests, cross-origin navigations, and tab closes.
#[derive(Clone)]
pub struct PermissionBar {
    inner: Rc<PermissionBarInner>,
}

/// Returns the permission banner revealer transition duration respecting reduced-motion preferences.
pub fn permission_transition_duration(animations_enabled: bool) -> u32 {
    if animations_enabled { 140 } else { 0 }
}

/// Returns the permission banner revealer transition type respecting reduced-motion preferences.
pub fn permission_transition_type(animations_enabled: bool) -> gtk4::RevealerTransitionType {
    if animations_enabled {
        gtk4::RevealerTransitionType::SlideDown
    } else {
        gtk4::RevealerTransitionType::None
    }
}

impl PermissionBar {
    /// Creates a new hidden `PermissionBar`.
    pub fn new() -> Self {
        let animations_enabled =
            gtk4::Settings::default().is_none_or(|s| s.is_gtk_enable_animations());
        let revealer = gtk4::Revealer::builder()
            .reveal_child(false)
            .transition_type(permission_transition_type(animations_enabled))
            .transition_duration(permission_transition_duration(animations_enabled))
            .build();

        if let Some(settings) = gtk4::Settings::default() {
            let revealer_weak = revealer.downgrade();
            let handler_id = settings.connect_gtk_enable_animations_notify(move |s| {
                if let Some(rev) = revealer_weak.upgrade() {
                    let enabled = s.is_gtk_enable_animations();
                    rev.set_transition_type(permission_transition_type(enabled));
                    rev.set_transition_duration(permission_transition_duration(enabled));
                }
            });
            let handler_slot = Rc::new(RefCell::new(Some(handler_id)));
            revealer.connect_destroy(move |_| {
                if let (Some(id), Some(s)) =
                    (handler_slot.borrow_mut().take(), gtk4::Settings::default())
                {
                    s.disconnect(id);
                }
            });
        }

        let container = gtk4::Box::builder()
            .orientation(gtk4::Orientation::Horizontal)
            .spacing(10)
            .margin_top(6)
            .margin_bottom(6)
            .margin_start(12)
            .margin_end(12)
            .build();
        container.add_css_class("cavatina-permission-bar");

        let icon = gtk4::Image::builder()
            .icon_name("dialog-information-symbolic")
            .build();

        let label = gtk4::Label::builder()
            .hexpand(true)
            .xalign(0.0)
            .ellipsize(gtk4::pango::EllipsizeMode::End)
            .single_line_mode(true)
            .build();

        let deny_btn = gtk4::Button::with_label("Deny");
        deny_btn.add_css_class("flat");

        let allow_btn = gtk4::Button::with_label("Allow");
        allow_btn.add_css_class("suggested-action");

        container.append(&icon);
        container.append(&label);
        container.append(&deny_btn);
        container.append(&allow_btn);
        revealer.set_child(Some(&container));

        let inner = Rc::new(PermissionBarInner {
            revealer: revealer.clone(),
            icon,
            label,
            allow_btn: allow_btn.clone(),
            cooldown_source: RefCell::new(None),
            state: RefCell::new(PermissionState::default()),
        });

        {
            let weak_destroy = Rc::downgrade(&inner);
            revealer.connect_destroy(move |_| {
                if let Some(inner) = weak_destroy.upgrade()
                    && let Some(src) = inner.cooldown_source.borrow_mut().take()
                {
                    src.remove();
                }
            });
        }

        let weak_deny = Rc::downgrade(&inner);
        deny_btn.connect_clicked(move |_| {
            if let Some(inner) = weak_deny.upgrade() {
                Self { inner }.resolve_active(false);
            }
        });

        let weak_allow = Rc::downgrade(&inner);
        allow_btn.connect_clicked(move |_| {
            if let Some(inner) = weak_allow.upgrade() {
                Self { inner }.resolve_active(true);
            }
        });

        Self { inner }
    }

    /// Returns the root [`gtk4::Revealer`] widget to place in the window layout.
    pub fn widget(&self) -> &gtk4::Revealer {
        &self.inner.revealer
    }

    /// Handles an incoming WebKit `permission-request` signal for `tab_id` with an optional
    /// authoritative origin verifier invoked when the user clicks Allow.
    ///
    /// Always returns `true` so WebKit never falls back to default dialogs.
    /// Superseding an already-visible prompt on the active tab triggers a brief Allow cooldown
    /// to prevent accidental clickjacking / tap-through grants.
    pub fn handle_request_with_verifier(
        &self,
        tab_id: TabId,
        uri: &str,
        request: &webkit6::PermissionRequest,
        verify_origin: Option<OriginVerifier>,
    ) -> bool {
        let Some(origin) = extract_permission_origin(uri) else {
            tracing::debug!(?tab_id, "denying permission request for disallowed origin");
            request.deny();
            return true;
        };

        let Some(kind) = classify_permission_request(request) else {
            tracing::debug!(?tab_id, "denying unsupported WebKit permission request");
            request.deny();
            return true;
        };

        let (superseded, trigger_cooldown) = {
            let mut state = self.inner.state.borrow_mut();
            let was_active_prompt =
                state.active_tab == Some(tab_id) && state.pending.contains_key(&tab_id);
            let allow_enabled_at =
                was_active_prompt.then(|| Instant::now() + SUPERSEDED_ALLOW_COOLDOWN);
            let old = state.pending.insert(
                tab_id,
                PendingPermission {
                    origin,
                    kind,
                    request: request.clone(),
                    verify_origin,
                    allow_enabled_at,
                },
            );
            (old, was_active_prompt)
        };

        // Drop RefCell borrow before calling into WebKit to avoid re-entrancy panics.
        if let Some(old) = superseded {
            old.request.deny();
        }

        if trigger_cooldown {
            self.start_allow_cooldown();
        }

        self.refresh_banner();
        true
    }

    fn start_allow_cooldown(&self) {
        if let Some(src) = self.inner.cooldown_source.borrow_mut().take() {
            src.remove();
        }
        self.inner.allow_btn.set_sensitive(false);
        let weak = Rc::downgrade(&self.inner);
        let source_id = glib::timeout_add_local_once(SUPERSEDED_ALLOW_COOLDOWN, move || {
            if let Some(inner) = weak.upgrade() {
                inner.cooldown_source.borrow_mut().take();
                inner.allow_btn.set_sensitive(true);
            }
        });
        *self.inner.cooldown_source.borrow_mut() = Some(source_id);
    }

    /// Updates the currently visible tab and synchronizes banner visibility to its pending request.
    pub fn set_active_tab(&self, tab_id: Option<TabId>) {
        self.inner.state.borrow_mut().active_tab = tab_id;
        self.refresh_banner();
    }

    /// Denies and clears any pending permission request for `tab_id`.
    pub fn deny_for_tab(&self, tab_id: TabId) {
        let removed = self.inner.state.borrow_mut().pending.remove(&tab_id);
        if let Some(pending) = removed {
            pending.request.deny();
        }
        self.refresh_banner();
    }

    /// Denies and clears all pending permission requests across all tabs (e.g. on window close).
    pub fn deny_all(&self) {
        let drained: Vec<PendingPermission> = self
            .inner
            .state
            .borrow_mut()
            .pending
            .drain()
            .map(|(_, pending)| pending)
            .collect();
        for pending in drained {
            pending.request.deny();
        }
        self.refresh_banner();
    }

    fn resolve_active(&self, allow: bool) {
        if allow {
            let in_cooldown = {
                let state = self.inner.state.borrow();
                state
                    .active_tab
                    .and_then(|tab_id| state.pending.get(&tab_id))
                    .and_then(|pending| pending.allow_enabled_at)
                    .is_some_and(|enabled_at| Instant::now() < enabled_at)
            };
            if in_cooldown {
                return;
            }
        }

        let resolved = {
            let mut state = self.inner.state.borrow_mut();
            state
                .active_tab
                .and_then(|tab_id| state.pending.remove(&tab_id))
        };

        if let Some(pending) = resolved {
            if allow {
                let origin_ok = pending.verify_origin.as_ref().is_none_or(|verify| verify());
                if origin_ok {
                    pending.request.allow();
                } else {
                    tracing::warn!("denying permission grant after authoritative origin changed");
                    pending.request.deny();
                }
            } else {
                pending.request.deny();
            }
        }

        self.refresh_banner();
    }

    fn refresh_banner(&self) {
        let display = {
            let state = self.inner.state.borrow();
            state
                .active_tab
                .and_then(|tab_id| state.pending.get(&tab_id))
                .map(|pending| {
                    (
                        pending.kind,
                        format_permission_prompt(&pending.origin, pending.kind),
                        pending.allow_enabled_at,
                    )
                })
        };

        if let Some((kind, prompt, allow_enabled_at)) = display {
            let cooling_down = allow_enabled_at.is_some_and(|t| Instant::now() < t);
            self.inner.allow_btn.set_sensitive(!cooling_down);
            self.inner.icon.set_icon_name(Some(kind.icon_name()));
            self.inner.label.set_text(&prompt);
            self.inner.revealer.set_reveal_child(true);
        } else {
            if let Some(src) = self.inner.cooldown_source.borrow_mut().take() {
                src.remove();
            }
            self.inner.allow_btn.set_sensitive(true);
            self.inner.revealer.set_reveal_child(false);
        }
    }
}

impl Default for PermissionBar {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_permission_origin_accepts_https_and_localhost() {
        assert_eq!(
            extract_permission_origin("https://meet.google.com/abc"),
            Some("meet.google.com".to_string())
        );
        assert_eq!(
            extract_permission_origin("https://example.com:8443/x"),
            Some("example.com:8443".to_string())
        );
        assert_eq!(
            extract_permission_origin("https://example.com:443/x"),
            Some("example.com".to_string())
        );
        assert_eq!(
            extract_permission_origin("http://localhost:3000/test"),
            Some("localhost:3000".to_string())
        );
        assert_eq!(
            extract_permission_origin("http://localhost/app"),
            Some("localhost".to_string())
        );
    }

    #[test]
    fn extract_permission_origin_rejects_insecure_and_non_domain_uris() {
        assert_eq!(extract_permission_origin("http://example.com"), None);
        assert_eq!(
            extract_permission_origin("http://localhost.evil.com/x"),
            None
        );
        assert_eq!(extract_permission_origin("cavatina://speeddial"), None);
        assert_eq!(extract_permission_origin("file:///etc/passwd"), None);
        assert_eq!(extract_permission_origin("about:blank"), None);
        assert_eq!(extract_permission_origin("https://127.0.0.1/x"), None);
        assert_eq!(extract_permission_origin("https://[::1]/x"), None);
        assert_eq!(
            extract_permission_origin("blob:https://example.com/1234"),
            None
        );
        assert_eq!(extract_permission_origin("data:text/html,hi"), None);
        assert_eq!(extract_permission_origin("https://"), None);
        assert_eq!(extract_permission_origin(""), None);
    }

    #[test]
    fn classify_user_media_maps_all_combinations() {
        assert_eq!(
            classify_user_media(false, false, true),
            Some(PermissionKind::ScreenShare)
        );
        assert_eq!(
            classify_user_media(true, true, true),
            Some(PermissionKind::ScreenShare)
        );
        assert_eq!(
            classify_user_media(true, true, false),
            Some(PermissionKind::CameraAndMicrophone)
        );
        assert_eq!(
            classify_user_media(false, true, false),
            Some(PermissionKind::Camera)
        );
        assert_eq!(
            classify_user_media(true, false, false),
            Some(PermissionKind::Microphone)
        );
        assert_eq!(classify_user_media(false, false, false), None);
    }

    #[test]
    fn format_permission_prompt_strips_bidi_and_control_chars() {
        let spoofed =
            "evil.com\u{202E}moc.elgoog\r\n\t\0\u{200E}\u{200F}\u{2066}\u{2069}\u{061C}\u{FEFF}";
        assert_eq!(
            format_permission_prompt(spoofed, PermissionKind::Camera),
            "evil.commoc.elgoog wants to use Camera"
        );
        assert_eq!(
            format_permission_prompt("meet.google.com", PermissionKind::CameraAndMicrophone),
            "meet.google.com wants to use Camera & Microphone"
        );
        assert_eq!(
            format_permission_prompt("\u{202E}\r\n", PermissionKind::Geolocation),
            "This site wants to use Location"
        );
    }

    #[test]
    fn permission_transition_respects_reduced_motion() {
        assert_eq!(permission_transition_duration(true), 140);
        assert_eq!(
            permission_transition_type(true),
            gtk4::RevealerTransitionType::SlideDown
        );
        assert_eq!(permission_transition_duration(false), 0);
        assert_eq!(
            permission_transition_type(false),
            gtk4::RevealerTransitionType::None
        );
    }
}
