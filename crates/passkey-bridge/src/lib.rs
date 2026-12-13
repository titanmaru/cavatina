//! Native Rust WebAuthn and caBLEv2 (hybrid passkey) bridge for Cavatina.

pub mod cable;
pub mod protocol;

pub use cable::{PasskeySession, PasskeyUiEvent, QrMatrix, start_cable_ceremony};
pub use protocol::{PasskeyError, PasskeyRequest, parse_js_request, validate_origin};
