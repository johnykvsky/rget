use std::time::Duration;

/// Everything that can end (or interrupt) a download attempt.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The server answered with a status that retrying will not fix (404, 403, ...).
    #[error("HTTP {0}")]
    Http(u16),
    /// Temporary server-side failure (5xx, 429, 408).
    #[error("server error: HTTP {status}")]
    Server {
        status: u16,
        retry_after: Option<Duration>,
    },
    /// Connection problems: refused, reset, TLS, DNS, timeouts while connecting.
    #[error("network error: {0}")]
    Network(String),
    /// No bytes received for too long.
    #[error("connection stalled (no data for {}s)", .0.as_secs())]
    Stalled(Duration),
    /// The server sent something we cannot use as-is (bad Content-Range, short body, ...).
    #[error("bad response: {0}")]
    BadResponse(String),
    /// Local disk problem: full disk, permissions, ...
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid request: {0}")]
    Invalid(String),
    #[error("checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    /// Stopped on request (pause). Progress is saved and the download can be resumed.
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    /// Should the engine try again after this error?
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Error::Server { .. } | Error::Network(_) | Error::Stalled(_) | Error::BadResponse(_)
        )
    }

    pub(crate) fn retry_after(&self) -> Option<Duration> {
        match self {
            Error::Server { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    pub(crate) fn from_reqwest(e: reqwest::Error) -> Self {
        if e.is_builder() {
            return Error::Invalid(e.to_string());
        }
        // The useful part is deep in the source chain; the outer layers only repeat the
        // URL ("error sending request for url (...)") or name an internal step ("client error").
        let mut parts = vec![e.to_string()];
        let mut src = std::error::Error::source(&e);
        while let Some(s) = src {
            parts.push(s.to_string());
            src = s.source();
        }
        let wrapper = |p: &String| {
            p.starts_with("error sending request")
                || p.starts_with("client error (")
                || p.starts_with("error decoding response body")
                || p.starts_with("request or response body error")
        };
        let useful: Vec<String> = parts.iter().filter(|p| !wrapper(p)).cloned().collect();
        let msg = if useful.is_empty() {
            parts.join(": ")
        } else {
            useful.join(": ")
        };
        Error::Network(msg)
    }
}
