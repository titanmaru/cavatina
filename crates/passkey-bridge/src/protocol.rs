//! WebAuthn origin validation, JS request normalization, and error mapping.

use serde_json::{Map, Value, json};
use url::Url;
use webauthn_rs_proto::{CreationChallengeResponse, RequestChallengeResponse};

/// Errors returned during WebAuthn validation, ceremony execution, or encoding.
#[derive(Debug, thiserror::Error)]
pub enum PasskeyError {
    /// Origin is not HTTPS / localhost or RP ID does not match the origin.
    #[error("SecurityError: WebAuthn requires HTTPS or localhost ({0})")]
    InsecureOrigin(String),

    /// Incoming JavaScript WebAuthn request payload is malformed or missing required fields.
    #[error("TypeError: invalid WebAuthn request: {0}")]
    InvalidRequest(String),

    /// User or caller cancelled the passkey ceremony.
    #[error("NotAllowedError: The passkey operation was cancelled")]
    Cancelled,

    /// Ceremony exceeded its allowed time budget.
    #[error("NotAllowedError: The passkey operation timed out")]
    Timeout,

    /// Bluetooth / caBLEv2 discovery or tunnel establishment failed.
    #[error("NotAllowedError: Bluetooth/caBLE error: {0}")]
    Bluetooth(String),

    /// Authenticator execution failed during registration or assertion.
    #[error("NotAllowedError: Authenticator failed: {0}")]
    Authenticator(String),

    /// Failed to serialize or encode a WebAuthn payload or QR code.
    #[error("OperationError: Failed to encode response: {0}")]
    Serialization(String),
}

impl PasskeyError {
    /// Format this error as a DOM-compatible error string for the WebView JS bridge.
    pub fn dom_error_string(&self) -> String {
        self.to_string()
    }

    /// Fixed, privacy-safe error category for diagnostic logging (especially in Private mode).
    pub fn log_category(&self) -> &'static str {
        match self {
            Self::InsecureOrigin(_) => "insecure_origin",
            Self::InvalidRequest(_) => "invalid_request",
            Self::Cancelled => "cancelled",
            Self::Timeout => "timeout",
            Self::Bluetooth(_) => "bluetooth",
            Self::Authenticator(_) => "authenticator",
            Self::Serialization(_) => "serialization",
        }
    }
}

/// Validated and normalized WebAuthn ceremony request.
#[derive(Debug, Clone)]
pub enum PasskeyRequest {
    /// Registration (`navigator.credentials.create`).
    Create {
        /// Effective relying party identifier.
        rp_id: String,
        /// Deserialized WebAuthn creation options.
        options: CreationChallengeResponse,
    },
    /// Authentication (`navigator.credentials.get`).
    Get {
        /// Effective relying party identifier.
        rp_id: String,
        /// Deserialized WebAuthn request options.
        options: RequestChallengeResponse,
    },
}

impl PasskeyRequest {
    /// Relying party identifier associated with this ceremony.
    pub fn rp_id(&self) -> &str {
        match self {
            Self::Create { rp_id, .. } | Self::Get { rp_id, .. } => rp_id,
        }
    }

    /// Returns `true` for registration (`create`) and `false` for authentication (`get`).
    pub fn is_registration(&self) -> bool {
        matches!(self, Self::Create { .. })
    }

    /// Returns the site-requested WebAuthn ceremony timeout in milliseconds, if specified.
    pub fn requested_timeout_ms(&self) -> Option<u32> {
        match self {
            Self::Create { options, .. } => options.public_key.timeout,
            Self::Get { options, .. } => options.public_key.timeout,
        }
    }
}

/// Validate a WebView page URI and normalize it to a clean WebAuthn origin `Url`.
///
/// Only `https://` with a non-empty domain host or `http://localhost` (with optional port)
/// are permitted.
pub fn validate_origin(raw_uri: &str) -> Result<Url, PasskeyError> {
    let parsed =
        Url::parse(raw_uri).map_err(|_| PasskeyError::InsecureOrigin("invalid URI".into()))?;
    let scheme = parsed.scheme();
    let domain = parsed
        .domain()
        .filter(|d| !d.is_empty())
        .ok_or_else(|| PasskeyError::InsecureOrigin(format!("{scheme}: non-domain host")))?;

    let allowed = match scheme {
        "https" => true,
        "http" => domain.eq_ignore_ascii_case("localhost"),
        _ => false,
    };

    if !allowed {
        return Err(PasskeyError::InsecureOrigin(format!(
            "scheme '{scheme}' is not permitted"
        )));
    }

    let origin_str = match parsed.port() {
        Some(port) => format!("{scheme}://{domain}:{port}"),
        None => format!("{scheme}://{domain}"),
    };

    Url::parse(&origin_str).map_err(|_| PasskeyError::InsecureOrigin("invalid origin".into()))
}

/// Maximum allowed size in bytes for an incoming JavaScript WebAuthn JSON request.
pub const MAX_REQUEST_JSON_BYTES: usize = 65_536;

/// Parse and normalize a JSON WebAuthn request received from the WebView JS shim.
pub fn parse_js_request(origin: &Url, raw_json: &str) -> Result<PasskeyRequest, PasskeyError> {
    if raw_json.len() > MAX_REQUEST_JSON_BYTES {
        return Err(PasskeyError::InvalidRequest(
            "request payload exceeds maximum allowed size".into(),
        ));
    }

    let effective_host = origin
        .host_str()
        .filter(|h| !h.is_empty())
        .ok_or_else(|| PasskeyError::InsecureOrigin(origin.to_string()))?;

    let value: Value = serde_json::from_str(raw_json)
        .map_err(|e| PasskeyError::InvalidRequest(format!("invalid JSON: {e}")))?;

    let root = value
        .as_object()
        .ok_or_else(|| PasskeyError::InvalidRequest("expected JSON object".into()))?;

    let op = root
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| PasskeyError::InvalidRequest("missing 'op' string".into()))?;

    let pk = root
        .get("publicKey")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| PasskeyError::InvalidRequest("missing 'publicKey' object".into()))?;

    match op {
        "create" => parse_create_request(effective_host, pk),
        "get" => parse_get_request(effective_host, pk),
        other => Err(PasskeyError::InvalidRequest(format!(
            "unsupported op '{other}'"
        ))),
    }
}

fn parse_create_request(
    effective_host: &str,
    mut pk: Map<String, Value>,
) -> Result<PasskeyRequest, PasskeyError> {
    let rp_id = {
        let rp = pk
            .get_mut("rp")
            .and_then(Value::as_object_mut)
            .ok_or_else(|| PasskeyError::InvalidRequest("missing 'publicKey.rp' object".into()))?;

        let current_id = rp
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let resolved_id = match current_id {
            Some(id) => {
                let lower = id.to_ascii_lowercase();
                rp.insert("id".into(), Value::String(lower.clone()));
                lower
            }
            None => {
                let lower = effective_host.to_ascii_lowercase();
                rp.insert("id".into(), Value::String(lower.clone()));
                lower
            }
        };

        if matches!(rp.get("name"), Some(Value::Null)) {
            rp.insert("name".into(), Value::String(String::new()));
        }

        resolved_id
    };

    validate_rp_id(effective_host, &rp_id)?;

    if let Some(user) = pk.get_mut("user").and_then(Value::as_object_mut) {
        if user.get("name").is_none_or(Value::is_null) {
            user.insert("name".into(), Value::String(String::new()));
        }
        if user.get("displayName").is_none_or(Value::is_null) {
            let fallback = user
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            user.insert("displayName".into(), Value::String(fallback));
        }
    }

    if let Some(sel) = pk
        .get_mut("authenticatorSelection")
        .and_then(Value::as_object_mut)
    {
        if sel.get("requireResidentKey").is_none_or(Value::is_null) {
            sel.insert("requireResidentKey".into(), Value::Bool(false));
        }
        if sel.get("userVerification").is_none_or(Value::is_null) {
            sel.insert("userVerification".into(), Value::String("preferred".into()));
        }
    }

    if let Some(params) = pk.get_mut("pubKeyCredParams").and_then(Value::as_array_mut) {
        params.retain(|entry| {
            entry.as_object().is_some_and(|obj| {
                obj.get("alg").is_some_and(Value::is_i64)
                    && obj.get("type").is_some_and(Value::is_string)
            })
        });
    }

    let options: CreationChallengeResponse = deserialize_with_extension_fallback(pk)?;

    Ok(PasskeyRequest::Create { rp_id, options })
}

fn parse_get_request(
    effective_host: &str,
    mut pk: Map<String, Value>,
) -> Result<PasskeyRequest, PasskeyError> {
    let rp_id = {
        let current_id = pk
            .get("rpId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());

        match current_id {
            Some(id) => {
                let lower = id.to_ascii_lowercase();
                pk.insert("rpId".into(), Value::String(lower.clone()));
                lower
            }
            None => {
                let lower = effective_host.to_ascii_lowercase();
                pk.insert("rpId".into(), Value::String(lower.clone()));
                lower
            }
        }
    };

    validate_rp_id(effective_host, &rp_id)?;

    if pk.get("allowCredentials").is_none_or(Value::is_null) {
        pk.insert("allowCredentials".into(), Value::Array(Vec::new()));
    }

    if pk.get("userVerification").is_none_or(Value::is_null) {
        pk.insert("userVerification".into(), Value::String("preferred".into()));
    }

    let options: RequestChallengeResponse = deserialize_with_extension_fallback(pk)?;

    Ok(PasskeyRequest::Get { rp_id, options })
}

fn deserialize_with_extension_fallback<T: serde::de::DeserializeOwned>(
    mut pk: Map<String, Value>,
) -> Result<T, PasskeyError> {
    let first_err = match serde_json::from_value(json!({ "publicKey": &pk })) {
        Ok(parsed) => return Ok(parsed),
        Err(err) => err,
    };

    // Retry stripping unsupported extensions first, then unknown future `hints`
    // (webauthn-rs-proto 0.6.3 does not ignore unknown `PublicKeyCredentialHints` variants).
    let had_ext = pk.remove("extensions").is_some();
    if had_ext && let Ok(parsed) = serde_json::from_value(json!({ "publicKey": &pk })) {
        return Ok(parsed);
    }

    if pk.remove("hints").is_some() {
        return serde_json::from_value(json!({ "publicKey": &pk }))
            .map_err(|e| PasskeyError::InvalidRequest(e.to_string()));
    }

    Err(PasskeyError::InvalidRequest(first_err.to_string()))
}

fn validate_rp_id(effective_host: &str, rp_id: &str) -> Result<(), PasskeyError> {
    if rp_id.is_empty() || rp_id.starts_with('.') || rp_id.ends_with('.') {
        return Err(PasskeyError::InsecureOrigin(format!(
            "invalid rpId '{rp_id}' for origin '{effective_host}'"
        )));
    }

    let host_lower = effective_host.to_ascii_lowercase();
    let rp_lower = rp_id.to_ascii_lowercase();

    if host_lower != rp_lower && !host_lower.ends_with(&format!(".{rp_lower}")) {
        return Err(PasskeyError::InsecureOrigin(format!(
            "rpId '{rp_id}' is not valid for origin '{effective_host}'"
        )));
    }

    if rp_lower != "localhost" && psl::domain(rp_lower.as_bytes()).is_none() {
        return Err(PasskeyError::InsecureOrigin(format!(
            "rpId '{rp_id}' is a public suffix and not allowed"
        )));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_origin_accepts_https_and_localhost() -> Result<(), Box<dyn std::error::Error>> {
        let https_origin = validate_origin("https://webauthn.io/foo?bar=1#frag")?;
        assert_eq!(https_origin, Url::parse("https://webauthn.io")?);

        let localhost_origin = validate_origin("http://localhost:3000/login")?;
        assert_eq!(localhost_origin, Url::parse("http://localhost:3000")?);

        let localhost_no_port = validate_origin("http://localhost/")?;
        assert_eq!(localhost_no_port, Url::parse("http://localhost")?);

        Ok(())
    }

    #[test]
    fn validate_origin_rejects_insecure_schemes() {
        assert!(matches!(
            validate_origin("http://example.com/login"),
            Err(PasskeyError::InsecureOrigin(_))
        ));
        assert!(matches!(
            validate_origin("cavatina://speeddial"),
            Err(PasskeyError::InsecureOrigin(_))
        ));
        assert!(matches!(
            validate_origin("file:///tmp/x"),
            Err(PasskeyError::InsecureOrigin(_))
        ));
        assert!(matches!(
            validate_origin("https://127.0.0.1/login"),
            Err(PasskeyError::InsecureOrigin(_))
        ));
    }

    #[test]
    fn parse_js_request_handles_realistic_create_and_get() -> Result<(), Box<dyn std::error::Error>>
    {
        let origin = validate_origin("https://webauthn.io/register")?;

        let create_json = r#"{
            "op": "create",
            "publicKey": {
                "rp": { "name": "webauthn.io" },
                "user": {
                    "id": "dXNlci0xMjM",
                    "name": "alice@example.com"
                },
                "challenge": "Y2hhbGxlbmdlLTEyMw",
                "pubKeyCredParams": [
                    { "type": "public-key", "alg": -7 },
                    { "type": "public-key", "alg": -257 }
                ],
                "authenticatorSelection": {
                    "residentKey": "preferred"
                },
                "extensions": { "credProps": true, "prf": {} }
            }
        }"#;

        let create_req = parse_js_request(&origin, create_json)?;
        assert_eq!(create_req.rp_id(), "webauthn.io");
        assert!(create_req.is_registration());

        let get_json = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng"
            }
        }"#;

        let get_req = parse_js_request(&origin, get_json)?;
        assert_eq!(get_req.rp_id(), "webauthn.io");
        assert!(!get_req.is_registration());

        Ok(())
    }

    #[test]
    fn parse_js_request_rejects_cross_domain_rpid_spoofing()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://evil.com/login")?;

        let spoofed_get = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                "rpId": "github.com"
            }
        }"#;

        let res = parse_js_request(&origin, spoofed_get);
        assert!(matches!(res, Err(PasskeyError::InsecureOrigin(_))));

        let suffix_spoof = validate_origin("https://notgithub.com/login")?;
        let res2 = parse_js_request(&suffix_spoof, spoofed_get);
        assert!(matches!(res2, Err(PasskeyError::InsecureOrigin(_))));

        Ok(())
    }

    #[test]
    fn parse_js_request_allows_parent_domain_rpid() -> Result<(), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://login.github.com/session")?;

        let valid_get = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                "rpId": "github.com"
            }
        }"#;

        let req = parse_js_request(&origin, valid_get)?;
        assert_eq!(req.rp_id(), "github.com");

        Ok(())
    }

    #[test]
    fn parse_js_request_rejects_public_suffix_rp_ids() -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            ("https://evil.com/login", "com"),
            ("https://evil.co.uk/login", "co.uk"),
            ("https://attacker.github.io/login", "github.io"),
        ];

        for (raw_origin, rp_id) in cases {
            let origin = validate_origin(raw_origin)?;
            let payload = format!(
                r#"{{
                    "op": "get",
                    "publicKey": {{
                        "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                        "rpId": "{rp_id}"
                    }}
                }}"#
            );
            let res = parse_js_request(&origin, &payload);
            assert!(
                matches!(res, Err(PasskeyError::InsecureOrigin(_))),
                "expected InsecureOrigin for origin '{raw_origin}' and rpId '{rp_id}'"
            );
        }

        Ok(())
    }

    #[test]
    fn parse_js_request_accepts_registrable_psl_subdomain_and_localhost()
    -> Result<(), Box<dyn std::error::Error>> {
        let gh_origin = validate_origin("https://attacker.github.io/login")?;
        let gh_payload = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                "rpId": "attacker.github.io"
            }
        }"#;
        let gh_req = parse_js_request(&gh_origin, gh_payload)?;
        assert_eq!(gh_req.rp_id(), "attacker.github.io");

        let local_origin = validate_origin("http://localhost:3000/login")?;
        let local_payload = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                "rpId": "localhost"
            }
        }"#;
        let local_req = parse_js_request(&local_origin, local_payload)?;
        assert_eq!(local_req.rp_id(), "localhost");

        Ok(())
    }

    #[test]
    fn parse_js_request_rejects_oversized_payload() -> Result<(), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://webauthn.io/login")?;
        let oversized = " ".repeat(MAX_REQUEST_JSON_BYTES + 1);
        let res = parse_js_request(&origin, &oversized);
        assert!(matches!(res, Err(PasskeyError::InvalidRequest(_))));

        Ok(())
    }

    #[test]
    fn parse_js_request_handles_github_discoverable_get_and_unknown_hints()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://github.com/session")?;
        let github_get = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLWdpdGh1Yg",
                "rpId": "github.com",
                "allowCredentials": [],
                "userVerification": "preferred",
                "hints": ["hybrid", "future-unknown-hint"],
                "extensions": { "unknownExt": true }
            }
        }"#;

        let req = parse_js_request(&origin, github_get)?;
        assert_eq!(req.rp_id(), "github.com");
        assert!(!req.is_registration());

        Ok(())
    }

    #[test]
    fn parse_js_request_lowercases_rp_id_canonically() -> Result<(), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://login.GitHub.COM/session")?;

        let get_payload = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLWdpdGh1Yg",
                "rpId": "GitHub.COM"
            }
        }"#;
        let get_req = parse_js_request(&origin, get_payload)?;
        assert_eq!(get_req.rp_id(), "github.com");
        if let PasskeyRequest::Get { options, .. } = get_req {
            assert_eq!(options.public_key.rp_id, "github.com");
        } else {
            return Err("expected Get request".into());
        }

        let create_payload = r#"{
            "op": "create",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                "rp": { "id": "GitHub.COM", "name": "GitHub" },
                "user": { "id": "dXNlci0x", "name": "alice", "displayName": "Alice" },
                "pubKeyCredParams": [{ "type": "public-key", "alg": -7 }]
            }
        }"#;
        let create_req = parse_js_request(&origin, create_payload)?;
        assert_eq!(create_req.rp_id(), "github.com");
        if let PasskeyRequest::Create { options, .. } = create_req {
            assert_eq!(options.public_key.rp.id, "github.com");
        } else {
            return Err("expected Create request".into());
        }

        Ok(())
    }
}
