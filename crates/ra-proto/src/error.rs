use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Protocol and wire serialization error variants.
#[derive(Debug, Error)]
pub enum ProtoError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("frame too large: {size} bytes (max {max})")]
    FrameTooLarge { size: usize, max: usize },
    #[error("unknown frame type byte: 0x{0:02x}")]
    UnknownFrameType(u8),
    #[error("wire serialization error: {0}")]
    Codec(#[from] postcard::Error),
    #[error("unexpected EOF while reading frame")]
    UnexpectedEof,
}

/// Machine-readable wire error codes returned by `remote-agentsd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WireErrorCode {
    InvalidRequest,
    NotFound,
    Unauthorized,
    WorkspaceMissing,
    WorkspaceBoundaryViolation,
    AgentUnavailable,
    AgentExited,
    AuthRequired,
    ProtocolMismatch,
    Conflict,
    Internal,
}

impl WireErrorCode {
    /// Map typed wire errors to deterministic CLI process exit codes (Section 21).
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            Self::InvalidRequest => 2,
            Self::Unauthorized => 10,
            Self::AuthRequired => 12,
            Self::WorkspaceMissing | Self::WorkspaceBoundaryViolation => 13,
            Self::AgentUnavailable | Self::ProtocolMismatch => 14,
            Self::NotFound | Self::AgentExited | Self::Conflict => 15,
            Self::Internal => 1,
        }
    }
}

/// Structured error returned across daemon RPC responses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WireError {
    pub code: WireErrorCode,
    pub message: String,
    pub detail: Option<String>,
}

impl WireError {
    /// Construct a new wire error with a code and human-readable message.
    #[must_use]
    pub fn new(code: WireErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            detail: None,
        }
    }

    /// Attach additional diagnostic detail to the error.
    #[must_use]
    pub fn with_detail(mut self, detail: impl Into<String>) -> Self {
        self.detail = Some(detail.into());
        self
    }
}

impl std::fmt::Display for WireError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.message)?;
        if let Some(detail) = &self.detail {
            write!(f, " ({detail})")?;
        }
        Ok(())
    }
}

impl std::error::Error for WireError {}
