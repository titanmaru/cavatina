//! Privacy-safe diagnostic redaction helpers for logs and error messages.
//!
//! Ensures query parameters, URL fragments, embedded credentials, local file paths,
//! and Private browsing identifiers never enter logs.

/// Redacts a URI string for diagnostic logging.
///
/// - When `is_private` is `true`, always returns `"[private]"` so Private browsing
///   hosts, schemes, paths, and origins are never emitted to logs.
/// - For `http`/`https`, returns only `scheme://host` (plus `:port` when non-default),
///   stripping userinfo/credentials, path, query string, and fragment.
/// - For `cavatina://`, returns `cavatina://<host>`.
/// - For other valid schemes (`file`, `data`, `javascript`, `blob`, etc.), returns
///   `<scheme>:[redacted]`.
/// - For unparseable inputs, returns `"[redacted-uri]"`.
pub fn redact_uri_for_log(raw: &str, is_private: bool) -> String {
    if is_private {
        return "[private]".to_owned();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "[empty-uri]".to_owned();
    }
    let Ok(parsed) = url::Url::parse(trimmed) else {
        return "[redacted-uri]".to_owned();
    };
    match parsed.scheme() {
        "http" | "https" => {
            let Some(host) = parsed.host_str().filter(|h| !h.is_empty()) else {
                return format!("{}:[redacted]", parsed.scheme());
            };
            match parsed.port() {
                Some(port) => format!("{}://{host}:{port}", parsed.scheme()),
                None => format!("{}://{host}", parsed.scheme()),
            }
        }
        "cavatina" => match parsed.host_str().filter(|h| !h.is_empty()) {
            Some(host) => format!("cavatina://{host}"),
            None => "cavatina:[redacted]".to_owned(),
        },
        scheme => format!("{scheme}:[redacted]"),
    }
}

/// Redacts a hostname or relying-party ID for diagnostic logging.
///
/// Returns `"[private]"` in Private mode, strips control/BiDi characters, and removes
/// any accidental credentials, path, or query suffix.
pub fn redact_host_for_log(raw: &str, is_private: bool) -> String {
    if is_private {
        return "[private]".to_owned();
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "[empty-host]".to_owned();
    }
    if trimmed.contains("://") {
        return redact_uri_for_log(trimmed, false);
    }
    let without_creds = trimmed.rsplit('@').next().unwrap_or(trimmed);
    let host_only = without_creds
        .split(['/', '?', '#'])
        .next()
        .unwrap_or("")
        .chars()
        .filter(|ch| !ch.is_control() && !is_bidi_char(*ch))
        .collect::<String>()
        .trim()
        .to_ascii_lowercase();
    if host_only.is_empty() {
        "[redacted-host]".to_owned()
    } else {
        host_only
    }
}

/// Redacts embedded URIs, `FIDO:/` payloads, and control characters from third-party
/// error strings before logging.
///
/// When `is_private` is `true`, all embedded URIs are replaced with `"[private]"`.
pub fn redact_error_for_log(raw: &str, is_private: bool) -> String {
    let mut out = String::with_capacity(raw.len().min(256));
    let mut first = true;
    for token in raw.split_whitespace() {
        if !first {
            out.push(' ');
        }
        first = false;

        let trimmed = token.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '(' | ')' | '[' | ']' | '<' | '>' | ',' | ';'
            )
        });
        let lower = trimmed.to_ascii_lowercase();
        if lower.starts_with("fido:/") {
            out.push_str(if is_private {
                "[private]"
            } else {
                "fido:[redacted]"
            });
        } else if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("ws://")
            || lower.starts_with("wss://")
            || lower.starts_with("file://")
            || lower.starts_with("data:")
            || lower.starts_with("javascript:")
            || lower.starts_with("blob:")
        {
            out.push_str(&redact_uri_for_log(trimmed, is_private));
        } else if is_private && trimmed.contains("://") {
            out.push_str("[private]");
        } else {
            for ch in token.chars() {
                if !ch.is_control() && !is_bidi_char(ch) {
                    out.push(ch);
                }
            }
        }
    }
    out
}

fn is_bidi_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{061C}'
            | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redact_uri_strips_credentials_path_query_and_fragment() {
        assert_eq!(
            redact_uri_for_log(
                "https://alice:s3cr3t@example.com:8443/private/doc?token=abc#section",
                false
            ),
            "https://example.com:8443"
        );
        assert_eq!(
            redact_uri_for_log("https://github.com/org/repo?code=xyz", false),
            "https://github.com"
        );
        assert_eq!(
            redact_uri_for_log("cavatina://speeddial/?x=1", false),
            "cavatina://speeddial"
        );
        assert_eq!(
            redact_uri_for_log("file:///etc/passwd", false),
            "file:[redacted]"
        );
        assert_eq!(
            redact_uri_for_log("javascript:alert(document.cookie)", false),
            "javascript:[redacted]"
        );
        assert_eq!(
            redact_uri_for_log("data:text/html,secret", false),
            "data:[redacted]"
        );
        assert_eq!(redact_uri_for_log("not a url", false), "[redacted-uri]");
        assert_eq!(redact_uri_for_log("   ", false), "[empty-uri]");
    }

    #[test]
    fn redact_uri_and_host_never_emit_private_identifiers() {
        assert_eq!(
            redact_uri_for_log("https://secret.example/path?token=1", true),
            "[private]"
        );
        assert_eq!(redact_host_for_log("secret.example", true), "[private]");
        assert_eq!(
            redact_host_for_log("user:pass@Example.COM/path?q=1", false),
            "example.com"
        );
    }

    #[test]
    fn redact_error_scrubs_embedded_urls_and_fido_payloads() {
        let msg =
            "failed to fetch https://user:pass@lists.example.com/list.txt?key=secret: timeout";
        let normal = redact_error_for_log(msg, false);
        assert!(normal.contains("https://lists.example.com"));
        assert!(!normal.contains("user"));
        assert!(!normal.contains("pass"));
        assert!(!normal.contains("secret"));
        assert!(!normal.contains("list.txt"));

        let private = redact_error_for_log(msg, true);
        assert!(private.contains("[private]"));
        assert!(!private.contains("lists.example.com"));

        let fido = "qr failed for FIDO:/12345678901234567890";
        assert!(!redact_error_for_log(fido, false).contains("1234567890"));
        assert!(redact_error_for_log(fido, true).contains("[private]"));
    }
}
