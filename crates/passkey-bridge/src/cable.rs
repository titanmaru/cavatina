//! caBLEv2 (hybrid transport) ceremony orchestration and QR matrix encoding.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use sha2::{Digest, Sha256};
use url::Url;
use webauthn_authenticator_rs::AuthenticatorBackendHashedClientData;
use webauthn_authenticator_rs::cable::connect_cable_tunnel;
use webauthn_authenticator_rs::error::WebauthnCError;
use webauthn_authenticator_rs::transport::Token;
use webauthn_authenticator_rs::types::{CableRequestType, CableState, EnrollSampleStatus};
use webauthn_authenticator_rs::ui::UiCallback;
use webauthn_rs_proto::{AuthenticatorTransport, PublicKeyCredential, RegisterPublicKeyCredential};

use crate::protocol::{PasskeyError, PasskeyRequest};

const MIN_CEREMONY_TIMEOUT_MS: u64 = 1_000;
const MAX_CEREMONY_TIMEOUT_MS: u64 = 60_000;
const DEFAULT_CEREMONY_TIMEOUT_MS: u64 = 60_000;
const TRANSPORT_CLOSE_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CancelState {
    None,
    Cancelled,
    TimedOut,
}

async fn wait_cancel_state(rx: &mut tokio::sync::watch::Receiver<CancelState>) -> CancelState {
    loop {
        let state = *rx.borrow_and_update();
        if state != CancelState::None {
            return state;
        }
        if rx.changed().await.is_err() {
            return CancelState::Cancelled;
        }
    }
}

fn cancel_state_to_error(state: CancelState) -> PasskeyError {
    match state {
        CancelState::TimedOut => PasskeyError::Timeout,
        CancelState::Cancelled | CancelState::None => PasskeyError::Cancelled,
    }
}

fn current_cancel_error(
    cancel_rx: &tokio::sync::watch::Receiver<CancelState>,
    deadline: tokio::time::Instant,
) -> Option<PasskeyError> {
    match *cancel_rx.borrow() {
        CancelState::Cancelled => Some(PasskeyError::Cancelled),
        CancelState::TimedOut => Some(PasskeyError::Timeout),
        CancelState::None if tokio::time::Instant::now() >= deadline => Some(PasskeyError::Timeout),
        CancelState::None => None,
    }
}

async fn close_token_bounded<T: Token>(token: &mut T) {
    let _ = tokio::time::timeout(TRANSPORT_CLOSE_TIMEOUT, token.close()).await;
}

/// Transport wrapper that propagates ceremony cancellation and deadlines into
/// every async `Token` operation (including synchronous `futures::executor::block_on`
/// calls inside `CtapAuthenticator`) and closes the inner transport on abort.
#[derive(Debug)]
struct CancellableToken<T> {
    inner: T,
    deadline: tokio::time::Instant,
    cancel_rx: tokio::sync::watch::Receiver<CancelState>,
}

impl<T> CancellableToken<T> {
    fn new(
        inner: T,
        deadline: tokio::time::Instant,
        cancel_rx: tokio::sync::watch::Receiver<CancelState>,
    ) -> Self {
        Self {
            inner,
            deadline,
            cancel_rx,
        }
    }
}

#[async_trait]
impl<T: Token> Token for CancellableToken<T> {
    type Id = T::Id;

    fn has_button(&self) -> bool {
        self.inner.has_button()
    }

    fn get_transport(&self) -> AuthenticatorTransport {
        self.inner.get_transport()
    }

    async fn transmit_raw<U>(&mut self, cbor: &[u8], ui: &U) -> Result<Vec<u8>, WebauthnCError>
    where
        U: UiCallback,
    {
        if current_cancel_error(&self.cancel_rx, self.deadline).is_some() {
            close_token_bounded(&mut self.inner).await;
            return Err(WebauthnCError::Cancelled);
        }

        let mut cancel_rx = self.cancel_rx.clone();
        let deadline = self.deadline;
        let outcome = tokio::select! {
            biased;
            _ = wait_cancel_state(&mut cancel_rx) => None,
            _ = tokio::time::sleep_until(deadline) => None,
            res = self.inner.transmit_raw(cbor, ui) => Some(res),
        };

        match outcome {
            Some(res) => res,
            None => {
                close_token_bounded(&mut self.inner).await;
                Err(WebauthnCError::Cancelled)
            }
        }
    }

    async fn cancel(&mut self) -> Result<(), WebauthnCError> {
        self.inner.cancel().await
    }

    async fn init(&mut self) -> Result<(), WebauthnCError> {
        if current_cancel_error(&self.cancel_rx, self.deadline).is_some() {
            close_token_bounded(&mut self.inner).await;
            return Err(WebauthnCError::Cancelled);
        }

        let mut cancel_rx = self.cancel_rx.clone();
        let deadline = self.deadline;
        let outcome = tokio::select! {
            biased;
            _ = wait_cancel_state(&mut cancel_rx) => None,
            _ = tokio::time::sleep_until(deadline) => None,
            res = self.inner.init() => Some(res),
        };

        match outcome {
            Some(res) => res,
            None => {
                close_token_bounded(&mut self.inner).await;
                Err(WebauthnCError::Cancelled)
            }
        }
    }

    async fn close(&mut self) -> Result<(), WebauthnCError> {
        close_token_bounded(&mut self.inner).await;
        Ok(())
    }
}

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
    cancelled: Arc<AtomicBool>,
    cancel_tx: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(test)]
    worker_done: async_channel::Receiver<()>,
}

impl PasskeySession {
    /// Request cancellation of the active passkey ceremony.
    pub fn cancel(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
        if let Some(tx) = self.cancel_tx.take() {
            let _ = tx.send(());
        }
    }

    #[cfg(test)]
    fn wait_worker_exit(&self, max_wait: Duration) -> bool {
        let start = std::time::Instant::now();
        while start.elapsed() < max_wait {
            match self.worker_done.try_recv() {
                Ok(()) | Err(async_channel::TryRecvError::Closed) => return true,
                Err(async_channel::TryRecvError::Empty) => {
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
        false
    }
}

impl Drop for PasskeySession {
    fn drop(&mut self) {
        self.cancel();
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

/// Computes the clamped end-to-end ceremony timeout from the WebAuthn request options.
pub fn effective_ceremony_timeout(request: &PasskeyRequest) -> Duration {
    let ms = request
        .requested_timeout_ms()
        .map(u64::from)
        .unwrap_or(DEFAULT_CEREMONY_TIMEOUT_MS)
        .clamp(MIN_CEREMONY_TIMEOUT_MS, MAX_CEREMONY_TIMEOUT_MS);
    Duration::from_millis(ms)
}

/// Start a caBLEv2 passkey ceremony on a dedicated background thread.
pub fn start_cable_ceremony(origin: Url, request: PasskeyRequest) -> PasskeySession {
    let timeout = effective_ceremony_timeout(&request);
    start_ceremony_with_runner(
        origin,
        request,
        timeout,
        |rt, origin, request, ui_cb, deadline, cancel_state_rx| {
            let req_type = if request.is_registration() {
                CableRequestType::MakeCredential
            } else {
                CableRequestType::GetAssertion
            };

            let mut tunnel = rt.block_on(async {
                let mut rx = cancel_state_rx.clone();
                tokio::select! {
                    biased;
                    state = wait_cancel_state(&mut rx) => Err(cancel_state_to_error(state)),
                    _ = tokio::time::sleep_until(deadline) => Err(PasskeyError::Timeout),
                    res = connect_cable_tunnel(req_type, ui_cb) => {
                        res.map_err(|e| PasskeyError::Bluetooth(format!("{e:?}")))
                    }
                }
            })?;

            if let Some(err) = current_cancel_error(&cancel_state_rx, deadline) {
                rt.block_on(close_token_bounded(&mut tunnel));
                return Err(err);
            }

            let mut auth = tunnel
                .into_authenticator_with(
                    |t| CancellableToken::new(t, deadline, cancel_state_rx.clone()),
                    ui_cb,
                )
                .ok_or_else(|| {
                    PasskeyError::Authenticator(
                        "Authenticator supports no compatible CTAP2 version".into(),
                    )
                })?;

            let remaining_ms = remaining_timeout_ms(deadline)?;
            // webauthn-authenticator-rs internally uses futures::executor::block_on, which requires
            // an entered Tokio reactor context rather than wrapping in rt.block_on.
            let _guard = rt.enter();
            execute_ceremony_with_backend_timeout(&mut auth, &origin, request, remaining_ms)
        },
    )
}

fn send_terminal_once(
    completed: &AtomicBool,
    result_tx: &async_channel::Sender<Result<String, PasskeyError>>,
    outcome: Result<String, PasskeyError>,
) {
    if !completed.swap(true, Ordering::SeqCst) {
        let _ = result_tx.send_blocking(outcome);
    }
}

fn remaining_timeout_ms(deadline: tokio::time::Instant) -> Result<u32, PasskeyError> {
    let now = tokio::time::Instant::now();
    if now >= deadline {
        return Err(PasskeyError::Timeout);
    }
    let rem = deadline
        .saturating_duration_since(now)
        .as_millis()
        .clamp(1, u128::from(MAX_CEREMONY_TIMEOUT_MS));
    Ok(u32::try_from(rem).unwrap_or(60_000))
}

struct WorkerExitGuard {
    #[cfg(test)]
    done_tx: async_channel::Sender<()>,
}

impl Drop for WorkerExitGuard {
    fn drop(&mut self) {
        #[cfg(test)]
        {
            let _ = self.done_tx.try_send(());
            self.done_tx.close();
        }
    }
}

fn start_ceremony_with_runner<F>(
    origin: Url,
    request: PasskeyRequest,
    timeout: Duration,
    runner: F,
) -> PasskeySession
where
    F: FnOnce(
            &tokio::runtime::Runtime,
            Url,
            PasskeyRequest,
            &BridgeUiCallback,
            tokio::time::Instant,
            tokio::sync::watch::Receiver<CancelState>,
        ) -> Result<String, PasskeyError>
        + Send
        + 'static,
{
    let (events_tx, events_rx) = async_channel::bounded::<PasskeyUiEvent>(32);
    let (result_tx, result_rx) = async_channel::bounded::<Result<String, PasskeyError>>(1);
    let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel::<()>();
    let cancelled = Arc::new(AtomicBool::new(false));
    let cancelled_worker = Arc::clone(&cancelled);
    #[cfg(test)]
    let (done_tx, worker_done) = async_channel::bounded::<()>(1);

    let result_tx_err = result_tx.clone();
    #[cfg(test)]
    let done_tx_err = done_tx.clone();
    let spawn_res = std::thread::Builder::new()
        .name("cavatina-passkey".into())
        .spawn(move || {
            let _exit_guard = WorkerExitGuard {
                #[cfg(test)]
                done_tx,
            };
            run_ceremony_worker(
                origin,
                request,
                timeout,
                events_tx,
                result_tx,
                cancelled_worker,
                cancel_rx,
                runner,
            );
        });

    if let Err(err) = spawn_res {
        let _ = result_tx_err.send_blocking(Err(PasskeyError::Authenticator(format!(
            "Failed to spawn passkey worker thread: {err}"
        ))));
        #[cfg(test)]
        {
            let _ = done_tx_err.try_send(());
            done_tx_err.close();
        }
    }

    PasskeySession {
        events: events_rx,
        result: result_rx,
        cancelled,
        cancel_tx: Some(cancel_tx),
        #[cfg(test)]
        worker_done,
    }
}

fn build_passkey_runtime() -> Result<tokio::runtime::Runtime, PasskeyError> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .map_err(|e| PasskeyError::Authenticator(format!("Failed to build Tokio runtime: {e}")))
}

#[allow(clippy::too_many_arguments)]
fn run_ceremony_worker<F>(
    origin: Url,
    request: PasskeyRequest,
    timeout: Duration,
    events_tx: async_channel::Sender<PasskeyUiEvent>,
    result_tx: async_channel::Sender<Result<String, PasskeyError>>,
    cancelled: Arc<AtomicBool>,
    cancel_rx: tokio::sync::oneshot::Receiver<()>,
    runner: F,
) where
    F: FnOnce(
        &tokio::runtime::Runtime,
        Url,
        PasskeyRequest,
        &BridgeUiCallback,
        tokio::time::Instant,
        tokio::sync::watch::Receiver<CancelState>,
    ) -> Result<String, PasskeyError>,
{
    let completed = Arc::new(AtomicBool::new(false));
    if cancelled.load(Ordering::SeqCst) {
        events_tx.close();
        send_terminal_once(&completed, &result_tx, Err(PasskeyError::Cancelled));
        return;
    }

    let rt = match build_passkey_runtime() {
        Ok(rt) => rt,
        Err(err) => {
            events_tx.close();
            send_terminal_once(&completed, &result_tx, Err(err));
            return;
        }
    };

    let deadline = tokio::time::Instant::now() + timeout;
    let (cancel_state_tx, cancel_state_rx) = tokio::sync::watch::channel(CancelState::None);

    // Dedicated watcher on the Tokio worker thread propagates cancellation and
    // end-to-end deadlines into both connect and CTAP2 transport operations and
    // guarantees prompt terminal result delivery.
    let watcher = {
        let cancelled_watch = Arc::clone(&cancelled);
        let completed_watch = Arc::clone(&completed);
        let result_tx_watch = result_tx.clone();
        let events_tx_watch = events_tx.clone();
        rt.spawn(async move {
            tokio::select! {
                biased;
                _ = cancel_rx => {
                    cancelled_watch.store(true, Ordering::SeqCst);
                    let _ = cancel_state_tx.send(CancelState::Cancelled);
                    events_tx_watch.close();
                    send_terminal_once(
                        &completed_watch,
                        &result_tx_watch,
                        Err(PasskeyError::Cancelled),
                    );
                }
                _ = tokio::time::sleep_until(deadline) => {
                    let _ = cancel_state_tx.send(CancelState::TimedOut);
                    events_tx_watch.close();
                    send_terminal_once(
                        &completed_watch,
                        &result_tx_watch,
                        Err(PasskeyError::Timeout),
                    );
                }
            }
        })
    };

    let ui_cb = BridgeUiCallback {
        events_tx: events_tx.clone(),
        rp_id: request.rp_id().to_string(),
        is_registration: request.is_registration(),
    };

    let outcome = runner(
        &rt,
        origin,
        request,
        &ui_cb,
        deadline,
        cancel_state_rx.clone(),
    );
    watcher.abort();
    events_tx.close();

    let final_outcome = match *cancel_state_rx.borrow() {
        CancelState::Cancelled => Err(PasskeyError::Cancelled),
        CancelState::TimedOut => Err(PasskeyError::Timeout),
        CancelState::None if cancelled.load(Ordering::SeqCst) => Err(PasskeyError::Cancelled),
        CancelState::None => outcome,
    };
    send_terminal_once(&completed, &result_tx, final_outcome);
    // Give background tasks (e.g. BLE scanner teardown after `tx.closed()`)
    // a brief window to run `stop_scan()` before the Tokio runtime drops.
    rt.block_on(tokio::time::sleep(Duration::from_millis(25)));
}

#[cfg(test)]
fn execute_ceremony_with_backend(
    backend: &mut impl AuthenticatorBackendHashedClientData,
    origin: &Url,
    request: PasskeyRequest,
) -> Result<String, PasskeyError> {
    let timeout_ms =
        u32::try_from(effective_ceremony_timeout(&request).as_millis()).unwrap_or(60_000);
    execute_ceremony_with_backend_timeout(backend, origin, request, timeout_ms)
}

fn execute_ceremony_with_backend_timeout(
    backend: &mut impl AuthenticatorBackendHashedClientData,
    origin: &Url,
    request: PasskeyRequest,
    timeout_ms: u32,
) -> Result<String, PasskeyError> {
    match request {
        PasskeyRequest::Create { options, .. } => {
            let pk = options.public_key;
            let client_data_json =
                build_client_data_json("webauthn.create", &pk.challenge, origin)?;
            let client_data_hash = Sha256::digest(&client_data_json).to_vec();
            let mut cred = backend
                .perform_register(client_data_hash, pk, timeout_ms)
                .map_err(map_authenticator_error)?;
            cred.response.client_data_json = client_data_json;
            normalize_registration_credential(&mut cred)?;
            serialize_clean_credential(&cred)
        }
        PasskeyRequest::Get { options, .. } => {
            let pk = options.public_key;
            let client_data_json = build_client_data_json("webauthn.get", &pk.challenge, origin)?;
            let client_data_hash = Sha256::digest(&client_data_json).to_vec();
            let mut cred = backend
                .perform_auth(client_data_hash, pk, timeout_ms)
                .map_err(map_authenticator_error)?;
            cred.response.client_data_json = client_data_json;
            normalize_assertion_credential(&mut cred);
            let auth_flags = cred
                .response
                .authenticator_data
                .get(32)
                .copied()
                .unwrap_or(0);
            tracing::debug!(
                cred_id_len = cred.raw_id.len(),
                auth_data_len = cred.response.authenticator_data.len(),
                auth_data_flags = format_args!("0x{auth_flags:02x}"),
                has_user_handle = cred.response.user_handle.is_some(),
                user_handle_len = cred.response.user_handle.as_ref().map_or(0, Vec::len),
                "WebAuthn assertion produced"
            );
            serialize_clean_credential(&cred)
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

/// Serializes a WebAuthn credential while stripping null-valued fields inside `extensions`
/// (upstream `webauthn-rs-proto` serializes `None` extension outputs as `"appid": null`,
/// `"hmac_get_secret": null`, which breaks strict RPs like GitHub).
fn serialize_clean_credential<T: serde::Serialize>(cred: &T) -> Result<String, PasskeyError> {
    let mut val =
        serde_json::to_value(cred).map_err(|e| PasskeyError::Serialization(e.to_string()))?;
    if let Some(ext) = val
        .get_mut("extensions")
        .and_then(serde_json::Value::as_object_mut)
    {
        ext.retain(|_, v| !v.is_null());
    }
    serde_json::to_string(&val).map_err(|e| PasskeyError::Serialization(e.to_string()))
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
        assert_eq!(
            json["response"]["userHandle"],
            URL_SAFE_NO_PAD.encode([0x01u8, 0x02u8])
        );

        Ok(())
    }

    #[test]
    fn ctap2_get_assertion_response_preserves_user_handle() -> Result<(), Box<dyn std::error::Error>>
    {
        use webauthn_authenticator_rs::ctap2::commands::GetAssertionResponse;

        let expected_user_id = b"github-user-handle-42".to_vec();
        let cred_id = vec![0xAA, 0xBB, 0xCC, 0xDD];

        let mut cbor_map: BTreeMap<u32, serde_cbor_2::Value> = BTreeMap::new();
        cbor_map.insert(
            0x01,
            serde_cbor_2::Value::Map(BTreeMap::from([
                (
                    serde_cbor_2::Value::Text("id".into()),
                    serde_cbor_2::Value::Bytes(cred_id.clone()),
                ),
                (
                    serde_cbor_2::Value::Text("type".into()),
                    serde_cbor_2::Value::Text("public-key".into()),
                ),
            ])),
        );
        cbor_map.insert(0x02, serde_cbor_2::Value::Bytes(vec![0x11; 37]));
        cbor_map.insert(0x03, serde_cbor_2::Value::Bytes(vec![0x22; 64]));
        cbor_map.insert(
            0x04,
            serde_cbor_2::Value::Map(BTreeMap::from([
                (
                    serde_cbor_2::Value::Text("id".into()),
                    serde_cbor_2::Value::Bytes(expected_user_id.clone()),
                ),
                (
                    serde_cbor_2::Value::Text("name".into()),
                    serde_cbor_2::Value::Text("titanmaru".into()),
                ),
            ])),
        );

        let parsed = GetAssertionResponse::try_from(cbor_map)?;
        assert_eq!(parsed.user_handle, Some(expected_user_id.clone()));
        assert_eq!(
            parsed.credential.as_ref().map(|c| c.id.as_slice()),
            Some(cred_id.as_slice())
        );

        // Verify round-trip back to CBOR map retains key 0x04 -> { "id": Bytes(...) }.
        let round_trip: BTreeMap<u32, serde_cbor_2::Value> = parsed.into();
        let reparsed = GetAssertionResponse::try_from(round_trip)?;
        assert_eq!(reparsed.user_handle, Some(expected_user_id));

        Ok(())
    }

    #[test]
    fn end_to_end_github_discoverable_auth_preserves_user_handle()
    -> Result<(), Box<dyn std::error::Error>> {
        let expected_cred_id = vec![0xDE, 0xAD, 0xBE, 0xEF];
        let mut mock = MockCtap2Backend {
            attestation_object: Vec::new(),
            assertion_raw_id: expected_cred_id.clone(),
            last_client_data_hash: None,
        };

        let origin = validate_origin("https://github.com/login")?;
        let get_json = r#"{
            "op": "get",
            "publicKey": {
                "challenge": "Y2hhbGxlbmdlLWdpdGh1Yg",
                "rpId": "github.com",
                "allowCredentials": [],
                "userVerification": "preferred",
                "hints": ["hybrid"]
            }
        }"#;
        let req = parse_js_request(&origin, get_json)?;
        let response_json = execute_ceremony_with_backend(&mut mock, &origin, req)?;
        let json: serde_json::Value = serde_json::from_str(&response_json)?;

        assert_eq!(json["type"], "public-key");
        assert_eq!(json["rawId"], URL_SAFE_NO_PAD.encode(&expected_cred_id));
        assert_eq!(
            json["response"]["userHandle"],
            URL_SAFE_NO_PAD.encode([0x01u8, 0x02u8])
        );
        // Must not leak null extension placeholders ("appid": null, "hmac_get_secret": null).
        assert_eq!(json["extensions"], serde_json::json!({}));

        let client_data_b64 = json["response"]["clientDataJSON"]
            .as_str()
            .ok_or("missing clientDataJSON string")?;
        let decoded = URL_SAFE_NO_PAD.decode(client_data_b64)?;
        let client_data: serde_json::Value = serde_json::from_slice(&decoded)?;
        assert_eq!(client_data["origin"], "https://github.com");
        assert_eq!(client_data["type"], "webauthn.get");

        Ok(())
    }

    #[derive(Debug)]
    struct MockHangingToken {
        in_flight_tx: Option<async_channel::Sender<()>>,
        closed: Arc<AtomicBool>,
        dropped: Arc<AtomicBool>,
        command_count: usize,
    }

    impl Drop for MockHangingToken {
        fn drop(&mut self) {
            self.dropped.store(true, Ordering::SeqCst);
        }
    }

    fn build_mock_get_info_cbor() -> Result<Vec<u8>, Box<dyn std::error::Error>> {
        let mut opts = BTreeMap::new();
        opts.insert(
            serde_cbor_2::Value::Text("uv".into()),
            serde_cbor_2::Value::Bool(true),
        );
        let mut map = BTreeMap::new();
        map.insert(
            serde_cbor_2::Value::Integer(0x01),
            serde_cbor_2::Value::Array(vec![serde_cbor_2::Value::Text("FIDO_2_0".into())]),
        );
        map.insert(
            serde_cbor_2::Value::Integer(0x03),
            serde_cbor_2::Value::Bytes(vec![0u8; 16]),
        );
        map.insert(
            serde_cbor_2::Value::Integer(0x04),
            serde_cbor_2::Value::Map(opts),
        );
        Ok(serde_cbor_2::to_vec(&serde_cbor_2::Value::Map(map))?)
    }

    #[async_trait]
    impl Token for MockHangingToken {
        type Id = ();

        fn get_transport(&self) -> AuthenticatorTransport {
            AuthenticatorTransport::Hybrid
        }

        async fn transmit_raw<U>(
            &mut self,
            _cbor: &[u8],
            _ui: &U,
        ) -> Result<Vec<u8>, WebauthnCError>
        where
            U: UiCallback,
        {
            self.command_count += 1;
            if self.command_count == 1 {
                // Respond to CtapAuthenticator::new()'s GetInfoRequest.
                return build_mock_get_info_cbor().map_err(|_| WebauthnCError::Cbor);
            }
            if let Some(tx) = self.in_flight_tx.take() {
                let _ = tx.try_send(());
            }
            // Simulate a phone/tunnel that stops responding mid-CTAP2 command.
            std::future::pending::<Result<Vec<u8>, WebauthnCError>>().await
        }

        async fn cancel(&mut self) -> Result<(), WebauthnCError> {
            Ok(())
        }

        async fn init(&mut self) -> Result<(), WebauthnCError> {
            Ok(())
        }

        async fn close(&mut self) -> Result<(), WebauthnCError> {
            self.closed.store(true, Ordering::SeqCst);
            Ok(())
        }
    }

    fn sample_get_request() -> Result<(Url, PasskeyRequest), Box<dyn std::error::Error>> {
        let origin = validate_origin("https://github.com/login")?;
        let req = parse_js_request(
            &origin,
            r#"{
                "op": "get",
                "publicKey": {
                    "challenge": "Y2hhbGxlbmdlLWdpdGh1Yg",
                    "rpId": "github.com",
                    "allowCredentials": []
                }
            }"#,
        )?;
        Ok((origin, req))
    }

    #[test]
    fn ceremony_enforces_end_to_end_timeout_during_connect()
    -> Result<(), Box<dyn std::error::Error>> {
        let (origin, req) = sample_get_request()?;
        let session = start_ceremony_with_runner(
            origin,
            req,
            Duration::from_millis(80),
            |rt, _origin, _req, _ui_cb, deadline, mut cancel_state_rx| {
                rt.block_on(async {
                    tokio::select! {
                        biased;
                        state = wait_cancel_state(&mut cancel_state_rx) => {
                            Err(cancel_state_to_error(state))
                        }
                        _ = tokio::time::sleep_until(deadline) => Err(PasskeyError::Timeout),
                        _ = tokio::time::sleep(Duration::from_secs(5)) => Ok("{}".to_owned()),
                    }
                })
            },
        );
        let outcome = session.result.recv_blocking()?;
        assert!(matches!(outcome, Err(PasskeyError::Timeout)));
        assert!(
            session.wait_worker_exit(Duration::from_secs(1)),
            "worker thread must exit promptly after connect timeout"
        );
        Ok(())
    }

    #[test]
    fn ceremony_enforces_end_to_end_timeout_through_ctap2_transport_and_cleans_up()
    -> Result<(), Box<dyn std::error::Error>> {
        let (origin, req) = sample_get_request()?;
        let (in_flight_tx, in_flight_rx) = async_channel::bounded::<()>(1);
        let closed = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let closed_worker = Arc::clone(&closed);
        let dropped_worker = Arc::clone(&dropped);

        let start = std::time::Instant::now();
        let session = start_ceremony_with_runner(
            origin,
            req,
            Duration::from_millis(120),
            move |rt, origin, req, ui_cb, deadline, cancel_state_rx| {
                let token = CancellableToken::new(
                    MockHangingToken {
                        in_flight_tx: Some(in_flight_tx),
                        closed: closed_worker,
                        dropped: dropped_worker,
                        command_count: 0,
                    },
                    deadline,
                    cancel_state_rx,
                );
                let mut auth = rt
                    .block_on(webauthn_authenticator_rs::ctap2::CtapAuthenticator::new(
                        token, ui_cb,
                    ))
                    .ok_or_else(|| PasskeyError::Authenticator("mock auth init failed".into()))?;
                let rem = remaining_timeout_ms(deadline)?;
                let _guard = rt.enter();
                execute_ceremony_with_backend_timeout(&mut auth, &origin, req, rem)
            },
        );

        // Wait until the synchronous CTAP2 call is actively blocked in transport transmit_raw.
        in_flight_rx.recv_blocking()?;

        let outcome = session.result.recv_blocking()?;
        assert!(matches!(outcome, Err(PasskeyError::Timeout)));
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "timeout must return promptly without waiting for unresponsive transport"
        );
        assert!(
            session.wait_worker_exit(Duration::from_secs(1)),
            "worker thread must exit after transport timeout"
        );
        assert!(
            closed.load(Ordering::SeqCst),
            "inner transport close() must run on timeout"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "inner transport and authenticator must be dropped on timeout"
        );
        assert!(session.events.is_closed());
        assert!(session.result.recv_blocking().is_err());
        Ok(())
    }

    #[test]
    fn ceremony_cancels_promptly_during_connect_and_ctap2_transport_with_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        // 1. Cancel during connect phase
        let (origin, req) = sample_get_request()?;
        let mut session = start_ceremony_with_runner(
            origin,
            req,
            Duration::from_secs(10),
            |rt, _origin, _req, _ui_cb, deadline, mut cancel_state_rx| {
                rt.block_on(async {
                    tokio::select! {
                        biased;
                        state = wait_cancel_state(&mut cancel_state_rx) => {
                            Err(cancel_state_to_error(state))
                        }
                        _ = tokio::time::sleep_until(deadline) => Err(PasskeyError::Timeout),
                        _ = tokio::time::sleep(Duration::from_secs(10)) => Ok("{}".to_owned()),
                    }
                })
            },
        );
        let start = std::time::Instant::now();
        session.cancel();
        let outcome = session.result.recv_blocking()?;
        assert!(matches!(outcome, Err(PasskeyError::Cancelled)));
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(
            session.wait_worker_exit(Duration::from_secs(1)),
            "worker thread must exit promptly after connect cancel"
        );

        // 2. Cancel while synchronous CTAP2 call is blocked inside transport transmit_raw
        let (origin2, req2) = sample_get_request()?;
        let (in_flight_tx, in_flight_rx) = async_channel::bounded::<()>(1);
        let closed = Arc::new(AtomicBool::new(false));
        let dropped = Arc::new(AtomicBool::new(false));
        let closed_worker = Arc::clone(&closed);
        let dropped_worker = Arc::clone(&dropped);

        let mut session2 = start_ceremony_with_runner(
            origin2,
            req2,
            Duration::from_secs(10),
            move |rt, origin, req, ui_cb, deadline, cancel_state_rx| {
                let token = CancellableToken::new(
                    MockHangingToken {
                        in_flight_tx: Some(in_flight_tx),
                        closed: closed_worker,
                        dropped: dropped_worker,
                        command_count: 0,
                    },
                    deadline,
                    cancel_state_rx,
                );
                let mut auth = rt
                    .block_on(webauthn_authenticator_rs::ctap2::CtapAuthenticator::new(
                        token, ui_cb,
                    ))
                    .ok_or_else(|| PasskeyError::Authenticator("mock auth init failed".into()))?;
                let rem = remaining_timeout_ms(deadline)?;
                let _guard = rt.enter();
                execute_ceremony_with_backend_timeout(&mut auth, &origin, req, rem)
            },
        );

        in_flight_rx.recv_blocking()?;
        let start2 = std::time::Instant::now();
        session2.cancel();
        let outcome2 = session2.result.recv_blocking()?;
        assert!(matches!(outcome2, Err(PasskeyError::Cancelled)));
        assert!(
            start2.elapsed() < Duration::from_secs(1),
            "cancel during CTAP2 must abort transport promptly"
        );
        assert!(
            session2.wait_worker_exit(Duration::from_secs(1)),
            "worker thread must exit promptly after CTAP2 cancel"
        );
        assert!(
            closed.load(Ordering::SeqCst),
            "inner transport close() must run on cancellation"
        );
        assert!(
            dropped.load(Ordering::SeqCst),
            "inner transport and authenticator must be dropped on cancellation"
        );
        assert!(session2.events.is_closed());
        assert!(session2.result.recv_blocking().is_err());
        Ok(())
    }
}
