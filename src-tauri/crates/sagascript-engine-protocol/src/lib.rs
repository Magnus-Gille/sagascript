//! Wire types for the `sagascript-engine-host` protocol, version 1.
//!
//! The contract is `docs/engine-host-protocol.md` (prose) and the golden
//! transcripts in `src-tauri/engine-host/test-vectors/protocol/` (the source of
//! truth, checked by the `golden` test tooling). Messages are single JSON objects on one
//! `\n`-terminated line. Unknown fields are ignored everywhere and unknown
//! error codes decode to [`ErrorCode::Unknown`]; fields the spec does not mark
//! optional are required.

// This crate is at zero for every clippy policy lint (#356), so it denies
// them outright instead of tracking a count in clippy-policy-baseline.json.
// Tests may still unwrap, expect, panic and print (src-tauri/clippy.toml).
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::await_holding_lock,
    clippy::too_many_lines,
    clippy::cognitive_complexity,
    clippy::dbg_macro,
    clippy::print_stdout,
    clippy::print_stderr
)]

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

/// Protocol version implemented by this crate.
pub const PROTOCOL_VERSION: u32 = 1;
/// Maximum size of one line, in bytes.
pub const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

// ---------------------------------------------------------------- requests

/// Identity the client announces in `hello`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    pub name: String,
    pub version: String,
    pub git_sha: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Priority {
    Interactive,
    Batch,
}

pub const MAX_BOOST_TERMS: usize = 500;
pub const MAX_BOOST_TERM_CHARS: usize = 64;
pub const MAX_BOOST_WEIGHT: f32 = 20.0;

fn is_zero_weight(weight: &f32) -> bool {
    *weight == 0.0
}

/// A request body; the `op` tag and its parameters, without `v` and `id`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum RequestOp {
    Hello {
        client: ClientInfo,
    },
    Load {
        model_dir: String,
        model_id: String,
        compute_units: String,
    },
    TranscribeWindow {
        pcm_path: String,
        offset_samples: u64,
        num_samples: u64,
        sample_rate: u32,
        format: String,
        priority: Priority,
        /// Optional context-biasing dictionary (at most `MAX_BOOST_TERMS` terms of at most
        /// `MAX_BOOST_TERM_CHARS` characters). Absent or empty: decoding is unchanged.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        boost_terms: Vec<String>,
        /// Logit bonus for dictionary-continuing tokens (`0..=MAX_BOOST_WEIGHT`).
        #[serde(default, skip_serializing_if = "is_zero_weight")]
        boost_weight: f32,
    },
    Cancel {
        target: u64,
    },
    Status,
    Ping,
    Unload,
    Shutdown,
    /// One canary prediction on the loaded model, so a Neural Engine recompile after the OS
    /// evicted the program happens now instead of in the next window (#397). Never queued with
    /// windows and never counted toward `max_in_flight`.
    Warm,
}

impl RequestOp {
    pub fn name(&self) -> &'static str {
        match self {
            RequestOp::Hello { .. } => "hello",
            RequestOp::Load { .. } => "load",
            RequestOp::TranscribeWindow { .. } => "transcribe_window",
            RequestOp::Cancel { .. } => "cancel",
            RequestOp::Status => "status",
            RequestOp::Ping => "ping",
            RequestOp::Unload => "unload",
            RequestOp::Shutdown => "shutdown",
            RequestOp::Warm => "warm",
        }
    }
}

#[derive(Serialize)]
struct RequestEnvelope<'a> {
    v: u32,
    id: u64,
    #[serde(flatten)]
    op: &'a RequestOp,
}

/// Encode a request as one line including the trailing `\n`.
pub fn encode_request(id: u64, op: &RequestOp) -> String {
    #[expect(
        clippy::expect_used,
        reason = "the envelope holds only strings, integers, f32, enums and Vec<String>; \
                  serde_json cannot fail on those (no non-string map keys, no fallible Serialize)"
    )]
    let mut line = serde_json::to_string(&RequestEnvelope {
        v: PROTOCOL_VERSION,
        id,
        op,
    })
    .expect("request serialization is infallible");
    line.push('\n');
    line
}

/// Result of decoding a request line on the host side.
#[derive(Debug, Clone, PartialEq)]
pub enum ParsedRequest {
    Ok {
        id: u64,
        op: RequestOp,
    },
    /// Valid envelope but the `op` is not known (answer `unsupported`).
    UnknownOp {
        id: u64,
        op: String,
    },
    /// Envelope is valid but parameters are wrong (answer `bad_request`).
    BadParams {
        id: u64,
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct DecodeError(pub String);

/// Decode a request line. Fails only when no usable `id` can be found
/// (answer `protocol`, id 0).
/// Presence, type and bounds of `boost_terms` / `boost_weight` (checked even when the other field is
/// absent or empty), with fixed value-free error texts. Mirrored by the Core ML host.
pub fn validate_boost_fields(obj: &serde_json::Map<String, Value>) -> Result<(), &'static str> {
    if let Some(terms) = obj.get("boost_terms") {
        let ok = terms.as_array().is_some_and(|a| {
            a.len() <= MAX_BOOST_TERMS
                && a.iter().all(|t| {
                    t.as_str()
                        .is_some_and(|t| t.chars().count() <= MAX_BOOST_TERM_CHARS)
                })
        });
        if !ok {
            return Err(
                "boost_terms must be an array of at most 500 strings of at most 64 characters",
            );
        }
    }
    if let Some(weight) = obj.get("boost_weight") {
        let ok = weight
            .as_f64()
            .is_some_and(|w| w.is_finite() && (0.0..=f64::from(MAX_BOOST_WEIGHT)).contains(&w));
        if !ok {
            return Err("boost_weight must be a number within 0...20");
        }
    }
    Ok(())
}

pub fn decode_request(line: &str) -> Result<ParsedRequest, DecodeError> {
    let value: Value =
        serde_json::from_str(line.trim()).map_err(|e| DecodeError(format!("invalid JSON: {e}")))?;
    let obj = value
        .as_object()
        .ok_or_else(|| DecodeError("request is not a JSON object".into()))?;
    let id = obj
        .get("id")
        .and_then(Value::as_u64)
        .filter(|id| *id >= 1)
        .ok_or_else(|| DecodeError("missing or invalid id".into()))?;
    let op_name = obj
        .get("op")
        .and_then(Value::as_str)
        .ok_or_else(|| DecodeError("missing op".into()))?
        .to_string();
    const KNOWN: [&str; 9] = [
        "hello",
        "load",
        "transcribe_window",
        "cancel",
        "status",
        "ping",
        "unload",
        "shutdown",
        "warm",
    ];
    if !KNOWN.contains(&op_name.as_str()) {
        return Ok(ParsedRequest::UnknownOp { id, op: op_name });
    }
    if op_name == "transcribe_window" {
        // Dictionary terms are personal data: reject malformed fields with fixed texts before typed
        // deserialization, whose errors would echo the offending value.
        if let Err(message) = validate_boost_fields(obj) {
            return Ok(ParsedRequest::BadParams {
                id,
                message: message.into(),
            });
        }
    }
    match serde_json::from_value::<RequestOp>(value) {
        Ok(op) => Ok(ParsedRequest::Ok { id, op }),
        Err(e) => Ok(ParsedRequest::BadParams {
            id,
            message: e.to_string(),
        }),
    }
}

// --------------------------------------------------------- errors / results

/// Error codes; unknown codes from newer hosts are preserved.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    Protocol,
    BadRequest,
    Unsupported,
    NotLoaded,
    ModelMissing,
    ModelLoadFailed,
    /// Reserved: no host sends it (hosts queue beyond `max_in_flight`).
    /// Clients retry it a few times.
    Busy,
    Cancelled,
    Engine,
    Internal,
    Unknown(String),
}

impl ErrorCode {
    pub fn as_str(&self) -> &str {
        match self {
            ErrorCode::Protocol => "protocol",
            ErrorCode::BadRequest => "bad_request",
            ErrorCode::Unsupported => "unsupported",
            ErrorCode::NotLoaded => "not_loaded",
            ErrorCode::ModelMissing => "model_missing",
            ErrorCode::ModelLoadFailed => "model_load_failed",
            ErrorCode::Busy => "busy",
            ErrorCode::Cancelled => "cancelled",
            ErrorCode::Engine => "engine",
            ErrorCode::Internal => "internal",
            ErrorCode::Unknown(s) => s,
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "protocol" => ErrorCode::Protocol,
            "bad_request" => ErrorCode::BadRequest,
            "unsupported" => ErrorCode::Unsupported,
            "not_loaded" => ErrorCode::NotLoaded,
            "model_missing" => ErrorCode::ModelMissing,
            "model_load_failed" => ErrorCode::ModelLoadFailed,
            "busy" => ErrorCode::Busy,
            "cancelled" => ErrorCode::Cancelled,
            "engine" => ErrorCode::Engine,
            "internal" => ErrorCode::Internal,
            other => ErrorCode::Unknown(other.to_string()),
        }
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        Ok(ErrorCode::parse(&s))
    }
}

// Strictness (#367): a response field is required unless docs/engine-host-protocol.md marks it
// optional. Only the optional ones carry `#[serde(default)]`, so a host that drops or misspells a
// required field fails to decode instead of silently reading as 0, `false` or "". The golden
// transcripts in `src-tauri/engine-host/test-vectors/protocol/` are checked against these types
// (`vector_tests.rs`), including that every non-optional field is required.

/// The `error` object of a failure response. Every field is required; [`decode_incoming`] turns
/// a malformed one into a `protocol` failure of the request it answers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorBody {
    pub code: ErrorCode,
    pub message: String,
    /// The client retries `busy` only when this is true.
    pub retryable: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HostInfo {
    pub name: String,
    pub version: String,
    /// Required by the client, but decoded leniently: `None` makes the handshake fail with an
    /// explicit build-identity error rather than a generic decode error.
    #[serde(default)]
    pub git_sha: Option<String>,
    /// Whether the host was built from a dirty tree. Every host must send it (the golden
    /// transcripts require it); the client decodes it leniently so that older hosts handshake.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub build_dirty: Option<bool>,
    pub engine: String,
    pub engine_version: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Capabilities {
    pub sample_rate: u32,
    pub max_window_s: f64,
    pub preferred_window_s: f64,
    pub preferred_overlap_s: f64,
    pub max_in_flight: u32,
    pub token_timestamps: bool,
    pub languages: Vec<String>,
    pub compute_units: Vec<String>,
    /// Core ML only; absent on other hosts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_macos: Option<String>,
    /// The host honours `boost_terms` / `boost_weight` on `transcribe_window`. Absent (an older
    /// host) means it ignores them and decodes unboosted.
    #[serde(default)]
    pub context_biasing: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HelloResult {
    pub protocol: u32,
    pub host: HostInfo,
    pub capabilities: Capabilities,
}

/// Accept a non-negative integer, or a finite non-negative float (rounded).
/// Hosts written in languages whose JSON encoders emit doubles for millisecond
/// counters (e.g. Swift `Double`) must not break the client over `95520.4`.
fn lenient_u64<'de, D>(deserializer: D) -> Result<u64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Number::deserialize(deserializer)?;
    if let Some(n) = value.as_u64() {
        return Ok(n);
    }
    match value.as_f64() {
        Some(f) if f.is_finite() && f >= 0.0 && f <= u64::MAX as f64 => Ok(f.round() as u64),
        _ => Err(serde::de::Error::custom(format!(
            "expected a non-negative number, got {value}"
        ))),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoadResult {
    pub model_id: String,
    #[serde(deserialize_with = "lenient_u64")]
    pub load_ms: u64,
    pub compiled: bool,
    /// The model's fixed input length and the effective window (see `effective_capabilities` in
    /// the client); a missing value must not read as 0.
    pub window_s: f64,
    pub frame_s: f64,
    pub vocab_size: u32,
    /// A real token id: 0 is a valid id, so a missing value must not read as 0.
    pub blank_id: u32,
    /// The compute backend the host actually loaded the model on (`"cpu"`, `"npu"`), when it
    /// reports one. Optional: the Core ML host does not, and older hosts never did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend: Option<String>,
    /// Why that backend was chosen or fell back, for diagnostics (never parsed by the client).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub backend_reason: Option<String>,
}

/// One SentencePiece token; `start`/`duration` are relative to the window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WireToken {
    pub id: u32,
    pub text: String,
    pub start: f64,
    pub duration: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidence: Option<f32>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WindowTimings {
    #[serde(deserialize_with = "lenient_u64")]
    pub preprocess_ms: u64,
    #[serde(deserialize_with = "lenient_u64")]
    pub encode_ms: u64,
    #[serde(deserialize_with = "lenient_u64")]
    pub decode_ms: u64,
    /// Microseconds spent building the context-biasing trie (0 on a cache hit or when unused).
    /// Optional: only results for a window that carried a dictionary have it, and a host may omit
    /// it when it is 0.
    #[serde(
        default,
        deserialize_with = "lenient_u64",
        skip_serializing_if = "is_zero_u64"
    )]
    pub boost_us: u64,
}

fn is_zero_u64(value: &u64) -> bool {
    *value == 0
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscribeWindowResult {
    pub tokens: Vec<WireToken>,
    pub audio_s: f64,
    pub timings: WindowTimings,
    /// Present only when the request carried a dictionary: whether biasing was in effect. `false`
    /// means the host could not apply it (for example a model without top-K outputs).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_active: Option<bool>,
    /// With `boost_active: false`: `no_usable_terms` (no term could be tokenized) or
    /// `no_top_k_outputs` (the model cannot expose candidates). Absent otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub boost_reason: Option<String>,
}

/// [`lenient_u64`] for an optional field (absent stays `None`).
fn lenient_opt_u64<'de, D>(deserializer: D) -> Result<Option<u64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    lenient_u64(deserializer).map(Some)
}

/// `warm`: whether a canary prediction ran. A skipped canary (`ran: false`) carries `skipped`; one
/// that ran carries `canary_ms` and `probable_recompile`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WarmResult {
    pub ran: bool,
    /// With `ran: false`: `not_loaded`, `busy` (a window is in flight), `recent` (the model ran
    /// moments ago) or `in_progress` (another canary is running).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<String>,
    /// With `ran: true`: wall time of the canary.
    #[serde(
        default,
        deserialize_with = "lenient_opt_u64",
        skip_serializing_if = "Option::is_none"
    )]
    pub canary_ms: Option<u64>,
    /// With `ran: true`: the canary was slow enough that the Neural Engine program was most
    /// likely recompiled (always false on a host without one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probable_recompile: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelResult {
    pub cancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StatusResult {
    pub state: String,
    /// `null` (or absent) while no model is loaded.
    #[serde(default)]
    pub model_id: Option<String>,
    pub in_flight: u32,
    #[serde(deserialize_with = "lenient_u64")]
    pub rss_bytes: u64,
    pub uptime_s: f64,
}

// ---------------------------------------------------------------- incoming

/// A line from the host, classified.
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    /// Terminal response: the flattened result on success, the error on failure.
    Response {
        id: u64,
        result: Result<Value, ErrorBody>,
    },
    Event {
        id: u64,
        name: String,
        fields: Map<String, Value>,
    },
    /// A line for request `id` that is neither an event nor a well-formed response. `error` is
    /// the `protocol` failure to fail that request with (the client also logs the line).
    Malformed { id: u64, error: ErrorBody },
}

impl Incoming {
    pub fn id(&self) -> u64 {
        match self {
            Incoming::Response { id, .. }
            | Incoming::Event { id, .. }
            | Incoming::Malformed { id, .. } => *id,
        }
    }
}

/// Decode one host line. Unknown fields are kept in the raw value and ignored
/// by the typed accessors.
///
/// Only a line without a usable `id` is an error (no request can be failed with it). A line with
/// a usable `id` that is neither an event nor a well-formed response (no boolean `ok`, or a
/// failure without a valid `error` object) is [`Incoming::Malformed`]: a `protocol` failure of
/// that request, so the client fails the request at once instead of waiting for its timeout. A
/// success whose fields do not match the op's result type is rejected later by [`parse_result`].
pub fn decode_incoming(line: &str) -> Result<Incoming, DecodeError> {
    let value: Value =
        serde_json::from_str(line.trim()).map_err(|e| DecodeError(format!("invalid JSON: {e}")))?;
    let Value::Object(mut obj) = value else {
        return Err(DecodeError("line is not a JSON object".into()));
    };
    let id = obj
        .get("id")
        .and_then(Value::as_u64)
        .ok_or_else(|| DecodeError("missing or invalid id".into()))?;
    if let Some(Value::String(name)) = obj.get("event") {
        let name = name.clone();
        obj.remove("id");
        obj.remove("event");
        return Ok(Incoming::Event {
            id,
            name,
            fields: obj,
        });
    }
    let violation = |message: String| Incoming::Malformed {
        id,
        error: ErrorBody {
            code: ErrorCode::Protocol,
            message,
            retryable: false,
        },
    };
    match obj.get("ok").and_then(Value::as_bool) {
        Some(true) => {
            obj.remove("id");
            obj.remove("ok");
            Ok(Incoming::Response {
                id,
                result: Ok(Value::Object(obj)),
            })
        }
        Some(false) => Ok(match obj.remove("error") {
            None => violation("engine host sent a failure response without an error object".into()),
            Some(error) => {
                // The host's own code, when it has a readable one, says what went wrong.
                let code = error
                    .get("code")
                    .and_then(Value::as_str)
                    .map(|code| code.chars().take(64).collect::<String>());
                match serde_json::from_value::<ErrorBody>(error) {
                    Ok(error) => Incoming::Response {
                        id,
                        result: Err(error),
                    },
                    Err(e) => {
                        violation(match code {
                            Some(code) => {
                                format!("engine host sent a malformed error object (code `{code}`): {e}")
                            }
                            None => format!("engine host sent a malformed error object: {e}"),
                        })
                    }
                }
            }
        }),
        None => Ok(violation(
            "engine host sent a line that is neither a response (boolean ok) nor an event".into(),
        )),
    }
}

/// Parse the flattened result of a successful response into a typed struct.
pub fn parse_result<T: DeserializeOwned>(value: Value) -> Result<T, DecodeError> {
    serde_json::from_value(value).map_err(|e| DecodeError(format!("unexpected result shape: {e}")))
}

// -------------------------------------------------------- response encoding

/// Encode a success response (host side / fake host). `result` must be an
/// object (or null for an empty result); it is flattened next to `id`/`ok`.
pub fn encode_ok(id: u64, result: Value) -> String {
    let mut obj = match result {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    obj.insert("id".into(), id.into());
    obj.insert("ok".into(), true.into());
    let mut line = Value::Object(obj).to_string();
    line.push('\n');
    line
}

pub fn encode_err(id: u64, code: ErrorCode, message: &str, retryable: bool) -> String {
    let mut line = serde_json::json!({
        "id": id,
        "ok": false,
        "error": {"code": code, "message": message, "retryable": retryable},
    })
    .to_string();
    line.push('\n');
    line
}

pub fn encode_event(id: u64, name: &str, fields: Value) -> String {
    let mut obj = match fields {
        Value::Object(o) => o,
        _ => Map::new(),
    };
    obj.insert("id".into(), id.into());
    obj.insert("event".into(), name.into());
    let mut line = Value::Object(obj).to_string();
    line.push('\n');
    line
}

#[cfg(any(test, feature = "golden"))]
pub mod golden;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod vector_tests;
