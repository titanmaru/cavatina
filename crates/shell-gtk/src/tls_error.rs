//! Readable TLS certificate error interstitial for WebKitGTK load failures.

use url::Url;
use webkit6::gio::TlsCertificateFlags;
use webkit6::prelude::*;

const DEFAULT_REASON: &str = "The website presented an invalid TLS certificate.";

const FLAG_DESCRIPTIONS: &[(TlsCertificateFlags, &str)] = &[
    (
        TlsCertificateFlags::UNKNOWN_CA,
        "The certificate is not signed by a trusted certificate authority.",
    ),
    (
        TlsCertificateFlags::BAD_IDENTITY,
        "The certificate does not match this website's domain name.",
    ),
    (TlsCertificateFlags::EXPIRED, "The certificate has expired."),
    (
        TlsCertificateFlags::NOT_ACTIVATED,
        "The certificate is not valid yet.",
    ),
    (
        TlsCertificateFlags::REVOKED,
        "The certificate has been revoked.",
    ),
    (
        TlsCertificateFlags::INSECURE,
        "The certificate uses an insecure cryptographic algorithm.",
    ),
    (
        TlsCertificateFlags::GENERIC_ERROR,
        "The TLS handshake failed certificate validation.",
    ),
];

/// Converts GIO TLS certificate validation flags into plain-language explanations.
pub fn describe_tls_errors(flags: TlsCertificateFlags) -> Vec<&'static str> {
    let mut reasons: Vec<&'static str> = FLAG_DESCRIPTIONS
        .iter()
        .filter(|(flag, _)| flags.contains(*flag))
        .map(|(_, description)| *description)
        .collect();

    if reasons.is_empty() {
        reasons.push(DEFAULT_REASON);
    }

    reasons
}

/// Strips Unicode bidirectional override/isolate characters and control characters.
fn sanitize_text(input: &str) -> String {
    input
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
        .collect()
}

/// Escapes HTML special characters to prevent markup or attribute injection.
fn escape_html(input: &str) -> String {
    let mut escaped = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn sanitize_and_escape(input: &str) -> String {
    escape_html(&sanitize_text(input))
}

fn extract_display_host(clean_uri: &str) -> String {
    match Url::parse(clean_uri) {
        Ok(parsed) => match parsed.host_str() {
            Some(host) if !host.is_empty() => sanitize_text(host),
            _ => clean_uri.to_string(),
        },
        Err(_) => clean_uri.to_string(),
    }
}

/// Renders a static, CSP-locked HTML interstitial explaining a blocked TLS connection.
pub fn render_tls_error_html(failing_uri: &str, reasons: &[&str]) -> String {
    let clean_uri = sanitize_text(failing_uri);
    let display_host = escape_html(&extract_display_host(&clean_uri));
    let escaped_uri = escape_html(&clean_uri);

    let mut reasons_html = String::new();
    if reasons.is_empty() {
        reasons_html.push_str("<li>");
        reasons_html.push_str(DEFAULT_REASON);
        reasons_html.push_str("</li>");
    } else {
        for reason in reasons {
            reasons_html.push_str("<li>");
            reasons_html.push_str(&sanitize_and_escape(reason));
            reasons_html.push_str("</li>");
        }
    }

    format!(
        r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline';">
<title>Your connection is not private</title>
<style>
:root {{
  color-scheme: light dark;
  --bg: #f5f5f7;
  --surface: #ffffff;
  --border: rgba(0, 0, 0, 0.08);
  --text: #1d1d1f;
  --muted: #515154;
  --badge-bg: #fceeee;
  --badge-fg: #b3261e;
  --uri-bg: #f0f0f3;
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: #161618;
    --surface: #222226;
    --border: rgba(255, 255, 255, 0.10);
    --text: #f5f5f7;
    --muted: #a1a1a6;
    --badge-bg: #3c1f20;
    --badge-fg: #f2b8b5;
    --uri-bg: #1a1a1d;
  }}
}}
* {{
  box-sizing: border-box;
}}
body {{
  margin: 0;
  min-height: 100vh;
  display: flex;
  align-items: center;
  justify-content: center;
  padding: 24px;
  background: var(--bg);
  color: var(--text);
  font-family: system-ui, -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  line-height: 1.5;
}}
.card {{
  width: 100%;
  max-width: 560px;
  background: var(--surface);
  border: 1px solid var(--border);
  border-radius: 16px;
  padding: 32px;
}}
.badge {{
  display: inline-flex;
  align-items: center;
  justify-content: center;
  width: 40px;
  height: 40px;
  border-radius: 12px;
  background: var(--badge-bg);
  color: var(--badge-fg);
  font-size: 20px;
  font-weight: 700;
  margin-bottom: 16px;
}}
h1 {{
  margin: 0 0 8px 0;
  font-size: 22px;
  font-weight: 600;
  letter-spacing: -0.01em;
}}
.host {{
  margin: 0 0 12px 0;
  font-size: 15px;
  font-weight: 500;
  color: var(--text);
  word-break: break-word;
}}
.uri {{
  margin: 0 0 20px 0;
  padding: 10px 12px;
  border-radius: 10px;
  background: var(--uri-bg);
  color: var(--muted);
  font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
  font-size: 12.5px;
  word-break: break-all;
}}
.reasons {{
  margin: 0 0 20px 0;
  padding-left: 20px;
  color: var(--text);
  font-size: 14.5px;
}}
.reasons li + li {{
  margin-top: 6px;
}}
.guidance {{
  margin: 0;
  font-size: 13.5px;
  color: var(--muted);
}}
</style>
</head>
<body>
<main class="card">
  <div class="badge" aria-hidden="true">!</div>
  <h1>Your connection is not private</h1>
  <p class="host">{display_host}</p>
  <p class="uri">{escaped_uri}</p>
  <ul class="reasons">{reasons_html}</ul>
  <p class="guidance">Cavatina blocked this page to protect your connection. Press Alt+Left to go back or close this tab.</p>
</main>
</body>
</html>
"#
    )
}

/// Handles a WebKitGTK TLS load error by displaying a local error interstitial.
pub fn handle_tls_load_error(
    view: &webkit6::WebView,
    failing_uri: &str,
    errors: TlsCertificateFlags,
    is_private: bool,
) -> bool {
    let reasons = describe_tls_errors(errors);
    let html = render_tls_error_html(failing_uri, &reasons);
    view.load_alternate_html(&html, failing_uri, None);
    let safe_uri = browser_core::redact_uri_for_log(failing_uri, is_private);
    tracing::warn!(uri = %safe_uri, ?errors, "blocked page with TLS certificate errors");
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn describe_single_flags() {
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::UNKNOWN_CA),
            vec!["The certificate is not signed by a trusted certificate authority."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::BAD_IDENTITY),
            vec!["The certificate does not match this website's domain name."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::EXPIRED),
            vec!["The certificate has expired."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::NOT_ACTIVATED),
            vec!["The certificate is not valid yet."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::REVOKED),
            vec!["The certificate has been revoked."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::INSECURE),
            vec!["The certificate uses an insecure cryptographic algorithm."]
        );
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::GENERIC_ERROR),
            vec!["The TLS handshake failed certificate validation."]
        );
    }

    #[test]
    fn describe_combined_flags() {
        let flags = TlsCertificateFlags::UNKNOWN_CA
            | TlsCertificateFlags::EXPIRED
            | TlsCertificateFlags::BAD_IDENTITY;
        let reasons = describe_tls_errors(flags);
        assert_eq!(
            reasons,
            vec![
                "The certificate is not signed by a trusted certificate authority.",
                "The certificate does not match this website's domain name.",
                "The certificate has expired.",
            ]
        );
    }

    #[test]
    fn describe_empty_flags_returns_fallback() {
        assert_eq!(
            describe_tls_errors(TlsCertificateFlags::empty()),
            vec!["The website presented an invalid TLS certificate."]
        );
    }

    #[test]
    fn render_html_enforces_csp_and_escapes_untrusted_input() {
        let uri = "https://bad.example.com/<script>alert(1)</script>?q=\"a\"&k='b'";
        let reasons = describe_tls_errors(TlsCertificateFlags::UNKNOWN_CA);
        let html = render_tls_error_html(uri, &reasons);

        assert!(html.contains(
            r#"<meta http-equiv="Content-Security-Policy" content="default-src 'none'; style-src 'unsafe-inline';">"#
        ));
        assert!(!html.to_ascii_lowercase().contains("<script"));
        assert!(html.contains("Your connection is not private"));
        assert!(html.contains("bad.example.com"));
        assert!(html.contains("&lt;script&gt;alert(1)&lt;/script&gt;"));
        assert!(html.contains("&quot;a&quot;"));
        assert!(html.contains("&#39;b&#39;"));
        assert!(html.contains("&amp;k="));
        assert!(html.contains("The certificate is not signed by a trusted certificate authority."));
        assert!(html.contains(
            "Cavatina blocked this page to protect your connection. Press Alt+Left to go back or close this tab."
        ));
    }

    #[test]
    fn render_html_strips_bidi_and_control_chars_and_renders_all_reasons() {
        let uri = "https://\u{202E}evil.example\u{202C}/\u{2066}login\u{2069}\u{200F}\u{061C}\u{FEFF}\n\t";
        let reasons = ["Reason one.", "Reason two with <tag>."];
        let html = render_tls_error_html(uri, &reasons);

        assert!(!html.contains('\u{202E}'));
        assert!(!html.contains('\u{202C}'));
        assert!(!html.contains('\u{2066}'));
        assert!(!html.contains('\u{2069}'));
        assert!(!html.contains('\u{200F}'));
        assert!(!html.contains('\u{061C}'));
        assert!(!html.contains('\u{FEFF}'));
        assert!(html.contains("https://evil.example/login"));
        assert!(html.contains("<li>Reason one.</li>"));
        assert!(html.contains("<li>Reason two with &lt;tag&gt;.</li>"));
        assert!(!html.to_ascii_lowercase().contains("<script"));
    }
}
