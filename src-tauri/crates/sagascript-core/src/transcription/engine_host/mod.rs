//! Client for the persistent `sagascript-engine-host` sidecar
//! (`docs/engine-host-protocol.md`).
//!
//! Threading model: the API is **blocking** and thread-based, like
//! `pianissimo_backend` and the Whisper backends (callers run it inside
//! `spawn_blocking` / a worker thread). Per host process there is one stdout
//! reader thread (routes responses to waiters by request id), one stderr
//! drain thread and one stdin writer thread (bounded writes); per client
//! there is one small supervisor thread for idle unload/shutdown, and each
//! timed-out window gets a short-lived watcher thread that waits for the
//! host's late answer (or kills a wedged host). No async runtime is required,
//! which keeps the CLI's lean build and test doubles simple.
//!
//! Layers:
//! - [`process`]: spawn, JSON-Lines transport, id routing, crash detection.
//! - [`client`]: handshake, lifecycle, restart budget, window scheduling.
//! - [`pipeline`]: long-audio windowing, in-order merge, progress, cancel.

pub mod client;
pub mod pipeline;
pub mod process;

pub use client::{
    BoostReport, BoostSpec, ClientIdentity, EngineHostClient, EngineHostConfig, HostSnapshot,
    LoadEvent, LoadObserver, LoadSpec, Timeouts, WarmWork, WindowOutput,
    DEFAULT_GLOSSARY_BOOST_WEIGHT,
};
pub use pipeline::{
    CancelToken, JobOptions, Sink, SinkError, StreamError, Transcription, WindowTiming,
};
pub use process::CrashInfo;
pub use sagascript_engine_protocol as protocol;
pub use sagascript_engine_protocol::{Capabilities, ErrorCode, Priority, WarmResult};

use std::time::Duration;

/// Everything that can go wrong talking to the engine host.
#[derive(Debug, thiserror::Error)]
pub enum EngineHostError {
    #[error("failed to start engine host {path}: {source}")]
    Spawn {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("engine host handshake failed: {0}")]
    Handshake(String),
    #[error("engine host protocol violation: {0}")]
    Protocol(String),
    #[error("engine host error [{}]: {message}", code.as_str())]
    Remote {
        code: ErrorCode,
        message: String,
        retryable: bool,
    },
    #[error("engine host did not answer `{op}` within {after:?}")]
    Timeout { op: &'static str, after: Duration },
    #[error("engine host exited unexpectedly ({status}); stderr tail:\n{stderr_tail}")]
    Crashed { status: String, stderr_tail: String },
    /// The restart budget is spent; requests fail fast until the cooldown
    /// in the message has passed (or `EngineHostClient::reset`).
    #[error("engine host is marked failed after repeated crashes: {0}")]
    Failed(String),
    #[error("engine host is not running")]
    NotRunning,
    #[error("transcription cancelled")]
    Cancelled,
    #[error("engine host I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid request: {0}")]
    InvalidInput(String),
}

impl EngineHostError {
    pub fn is_crash(&self) -> bool {
        matches!(self, EngineHostError::Crashed { .. })
    }

    /// A `transcribe_window` request was not answered in time. For an
    /// interactive window the client has already killed the host (see
    /// `WindowTicket::wait`), so a job may resubmit the window like a crashed one.
    pub fn is_window_timeout(&self) -> bool {
        matches!(
            self,
            EngineHostError::Timeout {
                op: "transcribe_window",
                ..
            }
        )
    }

    pub fn is_cancelled(&self) -> bool {
        matches!(self, EngineHostError::Cancelled)
            || matches!(
                self,
                EngineHostError::Remote {
                    code: ErrorCode::Cancelled,
                    ..
                }
            )
    }
}

pub type Result<T> = std::result::Result<T, EngineHostError>;
