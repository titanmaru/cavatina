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

/// Redacts embedded URIs, `FIDO:/` payloads, inline `user:pass@host` credentials,
/// and control/BiDi characters from third-party error strings before logging.
///
/// Handles both standalone tokens and wrapped Rust `Debug` / `key=value` formats
/// (for example `BadUri("https://user:pass@example.com/path?token=1")`), including
/// comma-containing paths, bracketed IPv6 hosts, and `data:` URIs.
///
/// When `is_private` is `true`, always returns `"[private]"` without forwarding
/// arbitrary third-party error text so Private-mode diagnostics can never retain
/// sensitive values. Callers in Private mode should log a fixed error category.
pub fn redact_error_for_log(raw: &str, is_private: bool) -> String {
    if is_private {
        return "[private]".to_owned();
    }
    let mut out = String::with_capacity(raw.len().min(256));
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut last_was_space = false;

    while i < len {
        // 1. Check for embedded `FIDO:/...` (case-insensitive) at a token boundary.
        if is_token_boundary(raw, i) && starts_with_ignore_ascii_case(&raw[i..], "fido:/") {
            let end = scan_uri_span_end(raw, i);
            let span = &raw[i..end];
            let trimmed = span.trim_end_matches([':', '.', ',', ';']);
            let trailing = &span[trimmed.len()..];
            out.push_str("fido:[redacted]");
            out.push_str(trailing);
            last_was_space = false;
            i = end;
            continue;
        }

        // 2. Check for embedded URI with authority (`scheme://...`) or known opaque schemes.
        if is_token_boundary(raw, i)
            && let Some(uri_end) = match_embedded_uri_end(raw, i)
        {
            let span = &raw[i..uri_end];
            let trimmed = span.trim_end_matches([':', '.', ',', ';']);
            let trailing = &span[trimmed.len()..];
            out.push_str(&redact_uri_for_log(trimmed, false));
            out.push_str(trailing);
            last_was_space = false;
            i = uri_end;
            continue;
        }

        // 3. Check for standalone inline credentials (`user:pass@host...`) without a scheme.
        if is_token_boundary(raw, i)
            && let Some((cred_end, host_part)) = match_inline_credentials(raw, i)
        {
            let span = &raw[i..cred_end];
            let trailing_len = span.len() - span.trim_end_matches([':', '.', ',', ';']).len();
            let trailing = &span[span.len() - trailing_len..];
            let host_trimmed = host_part.trim_end_matches([':', '.', ',', ';']);
            out.push_str(&redact_host_for_log(host_trimmed, false));
            out.push_str(trailing);
            last_was_space = false;
            i = cred_end;
            continue;
        }

        let Some(ch) = raw[i..].chars().next() else {
            break;
        };
        i += ch.len_utf8();

        if ch.is_whitespace() {
            if !last_was_space && !out.is_empty() {
                out.push(' ');
                last_was_space = true;
            }
        } else if !ch.is_control() && !is_bidi_char(ch) {
            out.push(ch);
            last_was_space = false;
        }
    }

    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn is_token_boundary(s: &str, byte_idx: usize) -> bool {
    if byte_idx == 0 {
        return true;
    }
    let Some(prev) = s[..byte_idx].chars().next_back() else {
        return true;
    };
    !(prev.is_ascii_alphanumeric() || matches!(prev, '+' | '-' | '.' | '_'))
}

fn starts_with_ignore_ascii_case(s: &str, prefix: &str) -> bool {
    s.get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn is_uri_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_control()
        || is_bidi_char(ch)
        || matches!(ch, '"' | '\'' | ')' | '}' | '>')
}

fn scan_uri_span_end(s: &str, start: usize) -> usize {
    let mut idx = start;
    let mut bracket_depth: usize = 0;
    for ch in s[start..].chars() {
        if is_uri_delimiter(ch) {
            break;
        }
        match ch {
            '[' => bracket_depth = bracket_depth.saturating_add(1),
            ']' => {
                if bracket_depth == 0 {
                    break;
                }
                bracket_depth -= 1;
            }
            _ => {}
        }
        idx += ch.len_utf8();
    }
    idx
}

fn match_embedded_uri_end(s: &str, start: usize) -> Option<usize> {
    let rest = &s[start..];
    let opaque_prefixes = ["data:", "javascript:", "blob:", "mailto:", "about:"];
    for prefix in opaque_prefixes {
        if starts_with_ignore_ascii_case(rest, prefix) {
            let end = scan_uri_span_end(s, start);
            if end > start + prefix.len() {
                return Some(end);
            }
        }
    }

    // Match RFC 3986 scheme followed by `://`
    let mut chars = rest.char_indices();
    let (_, first) = chars.next()?;
    if !first.is_ascii_alphabetic() {
        return None;
    }
    for (offset, ch) in chars {
        if ch == ':' {
            if rest[offset..].starts_with("://") {
                let end = scan_uri_span_end(s, start);
                if end > start + offset + 3 {
                    return Some(end);
                }
            }
            return None;
        }
        if !(ch.is_ascii_alphanumeric() || matches!(ch, '+' | '-' | '.')) {
            return None;
        }
    }
    None
}

fn match_inline_credentials(s: &str, start: usize) -> Option<(usize, &str)> {
    let end = scan_uri_span_end(s, start);
    if end <= start {
        return None;
    }
    let token = &s[start..end];
    let (userinfo, host_part) = token.split_once('@')?;
    if userinfo.is_empty()
        || host_part.is_empty()
        || userinfo.contains("::")
        || userinfo.contains("://")
        || userinfo.contains('=')
        || userinfo.contains('/')
        || !userinfo.contains(':')
    {
        return None;
    }
    let (user, pass) = userinfo.split_once(':')?;
    if user.is_empty() || pass.is_empty() {
        return None;
    }
    Some((end, host_part))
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

    #[test]
    fn redact_error_scrubs_wrapped_debug_key_value_and_inline_credentials() {
        let wrapped = concat!(
            r#"Websocket(BadUri("wss://alice:s3cr3t@tunnel.example.com:8443/cable?tok=tok_123#frag"))"#,
            " uri=https://bob:pw_456@corp.example/secret/page?session=sess_789",
            r#" qr=Qr("FIDO:/98765432109876543210")"#,
            " proxy=carol:pass_999@proxy.internal/api",
            " local=file:///home/victim/.config/secret.toml",
            "\ninjected-line",
        );

        let normal = redact_error_for_log(wrapped, false);
        for forbidden in [
            "alice",
            "s3cr3t",
            "cable",
            "tok_123",
            "frag",
            "bob",
            "pw_456",
            "secret/page",
            "sess_789",
            "9876543210",
            "carol",
            "pass_999",
            "victim",
            "secret.toml",
            "\n",
        ] {
            assert!(
                !normal.contains(forbidden),
                "normal redacted error leaked '{forbidden}': {normal}"
            );
        }
        assert!(normal.contains("wss:[redacted]") || normal.contains("https://corp.example"));
        assert!(normal.contains("https://corp.example"));
        assert!(normal.contains("fido:[redacted]"));
        assert!(normal.contains("file:[redacted]"));
        assert!(normal.contains("proxy.internal"));

        let private = redact_error_for_log(wrapped, true);
        assert_eq!(private, "[private]");
    }

    #[test]
    fn redact_error_handles_comma_paths_bracketed_ipv6_and_data_uris() {
        let cases = [
            (
                "load failed for https://alice:pw@comma.example/report,secret_comma_tok?k=v, retrying",
                "https://comma.example,",
                &["alice", "secret_comma_tok", "k=v"][..],
            ),
            (
                "connect failed [https://[2001:db8:cafe::1]:8443/private/ipv6_secret?tok=ipv6_tok]",
                "[https://[2001:db8:cafe::1]:8443]",
                &["ipv6_secret", "ipv6_tok"][..],
            ),
            (
                "blocked uri=data:text/html;charset=utf-8;base64,c2VjcmV0X2RhdGFfdXJp; done",
                "uri=data:[redacted];",
                &["charset", "base64", "c2VjcmV0X2RhdGFfdXJp"][..],
            ),
        ];

        for (raw, expected_normal, forbidden) in cases {
            let normal = redact_error_for_log(raw, false);
            assert!(
                normal.contains(expected_normal),
                "expected '{expected_normal}' in normal output: {normal}"
            );
            for needle in forbidden {
                assert!(
                    !normal.contains(needle),
                    "normal output leaked '{needle}': {normal}"
                );
            }

            let private = redact_error_for_log(raw, true);
            assert_eq!(private, "[private]");
            for needle in forbidden {
                assert!(!private.contains(needle));
            }
        }
    }
}
