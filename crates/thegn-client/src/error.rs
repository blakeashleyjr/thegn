//! Typed failure outcomes. A session exit is never one of these: it arrives as
//! an `EventFrame::SessionExit` frame.

use thegn_proto::attach_stream::StreamError;
use thegn_proto::control_error::ControlErrorCode;
use thegn_proto::control_wire::WireError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientError {
    /// The endpoint could not be reached or the handshake failed.
    Connect(String),
    /// An established connection was lost. Not a session exit.
    Transport(String),
    /// The HTTP request exceeded its configured deadline.
    RequestTimeout { timeout: std::time::Duration },
    /// A mutating HTTP request exceeded its deadline; the daemon may still
    /// have applied it, so callers should reconcile before retrying.
    OutcomeUnknown { capability: String },
    /// A frame did not decode.
    Decode(WireError),
    /// The daemon speaks another protocol version.
    VersionMismatch {
        server: String,
        server_proto: u32,
        client_proto: u32,
    },
    /// The daemon broke the stream contract (missing `Hello`, a frame out of
    /// order, a sequence gap, a frame for another session).
    Protocol(StreamError),
    /// The daemon refused the attach before greeting (for example, an unknown
    /// session). Carries the daemon's message.
    Refused(String),
    /// A WebSocket message exceeded the frame size limit.
    Oversized(String),
    /// The control API answered with a non-success status.
    Http {
        status: u16,
        code: Option<String>,
        message: String,
    },
    /// A response the client could not interpret.
    InvalidResponse(String),
    /// A caller supplied an invalid per-request option.
    InvalidRequestOption(&'static str),
    /// A request the routing rules refuse (an unknown filter, an unsafe path
    /// parameter). Nothing was sent.
    InvalidRequest(String),
    /// The daemon did not acknowledge a security field of a session open; the
    /// session it opened was killed.
    DaemonSkew(thegn_proto::open_fields::DaemonSkew),
    /// This operation is not available on this platform or stream.
    Unsupported(&'static str),
    /// The stream already ended.
    Closed,
    /// A credential that cannot safely be put in a request header (it holds
    /// a control character, a space, or a byte outside visible ASCII).
    /// Refused before anything is sent: a CR/LF would let it forge headers.
    InvalidCredential(&'static str),
    /// Input or a resize was attempted on a read-only (observer) attach. The
    /// daemon would refuse it, so nothing is queued.
    ReadOnly,
}

impl ClientError {
    /// The typed control-plane error code of a [`Self::Http`] failure. A code
    /// this client does not know is [`ControlErrorCode::Unknown`] (never an
    /// error: a newer daemon may add codes); an answer without a code, or any
    /// other kind of failure, is `None`.
    pub fn control_code(&self) -> Option<ControlErrorCode> {
        let Self::Http {
            code: Some(code), ..
        } = self
        else {
            return None;
        };
        Some(
            serde_json::from_value(serde_json::Value::String(code.clone()))
                .unwrap_or(ControlErrorCode::Unknown),
        )
    }

    /// Whether a reconnect can help. Contract violations, version skew,
    /// decode failures and refusals are fatal: the same daemon would repeat
    /// them.
    pub fn reconnects(&self) -> bool {
        match self {
            Self::Connect(_) | Self::Transport(_) => true,
            Self::Protocol(e) => e.reconnects(),
            _ => false,
        }
    }
}

impl From<StreamError> for ClientError {
    fn from(e: StreamError) -> Self {
        match e {
            StreamError::Decode(w) => Self::Decode(w),
            StreamError::TransportClosed { reason } => Self::Transport(reason),
            StreamError::VersionMismatch {
                server,
                server_proto,
                client_proto,
            } => Self::VersionMismatch {
                server,
                server_proto,
                client_proto,
            },
            other => Self::Protocol(other),
        }
    }
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connect(m) => write!(f, "cannot connect to the thegn daemon: {m}"),
            Self::Transport(m) => write!(f, "connection to the thegn daemon lost: {m}"),
            Self::RequestTimeout { timeout } => {
                write!(f, "control API request timed out after {timeout:?}")
            }
            Self::OutcomeUnknown { capability } => write!(
                f,
                "outcome unknown for {capability}: the request may still be running"
            ),
            Self::Decode(e) => write!(f, "undecodable control frame: {e}"),
            Self::VersionMismatch {
                server,
                server_proto,
                client_proto,
            } => write!(
                f,
                "daemon {server:?} speaks control protocol {server_proto}, this client speaks \
                 {client_proto}; restart the daemon or upgrade the client"
            ),
            Self::Protocol(e) => write!(f, "control protocol violation: {e}"),
            Self::Refused(m) => write!(f, "daemon refused: {m}"),
            Self::Oversized(m) => write!(f, "control message too large: {m}"),
            Self::Http {
                status,
                code,
                message,
            } => match code {
                Some(code) => write!(f, "control API error {status} ({code}): {message}"),
                None => write!(f, "control API error {status}: {message}"),
            },
            Self::InvalidResponse(m) => write!(f, "invalid control API response: {m}"),
            Self::InvalidRequestOption(why) => write!(f, "invalid request option: {why}"),
            Self::InvalidRequest(why) => write!(f, "invalid request: {why}"),
            Self::DaemonSkew(skew) => write!(f, "{skew}"),
            Self::Unsupported(what) => write!(f, "not supported: {what}"),
            Self::Closed => write!(f, "the control stream has ended"),
            Self::InvalidCredential(why) => write!(f, "refusing to send the credential: {why}"),
            Self::ReadOnly => write!(
                f,
                "this attach is read-only (observer): input and resize are not sent"
            ),
        }
    }
}

impl std::error::Error for ClientError {}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(code: Option<&str>) -> ClientError {
        ClientError::Http {
            status: 409,
            code: code.map(str::to_owned),
            message: "m".into(),
        }
    }

    #[test]
    fn every_published_code_maps_back_to_its_typed_value() {
        for code in ControlErrorCode::ALL {
            assert_eq!(http(Some(code.as_str())).control_code(), Some(*code));
        }
    }

    #[test]
    fn an_unknown_or_missing_code_is_never_an_error() {
        assert_eq!(
            http(Some("a_code_from_the_future")).control_code(),
            Some(ControlErrorCode::Unknown)
        );
        assert_eq!(http(None).control_code(), None);
        assert_eq!(ClientError::Closed.control_code(), None);
    }
}
