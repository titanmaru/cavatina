use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::adblock_ui::AdblockManager;
use adw::prelude::*;
use browser_core::{redact_error_for_log, redact_host_for_log, redact_uri_for_log};
use gtk4::prelude::*;
use libadwaita as adw;
use passkey_bridge::{
    PasskeyError, PasskeySession, PasskeyUiEvent, QrMatrix, parse_js_request, start_cable_ceremony,
    validate_origin,
};
use webkit6::prelude::*;

const HANDLER_NAME: &str = "cavatinaWebAuthn";
const WEBAUTHN_SHIM_TEMPLATE: &str = include_str!("webauthn_shim.js");
const MAX_BRIDGE_PAYLOAD_BYTES: usize = 65_536;
const QR_DISPLAY_SIZE: i32 = 240;
const QR_QUIET_MODULES: usize = 4;

/// Pure generation-fenced state machine enforcing single-flight passkey ceremonies,
/// stale-completion immunity, and exactly-once terminal transitions.
#[derive(Debug, Default)]
struct CeremonyGate {
    next_id: u64,
    active: Option<(u64, String)>,
}

impl CeremonyGate {
    fn try_begin(&mut self, origin_ascii: String) -> Option<u64> {
        if self.active.is_some() {
            return None;
        }
        self.next_id = self.next_id.saturating_add(1);
        let id = self.next_id;
        self.active = Some((id, origin_ascii));
        Some(id)
    }

    fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Returns `Some(id)` if an active ceremony should be cancelled due to origin change.
    fn active_id_if_origin_changed(&self, new_origin: Option<&str>) -> Option<u64> {
        let (id, active_origin) = self.active.as_ref()?;
        if new_origin != Some(active_origin.as_str()) {
            Some(*id)
        } else {
            None
        }
    }

    /// Returns the currently active ceremony ID, if any.
    fn active_id(&self) -> Option<u64> {
        self.active.as_ref().map(|(id, _)| *id)
    }

    /// Finishes `id` only if it is still the active ceremony. Returns `true` if `id`
    /// transitioned from active -> finished, or `false` if `id` was already finished/stale.
    fn finish_if_current(&mut self, id: u64) -> bool {
        if self
            .active
            .as_ref()
            .is_some_and(|(active_id, _)| *active_id == id)
        {
            self.active = None;
            true
        } else {
            false
        }
    }
}

struct ActiveCeremonyUi {
    id: u64,
    dialog: adw::Dialog,
    session: Rc<RefCell<Option<PasskeySession>>>,
    reply: webkit6::ScriptMessageReply,
    replied: Rc<Cell<bool>>,
}

impl ActiveCeremonyUi {
    fn reject_once(&self, message: &str) -> bool {
        if self.replied.replace(true) {
            return false;
        }
        self.reply.return_error_message(message);
        true
    }

    fn resolve_once(&self, jsc_ctx: &webkit6::javascriptcore::Context, json: &str) -> bool {
        if self.replied.replace(true) {
            return false;
        }
        let js_val = webkit6::javascriptcore::Value::new_string(jsc_ctx, Some(json));
        self.reply.return_value(&js_val);
        true
    }

    fn cancel_session_and_close_dialog(&self) {
        if let Some(mut active) = self.session.borrow_mut().take() {
            active.cancel();
        }
        self.dialog.close();
    }
}

struct TabCeremonySlot {
    gate: CeremonyGate,
    ui: Option<Rc<ActiveCeremonyUi>>,
}

impl TabCeremonySlot {
    fn new() -> Self {
        Self {
            gate: CeremonyGate::default(),
            ui: None,
        }
    }

    fn take_if_current(&mut self, id: u64) -> Option<Rc<ActiveCeremonyUi>> {
        if !self.gate.finish_if_current(id) {
            return None;
        }
        let ui = self.ui.take()?;
        if ui.id == id { Some(ui) } else { None }
    }
}

fn cancel_ceremony_if_current(
    slot: &Rc<RefCell<TabCeremonySlot>>,
    ceremony_id: u64,
    reason_log: Option<&str>,
) {
    let taken = slot.borrow_mut().take_if_current(ceremony_id);
    if let Some(active) = taken {
        if let Some(msg) = reason_log {
            tracing::info!("{msg}");
        }
        active.reject_once(&PasskeyError::Cancelled.dom_error_string());
        active.cancel_session_and_close_dialog();
    }
}

/// Tracks the last committed top-frame URI for a WebView so security decisions
/// (WebAuthn, permissions, history) never trust a provisional target before `LoadEvent::Committed`.
#[derive(Clone, Default)]
pub struct CommittedOriginState {
    inner: Rc<RefCell<CommittedOriginInner>>,
}

#[derive(Default)]
struct CommittedOriginInner {
    committed_uri: Option<String>,
    provisional: bool,
}

impl CommittedOriginState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn on_load_started(&self) {
        self.inner.borrow_mut().provisional = true;
    }

    pub fn on_load_redirected(&self) {
        self.inner.borrow_mut().provisional = true;
    }

    pub fn on_load_committed(&self, uri: &str) {
        let mut st = self.inner.borrow_mut();
        st.committed_uri = (!uri.is_empty()).then(|| uri.to_owned());
        st.provisional = false;
    }

    /// Updates the committed URI only when not provisional and the origin is unchanged
    /// (e.g. SPA `history.pushState` / hash navigation).
    pub fn on_same_origin_uri_notify(&self, uri: &str) -> bool {
        let mut st = self.inner.borrow_mut();
        if st.provisional {
            return false;
        }
        let Some(prev) = st.committed_uri.as_deref() else {
            return false;
        };
        let prev_origin = url::Url::parse(prev)
            .ok()
            .map(|u| u.origin().ascii_serialization());
        let next_origin = url::Url::parse(uri)
            .ok()
            .map(|u| u.origin().ascii_serialization());
        if prev_origin.is_some() && prev_origin == next_origin {
            st.committed_uri = Some(uri.to_owned());
            true
        } else {
            false
        }
    }

    pub fn authoritative_uri(&self, view_uri: Option<&str>) -> String {
        let st = self.inner.borrow();
        resolve_authoritative_uri(st.committed_uri.as_deref(), st.provisional, view_uri)
    }
}

/// Resolves the authoritative top-frame URI for security decisions.
///
/// While a load is provisional, returns the last committed URI (or empty string if none).
/// When not provisional, only accepts `view_uri` if it shares the exact origin of `committed_uri`.
pub fn resolve_authoritative_uri(
    committed_uri: Option<&str>,
    provisional: bool,
    view_uri: Option<&str>,
) -> String {
    if provisional {
        return committed_uri.unwrap_or_default().to_owned();
    }
    if let Some(committed) = committed_uri.filter(|u| !u.is_empty()) {
        if let Some(live) = view_uri.filter(|u| !u.is_empty()) {
            let committed_origin = url::Url::parse(committed)
                .ok()
                .map(|u| u.origin().ascii_serialization());
            let live_origin = url::Url::parse(live)
                .ok()
                .map(|u| u.origin().ascii_serialization());
            if committed_origin.is_some() && committed_origin == live_origin {
                return live.to_owned();
            }
        }
        return committed.to_owned();
    }
    String::new()
}

/// Creates a `WebView` with Cavatina's hardened native Rust WebAuthn caBLEv2 bridge
/// and adblock content filters attached, optionally bound to an ephemeral `NetworkSession`.
pub fn create_webauthn_webview(
    parent_window: &gtk4::glib::WeakRef<adw::ApplicationWindow>,
    adblock: &AdblockManager,
    network_session: Option<&webkit6::NetworkSession>,
    is_private: bool,
    committed_origin: &CommittedOriginState,
) -> webkit6::WebView {
    let ucm = webkit6::UserContentManager::new();
    adblock.attach(&ucm);

    let build_view = |ucm: &webkit6::UserContentManager| {
        let mut builder = webkit6::WebView::builder().user_content_manager(ucm);
        if let Some(session) = network_session {
            builder = builder.network_session(session);
        }
        builder.build()
    };

    let Some(bridge_token) = generate_bridge_token() else {
        tracing::error!("OS CSPRNG unavailable; WebAuthn bridge disabled for this tab");
        return build_view(&ucm);
    };

    let shim_source = WEBAUTHN_SHIM_TEMPLATE.replace("{{BRIDGE_TOKEN}}", &bridge_token);

    let shim = webkit6::UserScript::new(
        &shim_source,
        webkit6::UserContentInjectedFrames::TopFrame,
        webkit6::UserScriptInjectionTime::Start,
        &["https://*/*", "http://localhost/*", "http://localhost:*/*"],
        &[],
    );
    ucm.add_script(&shim);
    ucm.register_script_message_handler_with_reply(HANDLER_NAME, None);

    let webview = build_view(&ucm);

    let ceremony_slot: Rc<RefCell<TabCeremonySlot>> = Rc::new(RefCell::new(TabCeremonySlot::new()));

    // Auto-cancel any active passkey ceremony if the tab navigates to a different origin.
    {
        let ceremony_slot = Rc::clone(&ceremony_slot);
        webview.connect_uri_notify(move |view| {
            let cancel_id = {
                let new_origin = view
                    .uri()
                    .and_then(|u| validate_origin(u.as_str()).ok())
                    .map(|o| o.origin().ascii_serialization());
                ceremony_slot
                    .borrow()
                    .gate
                    .active_id_if_origin_changed(new_origin.as_deref())
            };

            if let Some(id) = cancel_id {
                cancel_ceremony_if_current(
                    &ceremony_slot,
                    id,
                    Some("cancelling passkey ceremony after cross-origin navigation"),
                );
            }
        });
    }

    // Auto-cancel if the WebView is destroyed (tab closed mid-ceremony).
    {
        let ceremony_slot = Rc::clone(&ceremony_slot);
        webview.connect_destroy(move |_| {
            let cancel_id = ceremony_slot.borrow().gate.active_id();
            if let Some(id) = cancel_id {
                cancel_ceremony_if_current(&ceremony_slot, id, None);
            }
        });
    }

    let webview_weak = webview.downgrade();
    let window_weak = parent_window.clone();
    let slot_for_msg = Rc::clone(&ceremony_slot);
    let committed_for_msg = committed_origin.clone();

    ucm.connect_script_message_with_reply_received(
        Some(HANDLER_NAME),
        move |_ucm, value, reply| {
            let Some(view) = webview_weak.upgrade() else {
                reply.return_error_message("NotAllowedError: Browser tab is no longer available");
                return true;
            };

            let Some(jsc_ctx) = value.context() else {
                reply.return_error_message("OperationError: Missing JavaScript context");
                return true;
            };

            let raw_json = value.to_str();
            if raw_json.len() > MAX_BRIDGE_PAYLOAD_BYTES {
                tracing::warn!(len = raw_json.len(), "rejected oversized WebAuthn payload");
                reply.return_error_message("TypeError: WebAuthn payload exceeds maximum size");
                return true;
            }

            // Authenticate the per-WebView TopFrame secret token (blocks cross-origin iframes).
            if !verify_envelope_token(raw_json.as_str(), &bridge_token) {
                tracing::warn!("rejected WebAuthn bridge message with missing or invalid token");
                reply.return_error_message(
                    "SecurityError: Cross-origin frame WebAuthn request rejected",
                );
                return true;
            }

            if slot_for_msg.borrow().gate.is_active() {
                reply.return_error_message(
                    "OperationError: A passkey request is already in progress in this tab",
                );
                return true;
            }

            let live_uri = view.uri().map(|u| u.to_string());
            let raw_uri = committed_for_msg.authoritative_uri(live_uri.as_deref());
            let origin = match validate_origin(&raw_uri) {
                Ok(origin) => origin,
                Err(err) => {
                    let category = err.log_category();
                    if is_private {
                        tracing::warn!(
                            category = %category,
                            uri = "[private]",
                            "rejected WebAuthn request from insecure origin"
                        );
                    } else {
                        let safe_uri = redact_uri_for_log(&raw_uri, false);
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(
                            category = %category,
                            err = %safe_err,
                            uri = %safe_uri,
                            "rejected WebAuthn request from insecure origin"
                        );
                    }
                    reply.return_error_message(&err.dom_error_string());
                    return true;
                }
            };

            let request = match parse_js_request(&origin, raw_json.as_str()) {
                Ok(req) => req,
                Err(err) => {
                    let category = err.log_category();
                    if is_private {
                        tracing::warn!(category = %category, "failed to parse WebAuthn JS request");
                    } else {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(
                            category = %category,
                            err = %safe_err,
                            "failed to parse WebAuthn JS request"
                        );
                    }
                    reply.return_error_message(&err.dom_error_string());
                    return true;
                }
            };

            let origin_ascii = origin.origin().ascii_serialization();
            let rp_id = request.rp_id().to_owned();
            let is_registration = request.is_registration();

            let Some(ceremony_id) = slot_for_msg.borrow_mut().gate.try_begin(origin_ascii) else {
                reply.return_error_message(
                    "OperationError: A passkey request is already in progress in this tab",
                );
                return true;
            };

            let safe_rp = redact_host_for_log(&rp_id, is_private);
            tracing::info!(
                rp_id = %safe_rp,
                is_registration,
                "starting caBLEv2 passkey ceremony"
            );

            let session = start_cable_ceremony(origin, request);
            let parent = window_weak.upgrade();
            present_passkey_dialog(
                parent.as_ref(),
                &slot_for_msg,
                ceremony_id,
                &rp_id,
                is_registration,
                is_private,
                session,
                jsc_ctx,
                reply.clone(),
            );

            true
        },
    );

    webview
}

fn generate_bridge_token() -> Option<String> {
    let mut bytes = [0u8; 32];
    if let Err(err) = getrandom::fill(&mut bytes) {
        tracing::error!(?err, "getrandom failed");
        return None;
    }
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Some(hex)
}

fn verify_envelope_token(raw_json: &str, expected_token: &str) -> bool {
    let Ok(val) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return false;
    };
    let Some(provided) = val.get("token").and_then(serde_json::Value::as_str) else {
        return false;
    };
    constant_time_eq(provided.as_bytes(), expected_token.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[allow(clippy::too_many_arguments)]
fn present_passkey_dialog(
    parent: Option<&adw::ApplicationWindow>,
    ceremony_slot: &Rc<RefCell<TabCeremonySlot>>,
    ceremony_id: u64,
    rp_id: &str,
    is_registration: bool,
    is_private: bool,
    session: PasskeySession,
    jsc_ctx: webkit6::javascriptcore::Context,
    reply: webkit6::ScriptMessageReply,
) {
    let dialog = adw::Dialog::builder()
        .title("Passkey")
        .content_width(340)
        .build();

    let content = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Vertical)
        .spacing(14)
        .margin_top(22)
        .margin_bottom(20)
        .margin_start(22)
        .margin_end(22)
        .halign(gtk4::Align::Center)
        .build();

    let heading_text = if is_registration {
        "Create Passkey"
    } else {
        "Sign in with Passkey"
    };
    let heading = gtk4::Label::new(Some(heading_text));
    heading.add_css_class("title-3");

    let rp_label = gtk4::Label::new(Some(rp_id));
    rp_label.add_css_class("dim-label");

    let qr_state: Rc<RefCell<Option<QrMatrix>>> = Rc::new(RefCell::new(None));
    let qr_area = gtk4::DrawingArea::builder()
        .content_width(QR_DISPLAY_SIZE)
        .content_height(QR_DISPLAY_SIZE)
        .halign(gtk4::Align::Center)
        .build();

    {
        let qr_state = Rc::clone(&qr_state);
        qr_area.set_draw_func(move |_area, cr, width, height| {
            cr.set_source_rgb(1.0, 1.0, 1.0);
            let _ = cr.paint();

            let qr_ref = qr_state.borrow();
            let Some(qr) = qr_ref.as_ref() else {
                return;
            };
            if qr.width == 0 {
                return;
            }

            let total_modules = qr.width.saturating_add(QR_QUIET_MODULES * 2);
            let side = f64::from(width.min(height));
            let cell = (side / total_modules as f64).floor().max(1.0);
            let qr_pixel_size = cell * total_modules as f64;
            let offset_x = ((f64::from(width) - qr_pixel_size) / 2.0).floor();
            let offset_y = ((f64::from(height) - qr_pixel_size) / 2.0).floor();

            cr.set_source_rgb(0.067, 0.067, 0.067);
            for y in 0..qr.width {
                for x in 0..qr.width {
                    if qr.is_dark(x, y) {
                        let px = offset_x + ((x + QR_QUIET_MODULES) as f64) * cell;
                        let py = offset_y + ((y + QR_QUIET_MODULES) as f64) * cell;
                        cr.rectangle(px, py, cell, cell);
                    }
                }
            }
            let _ = cr.fill();
        });
    }

    let qr_frame = gtk4::Frame::new(None);
    qr_frame.set_child(Some(&qr_area));
    qr_frame.set_halign(gtk4::Align::Center);
    qr_frame.set_visible(false);

    let status_row = gtk4::Box::builder()
        .orientation(gtk4::Orientation::Horizontal)
        .spacing(8)
        .halign(gtk4::Align::Center)
        .build();

    let spinner = gtk4::Spinner::new();
    spinner.start();

    let status_label = gtk4::Label::new(Some("Preparing Bluetooth passkey…"));
    status_label.set_wrap(true);
    status_label.set_justify(gtk4::Justification::Center);

    status_row.append(&spinner);
    status_row.append(&status_label);

    let cancel_btn = gtk4::Button::with_label("Cancel");
    cancel_btn.add_css_class("pill");
    cancel_btn.set_halign(gtk4::Align::Center);
    {
        let dialog = dialog.clone();
        cancel_btn.connect_clicked(move |_| {
            dialog.close();
        });
    }

    content.append(&heading);
    content.append(&rp_label);
    content.append(&qr_frame);
    content.append(&status_row);
    content.append(&cancel_btn);
    dialog.set_child(Some(&content));

    let events_rx = session.events.clone();
    let result_rx = session.result.clone();
    let session_cell: Rc<RefCell<Option<PasskeySession>>> = Rc::new(RefCell::new(Some(session)));
    let replied = Rc::new(Cell::new(false));

    let active_ui = Rc::new(ActiveCeremonyUi {
        id: ceremony_id,
        dialog: dialog.clone(),
        session: Rc::clone(&session_cell),
        reply,
        replied: Rc::clone(&replied),
    });

    ceremony_slot.borrow_mut().ui = Some(Rc::clone(&active_ui));

    // User dismissing the dialog cancels this ceremony immediately and rejects the JS Promise once.
    {
        let ceremony_slot = Rc::clone(ceremony_slot);
        dialog.connect_closed(move |_| {
            cancel_ceremony_if_current(&ceremony_slot, ceremony_id, None);
        });
    }

    dialog.present(parent);

    // Pump UI events from the background caBLE thread onto the GTK main context.
    {
        let qr_state = Rc::clone(&qr_state);
        let qr_area_weak = qr_area.downgrade();
        let qr_frame_weak = qr_frame.downgrade();
        let status_label_weak = status_label.downgrade();
        let replied_check = Rc::clone(&replied);
        gtk4::glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = events_rx.recv().await {
                if replied_check.get() {
                    break;
                }
                match event {
                    PasskeyUiEvent::QrCode { qr, .. } => {
                        *qr_state.borrow_mut() = Some(qr);
                        if let Some(frame) = qr_frame_weak.upgrade() {
                            frame.set_visible(true);
                        }
                        if let Some(area) = qr_area_weak.upgrade() {
                            area.queue_draw();
                        }
                    }
                    PasskeyUiEvent::Status(text) => {
                        if let Some(label) = status_label_weak.upgrade() {
                            label.set_text(&text);
                        }
                    }
                    PasskeyUiEvent::DismissQr => {
                        if let Some(frame) = qr_frame_weak.upgrade() {
                            frame.set_visible(false);
                        }
                    }
                }
            }
        });
    }

    // Await the terminal passkey result and resolve WebKit's pending JS Promise ONLY if this
    // ceremony generation is still active (never clobbers a newer ceremony or double-replies).
    {
        let ceremony_slot = Rc::clone(ceremony_slot);
        gtk4::glib::MainContext::default().spawn_local(async move {
            let outcome = result_rx.recv().await;
            let Some(active) = ceremony_slot.borrow_mut().take_if_current(ceremony_id) else {
                // Already cancelled/finished (possibly replaced by a newer ceremony).
                return;
            };

            let _ = active.session.borrow_mut().take();
            active.dialog.close();

            match outcome {
                Ok(Ok(json)) => {
                    tracing::info!("passkey ceremony succeeded");
                    active.resolve_once(&jsc_ctx, &json);
                }
                Ok(Err(err)) => {
                    let category = err.log_category();
                    if is_private {
                        tracing::warn!(category = %category, "passkey ceremony failed");
                    } else {
                        let safe_err = redact_error_for_log(&err.to_string(), false);
                        tracing::warn!(
                            category = %category,
                            err = %safe_err,
                            "passkey ceremony failed"
                        );
                    }
                    active.reject_once(&err.dom_error_string());
                }
                Err(_) => {
                    active.reject_once("NotAllowedError: Passkey worker disconnected");
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bridge_token_is_64_hex_chars_and_unique() -> Result<(), Box<dyn std::error::Error>> {
        let t1 = generate_bridge_token().ok_or("failed to generate first token")?;
        let t2 = generate_bridge_token().ok_or("failed to generate second token")?;

        assert_eq!(t1.len(), 64);
        assert_eq!(t2.len(), 64);
        assert!(t1.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert!(t2.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
        assert_ne!(t1, t2);
        Ok(())
    }

    #[test]
    fn verify_envelope_token_accepts_valid_and_rejects_spoofed()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected = generate_bridge_token().ok_or("failed to generate token")?;
        let valid = format!(r#"{{"token":"{expected}","op":"get","publicKey":{{}}}}"#);
        assert!(verify_envelope_token(&valid, &expected));

        // Missing token (e.g. direct cross-origin iframe postMessage)
        assert!(!verify_envelope_token(
            r#"{"op":"get","publicKey":{}}"#,
            &expected
        ));

        // Same-length wrong token (flipped first nibble)
        let mut wrong_same_len = expected.clone();
        let replacement = if wrong_same_len.starts_with('0') {
            "1"
        } else {
            "0"
        };
        wrong_same_len.replace_range(0..1, replacement);
        let spoofed_same = format!(r#"{{"token":"{wrong_same_len}","op":"get","publicKey":{{}}}}"#);
        assert!(!verify_envelope_token(&spoofed_same, &expected));

        // Different-length wrong token, non-string token, and malformed JSON
        assert!(!verify_envelope_token(
            r#"{"token":"short","op":"get"}"#,
            &expected
        ));
        assert!(!verify_envelope_token(
            r#"{"token":12345,"op":"get"}"#,
            &expected
        ));
        assert!(!verify_envelope_token("not-json", &expected));
        Ok(())
    }

    #[test]
    fn constant_time_eq_checks_equality_and_lengths() {
        assert!(constant_time_eq(b"abcdef", b"abcdef"));
        assert!(!constant_time_eq(b"abcdef", b"abcdeg"));
        assert!(!constant_time_eq(b"abc", b"abcd"));
        assert!(constant_time_eq(b"", b""));
    }

    #[test]
    fn ceremony_gate_fences_stale_completions_and_enforces_single_flight() {
        let mut gate = CeremonyGate::default();
        let id1 = gate.try_begin("https://github.com".to_owned());
        assert_eq!(id1, Some(1));
        assert!(gate.is_active());

        // Single-flight blocks concurrent ceremony.
        assert_eq!(gate.try_begin("https://github.com".to_owned()), None);

        // Same-origin navigation does not cancel; cross-origin navigation does.
        assert_eq!(
            gate.active_id_if_origin_changed(Some("https://github.com")),
            None
        );
        assert_eq!(
            gate.active_id_if_origin_changed(Some("https://evil.example")),
            Some(1)
        );

        // Cancel id 1 -> transitions once; second finish of id 1 is a no-op.
        assert!(gate.finish_if_current(1));
        assert!(!gate.finish_if_current(1));
        assert!(!gate.is_active());

        // Start ceremony #2; delayed completion of stale ceremony #1 must NOT disturb #2.
        let id2 = gate.try_begin("https://webauthn.io".to_owned());
        assert_eq!(id2, Some(2));
        assert!(!gate.finish_if_current(1));
        assert_eq!(gate.active_id(), Some(2));

        // Ceremony #2 finishes cleanly once.
        assert!(gate.finish_if_current(2));
        assert!(!gate.finish_if_current(2));
        assert!(!gate.is_active());
    }

    #[test]
    fn webauthn_shim_embeds_token_placeholder_and_avoids_global_flag() {
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("{{BRIDGE_TOKEN}}"));
        assert!(!WEBAUTHN_SHIM_TEMPLATE.contains("__cavatinaWebAuthnInstalled"));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("navigator.credentials"));
        // Regression guard for GitHub passkey sign-in (@github/webauthn-json assigns `cred.toJSON = ...`
        // in strict mode and checks capabilities/conditional mediation).
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("getClientCapabilities"));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("AuthenticatorAssertionResponse"));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("options.mediation === \"conditional\""));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("writable: true"));
        // Defend BRIDGE_TOKEN against Object.prototype.toJSON / String.prototype.toJSON exfiltration.
        assert!(!WEBAUTHN_SHIM_TEMPLATE.contains("token: BRIDGE_TOKEN"));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("MAX_CLONE_DEPTH"));
        assert!(WEBAUTHN_SHIM_TEMPLATE.contains("addEventListener(\"abort\""));
    }

    #[test]
    fn resolve_authoritative_uri_blocks_provisional_and_cross_origin_spoofing() {
        // Initial uncommitted load must return empty string.
        assert_eq!(
            resolve_authoritative_uri(None, true, Some("https://evil.example/")),
            ""
        );
        assert_eq!(
            resolve_authoritative_uri(None, false, Some("https://evil.example/")),
            ""
        );
        // Provisional navigation keeps previous committed URI.
        assert_eq!(
            resolve_authoritative_uri(
                Some("https://safe.example/page"),
                true,
                Some("https://github.com/login")
            ),
            "https://safe.example/page"
        );
        // Non-provisional same-origin SPA navigation accepts live URL.
        assert_eq!(
            resolve_authoritative_uri(
                Some("https://github.com/a"),
                false,
                Some("https://github.com/b?tab=1")
            ),
            "https://github.com/b?tab=1"
        );
        // Non-provisional cross-origin live URL is rejected in favor of committed URI.
        assert_eq!(
            resolve_authoritative_uri(
                Some("https://safe.example/a"),
                false,
                Some("https://evil.example/b")
            ),
            "https://safe.example/a"
        );
    }
}
