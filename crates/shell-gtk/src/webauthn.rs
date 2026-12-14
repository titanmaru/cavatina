use std::cell::RefCell;
use std::rc::Rc;

use crate::adblock_ui::AdblockManager;
use adw::prelude::*;
use gtk4::prelude::*;
use libadwaita as adw;
use passkey_bridge::{
    PasskeySession, PasskeyUiEvent, QrMatrix, parse_js_request, start_cable_ceremony,
    validate_origin,
};
use webkit6::prelude::*;

const HANDLER_NAME: &str = "cavatinaWebAuthn";
const WEBAUTHN_SHIM_TEMPLATE: &str = include_str!("webauthn_shim.js");
const MAX_BRIDGE_PAYLOAD_BYTES: usize = 65_536;
const QR_DISPLAY_SIZE: i32 = 240;
const QR_QUIET_MODULES: usize = 4;

struct ActiveCeremony {
    origin_ascii: String,
    dialog: adw::Dialog,
    session: Rc<RefCell<Option<PasskeySession>>>,
}

impl ActiveCeremony {
    fn cancel_and_close(&self) {
        if let Some(mut active) = self.session.borrow_mut().take() {
            active.cancel();
        }
        self.dialog.close();
    }
}

/// Creates a `WebView` with Cavatina's hardened native Rust WebAuthn caBLEv2 bridge
/// and adblock content filters attached, optionally bound to an ephemeral `NetworkSession`.
pub fn create_webauthn_webview(
    parent_window: &adw::ApplicationWindow,
    adblock: &AdblockManager,
    network_session: Option<&webkit6::NetworkSession>,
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

    let active_ceremony: Rc<RefCell<Option<ActiveCeremony>>> = Rc::new(RefCell::new(None));

    // Auto-cancel any active passkey ceremony if the tab navigates to a different origin.
    {
        let active_ceremony = Rc::clone(&active_ceremony);
        webview.connect_uri_notify(move |view| {
            let should_cancel = {
                let active_ref = active_ceremony.borrow();
                if let Some(active) = active_ref.as_ref() {
                    let new_origin = view
                        .uri()
                        .and_then(|u| validate_origin(u.as_str()).ok())
                        .map(|o| o.origin().ascii_serialization());
                    new_origin.as_deref() != Some(active.origin_ascii.as_str())
                } else {
                    false
                }
            };

            if should_cancel && let Some(active) = active_ceremony.borrow_mut().take() {
                tracing::info!("cancelling passkey ceremony after cross-origin navigation");
                active.cancel_and_close();
            }
        });
    }

    // Auto-cancel if the WebView is destroyed (tab closed mid-ceremony).
    {
        let active_ceremony = Rc::clone(&active_ceremony);
        webview.connect_destroy(move |_| {
            if let Some(active) = active_ceremony.borrow_mut().take() {
                active.cancel_and_close();
            }
        });
    }

    let webview_weak = webview.downgrade();
    let window_weak = parent_window.downgrade();
    let active_for_msg = Rc::clone(&active_ceremony);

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

            if active_for_msg.borrow().is_some() {
                reply.return_error_message(
                    "OperationError: A passkey request is already in progress in this tab",
                );
                return true;
            }

            let raw_uri = view.uri().map(|u| u.to_string()).unwrap_or_default();
            let origin = match validate_origin(&raw_uri) {
                Ok(origin) => origin,
                Err(err) => {
                    tracing::warn!(%err, %raw_uri, "rejected WebAuthn request from insecure origin");
                    reply.return_error_message(&err.dom_error_string());
                    return true;
                }
            };

            let request = match parse_js_request(&origin, raw_json.as_str()) {
                Ok(req) => req,
                Err(err) => {
                    tracing::warn!(%err, "failed to parse WebAuthn JS request");
                    reply.return_error_message(&err.dom_error_string());
                    return true;
                }
            };

            let origin_ascii = origin.origin().ascii_serialization();
            let rp_id = request.rp_id().to_owned();
            let is_registration = request.is_registration();
            tracing::info!(%rp_id, is_registration, "starting caBLEv2 passkey ceremony");

            let session = start_cable_ceremony(origin, request);
            let parent = window_weak.upgrade();
            present_passkey_dialog(
                parent.as_ref(),
                &active_for_msg,
                origin_ascii,
                &rp_id,
                is_registration,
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
    active_ceremony: &Rc<RefCell<Option<ActiveCeremony>>>,
    origin_ascii: String,
    rp_id: &str,
    is_registration: bool,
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

    *active_ceremony.borrow_mut() = Some(ActiveCeremony {
        origin_ascii,
        dialog: dialog.clone(),
        session: Rc::clone(&session_cell),
    });

    {
        let session_cell = Rc::clone(&session_cell);
        let active_ceremony = Rc::clone(active_ceremony);
        dialog.connect_closed(move |_| {
            if let Some(mut active) = session_cell.borrow_mut().take() {
                active.cancel();
            }
            let _ = active_ceremony.borrow_mut().take();
        });
    }

    dialog.present(parent);

    // Pump UI events from the background caBLE thread onto the GTK main context.
    {
        let qr_state = Rc::clone(&qr_state);
        let qr_area = qr_area.clone();
        let qr_frame = qr_frame.clone();
        let status_label = status_label.clone();
        gtk4::glib::MainContext::default().spawn_local(async move {
            while let Ok(event) = events_rx.recv().await {
                match event {
                    PasskeyUiEvent::QrCode { qr, .. } => {
                        *qr_state.borrow_mut() = Some(qr);
                        qr_frame.set_visible(true);
                        qr_area.queue_draw();
                    }
                    PasskeyUiEvent::Status(text) => {
                        status_label.set_text(&text);
                    }
                    PasskeyUiEvent::DismissQr => {
                        qr_frame.set_visible(false);
                    }
                }
            }
        });
    }

    // Await the terminal passkey result and resolve WebKit's pending JS Promise.
    {
        let session_cell = Rc::clone(&session_cell);
        let active_ceremony = Rc::clone(active_ceremony);
        let dialog = dialog.clone();
        gtk4::glib::MainContext::default().spawn_local(async move {
            let outcome = result_rx.recv().await;
            let _ = session_cell.borrow_mut().take();
            let _ = active_ceremony.borrow_mut().take();
            dialog.close();

            match outcome {
                Ok(Ok(json)) => {
                    tracing::info!("passkey ceremony succeeded");
                    let js_val = webkit6::javascriptcore::Value::new_string(&jsc_ctx, Some(&json));
                    reply.return_value(&js_val);
                }
                Ok(Err(err)) => {
                    tracing::warn!(%err, "passkey ceremony failed");
                    reply.return_error_message(&err.dom_error_string());
                }
                Err(_) => {
                    reply.return_error_message("NotAllowedError: Passkey worker disconnected");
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
    }
}
