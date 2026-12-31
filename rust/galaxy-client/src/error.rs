//! Client error types. The FFI layer maps these variants onto the C ABI
//! negative error codes.

use galaxy_proto::ErrorCode;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("not connected")]
    NotConnected,
    #[error("connection closed")]
    Closed,
    #[error("request timed out")]
    Timeout,
    #[error("certificate fingerprint mismatch")]
    PinMismatch,
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("server rejected request: {code}: {message}")]
    Server { code: ErrorCode, message: String },
    #[error("relay rejected: {0}")]
    RelayRejected(String),
    #[error("relay target unavailable: {0}")]
    RelayUnavailable(String),
    #[error("payload too large: {0}")]
    PayloadTooLarge(String),
    #[error("relay request id not found or already expired")]
    RelayNotFound,
    #[error("compression error: {0}")]
    Compression(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl ClientError {
    /// Stable-ish name of the error class, useful for logs.
    pub fn kind(&self) -> &'static str {
        match self {
            ClientError::InvalidArgument(_) => "invalid_argument",
            ClientError::NotConnected => "not_connected",
            ClientError::Closed => "closed",
            ClientError::Timeout => "timeout",
            ClientError::PinMismatch => "pin_mismatch",
            ClientError::Protocol(_) => "protocol",
            ClientError::Transport(_) => "transport",
            ClientError::Server { .. } => "server",
            ClientError::RelayRejected(_) => "relay_rejected",
            ClientError::RelayUnavailable(_) => "relay_unavailable",
            ClientError::PayloadTooLarge(_) => "payload_too_large",
            ClientError::RelayNotFound => "relay_not_found",
            ClientError::Compression(_) => "compression",
            ClientError::Internal(_) => "internal",
        }
    }
}
