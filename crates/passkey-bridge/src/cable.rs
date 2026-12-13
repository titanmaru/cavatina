//! caBLEv2 (hybrid transport) ceremony orchestration and QR matrix encoding.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use url::Url;
use webauthn_authenticator_rs::AuthenticatorBackendHashedClientData;
use webauthn_authenticator_rs::cable::connect_cable_authenticator;
use webauthn_authenticator_rs::error::WebauthnCError;
use webauthn_authenticator_rs::types::{CableRequestType, CableState, EnrollSampleStatus};
use webauthn_authenticator_rs::ui::UiCallback;
use webauthn_rs_proto::{PublicKeyCredential, RegisterPublicKeyCredential};

use crate::protocol::{PasskeyError, PasskeyRequest};

/// Square boolean matrix representing a QR code (`true` = dark module).
#[derive(Debug, Clone)]
pub struct QrMatrix {
    /// Width and height of the square QR matrix in modules.
    pub width: usize,
    /// Row-major module values (`y * width + x`).
    pub modules: Vec<bool>,
}

impl QrMatrix {
    /// Encode a UTF-8 string (such as a `FIDO:/...` caBLE URL) into a `QrMatrix`.
    pub fn encode(data: &str) -> Result<Self, PasskeyError> {
        let code = qrcode::QrCode::new(data.as_bytes())
            .map_err(|e| PasskeyError::Serialization(format!("QR encode failed: {e}")))?;
        let width = code.width();
        let mut modules = Vec::with_capacity(width * width);
        for y in 0..width {
            for x in 0..width {
                modules.push(code[(x, y)] == qrcode::Color::Dark);
            }
        }
        Ok(Self { width, modules })
    }

    /// Returns `true` if module `(x, y)` is dark, or `false` if light or out of bounds.
    pub fn is_dark(&self, x: usize, y: usize) -> bool {
        if x >= self.width || y >= self.width {
            return false;
        }
        y.checked_mul(self.width)
            .and_then(|row| row.checked_add(x))
            .and_then(|idx| self.modules.get(idx))
            .copied()
            .unwrap_or(false)
    }
}

/// UI events emitted during a caBLE passkey ceremony.
#[derive(Debug, Clone)]
pub enum PasskeyUiEvent {
    /// Display the caBLE QR code for scanning with a mobile authenticator.
    QrCode {
        /// Raw `FIDO:/...` URL encoded in the QR code.
        fido_url: String,
        /// Rendered QR module matrix.
        qr: QrMatrix,
        /// Relying party identifier.
        rp_id: String,
        /// `true` for passkey creation, `false` for sign-in.
        is_registration: bool,
    },
    /// Human-readable status text for the ceremony UI.
    Status(String),
    /// Hide the QR code once the authenticator responds over BLE.
    DismissQr,
}

/// Handle to a running background caBLE passkey ceremony.
pub struct PasskeySession {
    /// Stream of UI events emitted while establishing and completing the ceremony.
    pub events: async_channel::Receiver<PasskeyUiEvent>,
    /// Single terminal ceremony result (serialized WebAuthn JSON credential or error).
    pub result: async_channel::Receiver<Result<String, PasskeyError>>,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
}

impl PasskeySession {
    /// Request cancellation of the active passkey ceremony.
    pub fn cancel(&mut self) {
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }
}

#[derive(Debug)]
struct BridgeUiCallback {
    events_tx: async_channel::Sender<PasskeyUiEvent>,
    rp_id: String,
    is_registration: bool,
}

impl UiCallback for BridgeUiCallback {
    fn request_pin(&self) -> Option<String> {
        None
    }

    fn request_touch(&self) {
        let _ = self
            .events_tx
            .try_send(PasskeyUiEvent::Status("Confirm on your iPhone…".into()));
    }

    fn processing(&self) {
        let _ = self
            .events_tx
            .try_send(PasskeyUiEvent::Status("Verifying passkey…".into()));
    }

    fn fingerprint_enrollment_feedback(
        &self,
        _remaining_samples: u32,
        _feedback: Option<EnrollSampleStatus>,
    ) {
    }

    fn cable_qr_code(&self, _request_type: CableRequestType, url: String) {
        match QrMatrix::encode(&url) {
            Ok(qr) => {
                let _ = self.events_tx.try_send(PasskeyUiEvent::QrCode {
                    fido_url: url,
                    qr,
                    rp_id: self.rp_id.clone(),
                    is_registration: self.is_registration,
                });
                let _ = self.events_tx.try_send(PasskeyUiEvent::Status(
                    "Scan the QR code with your iPhone camera".into(),
                ));
            }
            Err(err) => {
                tracing::error!(?err, "failed to encode caBLE QR code");
                let _ = self.events_tx.try_send(PasskeyUiEvent::Status(
                    "Failed to generate passkey QR code".into(),
                ));
            }
        }
    }

    fn dismiss_qr_code(&self) {
        let _ = self.events_tx.try_send(PasskeyUiEvent::DismissQr);
        let _ = self.events_tx.try_send(PasskeyUiEvent::Status(
            "Connecting to iPhone… confirm with Face ID".into(),
        ));
    }

    fn cable_status_update(&self, state: CableState) {
        let msg = match state {
            CableState::ConnectingToTunnelServer => "Connecting to passkey tunnel…",
            CableState::WaitingForInitiatorConnection => "Waiting for connection…",
            CableState::Handshaking => "Establishing encrypted connection…",
            CableState::WaitingForInitiatorResponse => "Waiting for browser response…",
            CableState::WaitingForInitiatorCommand => "Waiting for passkey command…",
            CableState::Processing => "Processing passkey…",
            CableState::WaitingForAuthenticatorResponse => {
                "Waiting for confirmation on your phone…"
            }
        };
        let _ = self.events_tx.try_send(PasskeyUiEvent::Status(msg.into()));
    }
}

/// Start a caBLEv2 passkey ceremony on a dedicated background thread.
pub fn start_cable_ceremony(origin: Url, request: PasskeyRequest) -> PasskeySession {
    let (events_tx, events_rx) = async_channel::bounded::<PasskeyUiEvent>(32);
    let (result_tx, result_rx) = async_channel::bounded::<Result<String, PasskeyError>>(1);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();

    let result_tx_err = result_tx.clone();
    let spawn_res = std::thread::Builder::new()
        .name("cavatina-passkey".into())
        .spawn(move || {
            let outcome = run_ceremony(origin, request, events_tx, cancel_rx);
            let _ = result_tx.send_blocking(outcome);
        });

    if let Err(err) = spawn_res {
        let _ = result_tx_err.send_blocking(Err(PasskeyError::Authenticator(format!(
            "Failed to spawn passkey worker thread: {err}"
        ))));
    }

    PasskeySession {
        events: events_rx,
        result: result_rx,
        cancel_tx: Some(cancel_tx),
    }
}

fn build_passkey_runtime() -> Result<tokio::runtime::Runtime, PasskeyError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| PasskeyError::Authenticator(format!("Failed to build Tokio runtime: {e}")))
}

fn run_ceremony(
    origin: Url,
    request: PasskeyRequest,
    events_tx: async_channel::Sender<PasskeyUiEvent>,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
) -> Result<String, PasskeyError> {
    let rt = build_passkey_runtime()?;

    let ui_cb = BridgeUiCallback {
        events_tx,
        rp_id: request.rp_id().to_string(),
        is_registration: request.is_registration(),
    };

    let req_type = if request.is_registration() {
        CableRequestType::MakeCredential
    } else {
        CableRequestType::GetAssertion
    };

    let mut auth = rt.block_on(async {
        tokio::select! {
            _ = cancel_rx => Err(PasskeyError::Cancelled),
            res = connect_cable_authenticator(req_type, &ui_cb) => {
                res.map_err(|e| PasskeyError::Bluetooth(format!("{e:?}")))
            }
        }
    })?;

    // webauthn-authenticator-rs internally uses futures::executor::block_on, which requires
    // an entered Tokio reactor context rather than wrapping in rt.block_on.
    let _guard = rt.enter();

    execute_ceremony_with_backend(&mut auth, &origin, request)
}

fn execute_ceremony_with_backend(
    backend: &mut impl AuthenticatorBackendHashedClientData,
    origin: &Url,
    request: PasskeyRequest,
) -> Result<String, PasskeyError> {
    match request {
        PasskeyRequest::Create { options, .. } => {
            let pk = options.public_key;
            let timeout_ms = pk.timeout.map_or(60_000, |t| t.min(60_000));
            let client_data_json =
                build_client_data_json("webauthn.create", &pk.challenge, origin)?;
            let client_data_hash = Sha256::digest(&client_data_json).to_vec();
            let mut cred = backend
                .perform_register(client_data_hash, pk, timeout_ms)
                .map_err(map_authenticator_error)?;
            cred.response.client_data_json = client_data_json;
            normalize_registration_credential(&mut cred)?;
            serde_json::to_string(&cred).map_err(|e| PasskeyError::Serialization(e.to_string()))
        }
        PasskeyRequest::Get { options, .. } => {
            let pk = options.public_key;
            let timeout_ms = pk.timeout.map_or(60_000, |t| t.min(60_000));
            let client_data_json = build_client_data_json("webauthn.get", &pk.challenge, origin)?;
            let client_data_hash = Sha256::digest(&client_data_json).to_vec();
            let mut cred = backend
                .perform_auth(client_data_hash, pk, timeout_ms)
                .map_err(map_authenticator_error)?;
            cred.response.client_data_json = client_data_json;
            normalize_assertion_credential(&mut cred);
            serde_json::to_string(&cred).map_err(|e| PasskeyError::Serialization(e.to_string()))
        }
    }
}

/// Builds W3C WebAuthn `clientDataJSON` using HTML origin ASCII serialization
/// (e.g. `"https://webauthn.io"` with NO trailing slash).
fn build_client_data_json(
    ceremony_type: &str,
    challenge: &[u8],
    origin: &Url,
) -> Result<Vec<u8>, PasskeyError> {
    let origin_str = origin.origin().ascii_serialization();
    let challenge_b64 = URL_SAFE_NO_PAD.encode(challenge);
    let payload = serde_json::json!({
        "type": ceremony_type,
        "challenge": challenge_b64,
        "origin": origin_str,
        "crossOrigin": false,
    });
    serde_json::to_vec(&payload).map_err(|e| PasskeyError::Serialization(e.to_string()))
}

/// Fixes upstream `webauthn-authenticator-rs` CTAP2 registration output:
/// `ctap20.rs` sets `type_` to the attestation format (`"none"`/`"packed"`) and leaves
/// `id`/`raw_id` empty. Per WebAuthn Level 2/3, `type` must be `"public-key"` and
/// `rawId`/`id` must be the credential ID embedded in `attestationObject.authData`.
fn normalize_registration_credential(
    cred: &mut RegisterPublicKeyCredential,
) -> Result<(), PasskeyError> {
    cred.type_ = String::from("public-key");

    if cred.raw_id.is_empty()
        && let Some(cred_id) = extract_cred_id_from_attestation(&cred.response.attestation_object)?
    {
        cred.id = URL_SAFE_NO_PAD.encode(&cred_id);
        cred.raw_id = cred_id;
    } else if cred.id.is_empty() && !cred.raw_id.is_empty() {
        cred.id = URL_SAFE_NO_PAD.encode(&cred.raw_id);
    }

    Ok(())
}

fn normalize_assertion_credential(cred: &mut PublicKeyCredential) {
    cred.type_ = String::from("public-key");
    if cred.id.is_empty() && !cred.raw_id.is_empty() {
        cred.id = URL_SAFE_NO_PAD.encode(&cred.raw_id);
    }
}

/// Extracts `credentialId` from CBOR-encoded `attestationObject` → `authData` (WebAuthn §6.1).
fn extract_cred_id_from_attestation(
    attestation_cbor: &[u8],
) -> Result<Option<Vec<u8>>, PasskeyError> {
    let val: serde_cbor_2::Value = serde_cbor_2::from_slice(attestation_cbor)
        .map_err(|e| PasskeyError::Serialization(format!("Invalid attestationObject CBOR: {e}")))?;

    let serde_cbor_2::Value::Map(map) = val else {
        return Ok(None);
    };

    let auth_data = map.iter().find_map(|(k, v)| match (k, v) {
        (serde_cbor_2::Value::Text(key), serde_cbor_2::Value::Bytes(bytes))
            if key == "authData" =>
        {
            Some(bytes.as_slice())
        }
        _ => None,
    });

    let Some(auth_data) = auth_data else {
        return Ok(None);
    };

    // authData layout: rpIdHash (32) | flags (1) | signCount (4) | aaguid (16) | credIdLen (2) | credId
    if auth_data.len() < 55 {
        return Ok(None);
    }
    let flags = auth_data[32];
    const FLAG_ATTESTED_CREDENTIAL_DATA: u8 = 0x40;
    if (flags & FLAG_ATTESTED_CREDENTIAL_DATA) == 0 {
        return Ok(None);
    }

    let cred_len = usize::from(u16::from_be_bytes([auth_data[53], auth_data[54]]));
    let end = 55usize.saturating_add(cred_len);
    if auth_data.len() < end {
        return Ok(None);
    }

    Ok(Some(auth_data[55..end].to_vec()))
}

fn map_authenticator_error(err: WebauthnCError) -> PasskeyError {
    match err {
        WebauthnCError::Cancelled => PasskeyError::Cancelled,
        other => PasskeyError::Authenticator(format!("{other:?}")),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use webauthn_rs_proto::{
        AuthenticationExtensionsClientOutputs, AuthenticatorAssertionResponseRaw,
        AuthenticatorAttestationResponseRaw, PublicKeyCredentialCreationOptions,
        PublicKeyCredentialRequestOptions, RegistrationExtensionsClientOutputs,
    };

    use super::*;
    use crate::protocol::{parse_js_request, validate_origin};

    fn build_test_attestation_cbor(cred_id: &[u8]) -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut auth_data = vec![0u8; 32]; // rpIdHash
        auth_data.push(0x45); // UP | UV | AT
        auth_data.extend_from_slice(&[0u8; 4]); // signCount
        auth_data.extend_from_slice(&[0u8; 16]); // aaguid
        let len_be = u16::try_from(cred_id.len())?.to_be_bytes();
        auth_data.extend_from_slice(&len_be);
        auth_data.extend_from_slice(cred_id);

        let mut map = BTreeMap::new();
        map.insert(
            serde_cbor_2::Value::Text("fmt".into()),
            serde_cbor_2::Value::Text("none".into()),
        );
        map.insert(
            serde_cbor_2::Value::Text("authData".into()),
            serde_cbor_2::Value::Bytes(auth_data),
        );
        Ok(serde_cbor_2::to_vec(&serde_cbor_2::Value::Map(map))?)
    }

    struct MockCtap2Backend {
        attestation_object: Vec<u8>,
        assertion_raw_id: Vec<u8>,
        last_client_data_hash: Option<Vec<u8>>,
    }

    impl AuthenticatorBackendHashedClientData for MockCtap2Backend {
        fn perform_register(
            &mut self,
            client_data_hash: Vec<u8>,
            _options: PublicKeyCredentialCreationOptions,
            _timeout_ms: u32,
        ) -> Result<RegisterPublicKeyCredential, WebauthnCError> {
            self.last_client_data_hash = Some(client_data_hash);
            Ok(RegisterPublicKeyCredential {
                id: String::new(),
                raw_id: Vec::new(),
                type_: String::from("none"),
                extensions: RegistrationExtensionsClientOutputs::default(),
                response: AuthenticatorAttestationResponseRaw {
                    attestation_object: self.attestation_object.clone(),
                    client_data_json: Vec::new(),
                    transports: None,
                },
            })
        }

        fn perform_auth(
            &mut self,
            client_data_hash: Vec<u8>,
            _options: PublicKeyCredentialRequestOptions,
            _timeout_ms: u32,
        ) -> Result<PublicKeyCredential, WebauthnCError> {
            self.last_client_data_hash = Some(client_data_hash);
            Ok(PublicKeyCredential {
                id: String::new(),
                raw_id: self.assertion_raw_id.clone(),
                type_: String::from("none"),
                extensions: AuthenticationExtensionsClientOutputs::default(),
                response: AuthenticatorAssertionResponseRaw {
                    authenticator_data: vec![0xAA; 37],
                    client_data_json: Vec::new(),
                    signature: vec![0xBB; 64],
                    user_handle: Some(vec![0x01, 0x02]),
                },
            })
        }
    }

    #[test]
    fn qr_matrix_encodes_fido_url_and_checks_bounds() -> Result<(), Box<dyn std::error::Error>> {
        let qr = QrMatrix::encode("FIDO:/0123456789")?;
        assert!(qr.width > 0);
        assert_eq!(qr.modules.len(), qr.width * qr.width);

        // Top-left finder pattern corner is always dark in standard QR codes.
        assert!(qr.is_dark(0, 0));

        // Out-of-bounds reads never panic and return false.
        assert!(!qr.is_dark(qr.width, 0));
        assert!(!qr.is_dark(0, qr.width));
        assert!(!qr.is_dark(usize::MAX, usize::MAX));

        Ok(())
    }

    #[test]
    fn normalize_registration_extracts_cred_id_and_sets_public_key_type()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected_cred_id = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x01, 0x02, 0x03, 0x04];
        let attestation_cbor = build_test_attestation_cbor(&expected_cred_id)?;

        let mut cred = RegisterPublicKeyCredential {
            id: String::new(),
            raw_id: Vec::new(),
            type_: String::from("none"),
            extensions: RegistrationExtensionsClientOutputs::default(),
            response: AuthenticatorAttestationResponseRaw {
                attestation_object: attestation_cbor,
                client_data_json: b"{}".to_vec(),
                transports: None,
            },
        };

        normalize_registration_credential(&mut cred)?;

        assert_eq!(cred.type_, "public-key");
        assert_eq!(cred.raw_id, expected_cred_id);
        assert_eq!(cred.id, URL_SAFE_NO_PAD.encode(&expected_cred_id));
        Ok(())
    }

    #[test]
    fn normalize_assertion_overrides_bad_type_and_backfills_id() {
        let raw_id = vec![0xCA, 0xFE, 0xBA, 0xBE, 0x01, 0x02];
        let mut cred = PublicKeyCredential {
            id: String::new(),
            raw_id: raw_id.clone(),
            type_: String::from("none"),
            extensions: AuthenticationExtensionsClientOutputs::default(),
            response: AuthenticatorAssertionResponseRaw {
                authenticator_data: vec![0xAA; 37],
                client_data_json: b"{}".to_vec(),
                signature: vec![0xBB; 64],
                user_handle: None,
            },
        };

        normalize_assertion_credential(&mut cred);

        assert_eq!(cred.type_, "public-key");
        assert_eq!(cred.raw_id, raw_id);
        assert_eq!(cred.id, URL_SAFE_NO_PAD.encode(&raw_id));
    }

    #[test]
    fn client_data_json_serializes_origin_without_trailing_slash()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin = Url::parse("https://webauthn.io/")?;
        let bytes = build_client_data_json("webauthn.create", b"test-challenge", &origin)?;
        let parsed: serde_json::Value = serde_json::from_slice(&bytes)?;

        assert_eq!(parsed["type"], "webauthn.create");
        assert_eq!(parsed["origin"], "https://webauthn.io");
        assert_eq!(parsed["crossOrigin"], false);
        assert_eq!(
            parsed["challenge"],
            URL_SAFE_NO_PAD.encode(b"test-challenge")
        );
        Ok(())
    }

    #[test]
    fn passkey_runtime_drives_io_under_futures_block_on() -> Result<(), Box<dyn std::error::Error>>
    {
        let rt = build_passkey_runtime()?;
        let mut client = rt.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;

            tokio::spawn(async move {
                if let Ok((mut server, _)) = listener.accept().await {
                    let mut req = [0u8; 4];
                    if server.read_exact(&mut req).await.is_ok() {
                        let _ = server.write_all(b"pong").await;
                    }
                }
            });

            tokio::net::TcpStream::connect(addr).await
        })?;

        let _guard = rt.enter();
        let mut buf = [0u8; 4];
        futures::executor::block_on(tokio::time::timeout(Duration::from_secs(2), async {
            client.write_all(b"ping").await?;
            client.read_exact(&mut buf).await?;
            Ok::<_, std::io::Error>(())
        }))??;

        assert_eq!(buf, *b"pong");
        Ok(())
    }

    #[test]
    fn end_to_end_registration_ceremony_produces_spec_compliant_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected_cred_id = vec![0xDE, 0xAD, 0xBE, 0xEF, 0xCA, 0xFE, 0x12, 0x34];
        let attestation_object = build_test_attestation_cbor(&expected_cred_id)?;
        let mut mock = MockCtap2Backend {
            attestation_object,
            assertion_raw_id: Vec::new(),
            last_client_data_hash: None,
        };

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
        let req = parse_js_request(&origin, create_json)?;

        let response_json = execute_ceremony_with_backend(&mut mock, &origin, req)?;
        let json: serde_json::Value = serde_json::from_str(&response_json)?;

        assert_eq!(json["type"], "public-key");
        let expected_b64 = URL_SAFE_NO_PAD.encode(&expected_cred_id);
        assert_eq!(json["rawId"], expected_b64);
        assert_eq!(json["id"], json["rawId"]);

        let id_str = json["id"].as_str().ok_or("missing id string")?;
        assert!(!id_str.contains('=') && !id_str.contains('+') && !id_str.contains('/'));

        let client_data_b64 = json["response"]["clientDataJSON"]
            .as_str()
            .ok_or("missing clientDataJSON string")?;
        let decoded_client_data = URL_SAFE_NO_PAD.decode(client_data_b64)?;
        let client_data: serde_json::Value = serde_json::from_slice(&decoded_client_data)?;

        assert_eq!(client_data["type"], "webauthn.create");
        assert_eq!(client_data["origin"], "https://webauthn.io");
        assert_eq!(client_data["crossOrigin"], false);
        assert_eq!(
            Some(Sha256::digest(&decoded_client_data).to_vec()),
            mock.last_client_data_hash
        );

        Ok(())
    }

    #[test]
    fn end_to_end_authentication_ceremony_produces_spec_compliant_json()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected_cred_id = vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let expected_b64 = URL_SAFE_NO_PAD.encode(&expected_cred_id);
        let mut mock = MockCtap2Backend {
            attestation_object: Vec::new(),
            assertion_raw_id: expected_cred_id,
            last_client_data_hash: None,
        };

        let origin = validate_origin("http://localhost:8080/login")?;
        let get_json = format!(
            r#"{{
                "op": "get",
                "publicKey": {{
                    "challenge": "Y2hhbGxlbmdlLTQ1Ng",
                    "allowCredentials": [
                        {{ "type": "public-key", "id": "{expected_b64}" }}
                    ]
                }}
            }}"#
        );
        let req = parse_js_request(&origin, &get_json)?;

        let response_json = execute_ceremony_with_backend(&mut mock, &origin, req)?;
        let json: serde_json::Value = serde_json::from_str(&response_json)?;

        assert_eq!(json["type"], "public-key");
        assert!(!expected_b64.is_empty());
        assert_eq!(json["rawId"], expected_b64);
        assert_eq!(json["id"], json["rawId"]);

        let client_data_b64 = json["response"]["clientDataJSON"]
            .as_str()
            .ok_or("missing clientDataJSON string")?;
        let decoded_client_data = URL_SAFE_NO_PAD.decode(client_data_b64)?;
        let client_data: serde_json::Value = serde_json::from_slice(&decoded_client_data)?;

        assert_eq!(client_data["type"], "webauthn.get");
        assert_eq!(client_data["origin"], "http://localhost:8080");
        assert_eq!(client_data["crossOrigin"], false);
        assert_eq!(
            Some(Sha256::digest(&decoded_client_data).to_vec()),
            mock.last_client_data_hash
        );

        Ok(())
    }
}
