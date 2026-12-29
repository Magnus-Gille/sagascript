//! Pianissimo (KlangAI's Swedish ASR) on the persistent Core ML engine host.
//!
//! [`PianissimoBackend`] keeps its historical public API but is now a thin
//! adapter over a process-global [`EngineHostClient`]: one `sagascript-engine-host`
//! child per app (or CLI) process that keeps the model loaded between
//! utterances (see `docs/engine-host-protocol.md`). Long-audio windowing,
//! merging, progress and cancellation live in the `engine_host` module.
//!
//! Platform gate: Pianissimo needs macOS 14+ on Apple Silicon (Core ML host), or
//! Windows on ARM with the bundled ONNX Runtime host
//! ([`runtime_supported_on_this_os`]); everything else keeps using Whisper.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::audio::decoder::{
    decode_audio_file_streaming, StreamInfo, MAX_STREAMING_DECODE_SAMPLES,
};
use crate::error::DictationError;
use crate::models::{PianissimoModel, PIANISSIMO_UNSUPPORTED_MESSAGE};
use crate::path_scrub::scrub_paths;
use crate::settings::{EnginePrewarm, Settings};
use crate::sync::lock_or_recover;
use crate::transcription::dev_overrides::env_override;
use crate::transcription::engine_host::{
    CancelToken, Capabilities, ClientIdentity, EngineHostClient, EngineHostConfig, EngineHostError,
    ErrorCode, LoadEvent, LoadObserver, LoadSpec, Sink, SinkError, StreamError, Transcription,
    WarmResult, WindowTiming,
};
use crate::transcription::pianissimo_model;

/// Environment override (development builds only): path of the `sagascript-engine-host` binary.
pub const ENGINE_HOST_ENV: &str = "SAGASCRIPT_ENGINE_HOST";
/// Environment override: Core ML compute units (`ane`, `gpu`, `cpu`, `all`).
pub(crate) const COMPUTE_UNITS_ENV: &str = "SAGASCRIPT_ENGINE_COMPUTE_UNITS";
/// Neural Engine on macOS (Core ML host); the ONNX Runtime host on Windows is CPU-only.
const DEFAULT_COMPUTE_UNITS_MACOS: &str = "ane";
const DEFAULT_COMPUTE_UNITS_WINDOWS: &str = "cpu";

/// Bundle-relative location of the macOS host, below `Contents/`.
const BUNDLED_HOST: &str = "Resources/EngineHost/sagascript-engine-host";

/// Windows host and its ONNX Runtime library, in `engine-host\` beside the app executable.
const WINDOWS_HOST_DIR: &str = "engine-host";
const WINDOWS_HOST_EXE: &str = "sagascript-engine-host-ort.exe";
const WINDOWS_ORT_DLL: &str = "onnxruntime.dll";
const WINDOWS_ORT_PROVIDERS_DLL: &str = "onnxruntime_providers_shared.dll";

#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct PianissimoWord {
    pub word: String,
    pub start: f64,
    pub end: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PianissimoResult {
    pub text: String,
    pub words: Vec<PianissimoWord>,
    /// Per-window host stage timings (preprocess/encode/decode ms and round trip).
    pub window_timings: Vec<WindowTiming>,
}

/// What [`PianissimoBackend::warm_up`] found and did.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WarmInfo {
    /// The model was already loaded (no spawn, no load).
    pub was_warm: bool,
    /// Wall time spent making the engine ready (about zero when warm).
    pub load_seconds: f64,
}

/// Where a warm-up spent its time, phase by phase. `None` means the phase did
/// not run for this warm-up (a cached client is not verified again, a running
/// host is not started again, a loaded model is not loaded again).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WarmTimings {
    /// Checking the model artifact (`shared_client` when it creates a client).
    pub verify_ms: Option<u64>,
    /// Spawning the engine host and its `hello` handshake.
    pub host_start_ms: Option<u64>,
    /// The `load` the host reported for the model (this warm-up's own load).
    pub load_ms: Option<u64>,
    /// The canary prediction of an already-loaded engine.
    pub canary_ms: Option<u64>,
}

fn elapsed_ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl std::fmt::Display for WarmTimings {
    /// `verify_ms=12 host_start_ms=- load_ms=830 canary_ms=-` (`-`: did not run).
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phase = |ms: Option<u64>| ms.map_or("-".to_string(), |ms| ms.to_string());
        write!(
            f,
            "verify_ms={} host_start_ms={} load_ms={} canary_ms={}",
            phase(self.verify_ms),
            phase(self.host_start_ms),
            phase(self.load_ms),
            phase(self.canary_ms),
        )
    }
}

// ---- platform gate --------------------------------------------------------

fn macos_major(version: &str) -> Option<u32> {
    version.trim().split('.').next()?.parse().ok()
}

/// Pure gate: macOS >= 14 on aarch64 and nothing else. `macos_version` is the
/// `sw_vers -productVersion` string (only meaningful on macOS).
pub(crate) fn platform_supported(os: &str, arch: &str, macos_version: Option<&str>) -> bool {
    os == "macos"
        && arch == "aarch64"
        && macos_version
            .and_then(macos_major)
            .is_some_and(|major| major >= 14)
}

/// Full platform gate: the macOS gate, or Windows on ARM once the bundled host
/// exists. Windows x64 and Linux are never supported.
pub(crate) fn platform_gate(
    os: &str,
    arch: &str,
    macos_version: Option<&str>,
    windows_host_present: bool,
) -> bool {
    platform_supported(os, arch, macos_version)
        || (os == "windows" && arch == "aarch64" && windows_host_present)
}

#[cfg(target_os = "macos")]
fn detect_macos_version() -> Option<String> {
    let output = std::process::Command::new("/usr/bin/sw_vers")
        .arg("-productVersion")
        .output()
        .ok()?;
    output
        .status
        .success()
        .then(|| String::from_utf8(output.stdout).ok())
        .flatten()
}

#[cfg(not(target_os = "macos"))]
fn detect_macos_version() -> Option<String> {
    None
}

/// Whether this machine can run Pianissimo: macOS 14+ on Apple Silicon, or Windows
/// on ARM with the bundled ONNX host. False on every other OS or architecture.
pub fn runtime_supported_on_this_os() -> bool {
    static SUPPORTED: OnceLock<bool> = OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        let os = std::env::consts::OS;
        let arch = std::env::consts::ARCH;
        let version = if os == "macos" && arch == "aarch64" {
            detect_macos_version()
        } else {
            None
        };
        let windows_host =
            os == "windows" && resolve_host().is_some_and(|host| windows_runtime_complete(&host));
        platform_gate(os, arch, version.as_deref(), windows_host)
    })
}

// ---- host resolution ------------------------------------------------------

/// `Sagascript.app/Contents/Resources/EngineHost/sagascript-engine-host` next to
/// `current_exe`. The path is canonicalized first so the installed CLI symlink
/// (`/usr/local/bin/sagascript` -> the app bundle executable) finds the bundle.
fn bundled_macos_host(current_exe: &Path) -> Option<PathBuf> {
    let current_exe = current_exe.canonicalize().ok()?;
    let contents = current_exe.parent()?.parent()?;
    let host = contents.join(BUNDLED_HOST);
    host.is_file().then_some(host)
}

/// `<exe dir>\engine-host\sagascript-engine-host-ort.exe` beside the app or CLI
/// executable (no canonicalization: it would add a `\\?\` prefix).
fn bundled_windows_host(current_exe: &Path) -> Option<PathBuf> {
    let host = current_exe
        .parent()?
        .join(WINDOWS_HOST_DIR)
        .join(WINDOWS_HOST_EXE);
    host.is_file().then_some(host)
}

/// The Windows host is only usable with the ONNX Runtime DLLs beside it.
fn windows_runtime_complete(host: &Path) -> bool {
    host.is_file()
        && host.parent().is_some_and(|dir| {
            [WINDOWS_ORT_DLL, WINDOWS_ORT_PROVIDERS_DLL]
                .iter()
                .all(|dll| dir.join(dll).is_file())
        })
}

fn resolve_host_for(
    windows: bool,
    env_value: Option<OsString>,
    current_exe: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = env_value.filter(|value| !value.is_empty()) {
        // Honoured as given even if missing, so the spawn error names the path.
        return Some(PathBuf::from(path));
    }
    current_exe.and_then(|exe| {
        if windows {
            bundled_windows_host(exe)
        } else {
            bundled_macos_host(exe)
        }
    })
}

/// Resolve the engine host: `SAGASCRIPT_ENGINE_HOST` (development builds only,
/// see [`super::dev_overrides`]), then the bundled host (`Resources/EngineHost`
/// in the macOS bundle, `engine-host\` beside the Windows executable), else `None`.
pub fn resolve_host() -> Option<PathBuf> {
    let current_exe = std::env::current_exe().ok();
    resolve_host_for(
        cfg!(windows),
        env_override(ENGINE_HOST_ENV),
        current_exe.as_deref(),
    )
}

// ---- identity and configuration ------------------------------------------

static IDENTITY: OnceLock<ClientIdentity> = OnceLock::new();

/// Register the build identity announced to the engine host. The app and the
/// CLI call this once with their generated build metadata (the same values as
/// the tray menu / `--version`). Later calls are ignored.
pub fn set_client_identity(identity: ClientIdentity) {
    let _ = IDENTITY.set(identity);
}

fn client_identity() -> ClientIdentity {
    IDENTITY.get().cloned().unwrap_or_default()
}

fn default_compute_units(windows: bool) -> &'static str {
    if windows {
        DEFAULT_COMPUTE_UNITS_WINDOWS
    } else {
        DEFAULT_COMPUTE_UNITS_MACOS
    }
}

fn compute_units() -> String {
    std::env::var(COMPUTE_UNITS_ENV)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default_compute_units(cfg!(windows)).to_string())
}

/// Idle policy from settings: unload after N minutes, shut the host down after 2N.
/// 0 disables both.
fn idle_policy(minutes: u32) -> (Option<Duration>, Option<Duration>) {
    if minutes == 0 {
        return (None, None);
    }
    let unload = Duration::from_secs(u64::from(minutes) * 60);
    (Some(unload), Some(unload * 2))
}

/// What drove a model load: a background warm-up or a transcription request.
/// Only request-driven failures should surface as a dictation error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadSource {
    Warm,
    Request,
}

impl LoadSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warm => "warm",
            Self::Request => "request",
        }
    }
}

thread_local! {
    /// Set on the pre-warm thread so loads it drives are tagged [`LoadSource::Warm`].
    static LOAD_SOURCE: std::cell::Cell<LoadSource> = const { std::cell::Cell::new(LoadSource::Request) };
}

type LoadListener = Box<dyn Fn(LoadEvent, LoadSource) + Send + Sync>;

static LOAD_LISTENER: OnceLock<LoadListener> = OnceLock::new();
static LAST_LOAD: Mutex<Option<(LoadEvent, LoadSource)>> = Mutex::new(None);

/// Register the process-wide listener told when the shared engine starts,
/// finishes, fails or cancels loading its model (the app forwards this to the
/// overlay). First registration wins.
pub fn set_load_listener(listener: impl Fn(LoadEvent, LoadSource) + Send + Sync + 'static) {
    let _ = LOAD_LISTENER.set(Box::new(listener));
}

/// Message the webview sees for a failed load. The detailed error (which may
/// contain filesystem paths) stays in the logs.
pub(crate) const GENERIC_LOAD_FAILURE: &str = "Model failed to load";

/// Webview payload for a load event: `{ state, source, loadMs?, message? }`
/// with `state` one of `loading | ready | failed | unknown`.
pub fn load_state_payload(event: Option<&(LoadEvent, LoadSource)>) -> serde_json::Value {
    match event {
        None => serde_json::json!({ "state": "unknown", "source": LoadSource::Request.as_str() }),
        Some((event, source)) => {
            let source = source.as_str();
            match event {
                LoadEvent::Started => serde_json::json!({ "state": "loading", "source": source }),
                LoadEvent::Ready { load_ms } => {
                    serde_json::json!({ "state": "ready", "source": source, "loadMs": load_ms })
                }
                LoadEvent::Failed(_) => {
                    serde_json::json!({ "state": "failed", "source": source, "message": GENERIC_LOAD_FAILURE })
                }
                LoadEvent::Cancelled => serde_json::json!({ "state": "unknown", "source": source }),
            }
        }
    }
}

/// Payload for the most recent load event (cached so a late-created overlay
/// can seed itself). `unknown` before any load.
pub fn current_load_state_payload() -> serde_json::Value {
    let last = LAST_LOAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    load_state_payload(last.as_ref())
}

fn forward_load_event(event: LoadEvent) {
    let source = LOAD_SOURCE.with(std::cell::Cell::get);
    if let LoadEvent::Failed(error) = &event {
        tracing::warn!(source = source.as_str(), %error, "Pianissimo engine load failed");
    }
    *LAST_LOAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some((event.clone(), source));
    if let Some(listener) = LOAD_LISTENER.get() {
        listener(event, source);
    }
}

#[cfg(test)]
fn reset_last_load_for_test() {
    *LAST_LOAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Engine-host configuration of `model` for an explicit host binary (no
/// presence checks).
pub fn config_for_host(
    host: PathBuf,
    settings: &Settings,
    model: PianissimoModel,
) -> EngineHostConfig {
    let mut config = EngineHostConfig::new(
        host,
        LoadSpec {
            model_dir: pianissimo_model::model_dir(model),
            model_id: pianissimo_model::model_id(model),
            compute_units: compute_units(),
        },
    );
    config.identity = client_identity();
    config.load_observer = Some(LoadObserver(std::sync::Arc::new(forward_load_event)));
    let (unload, shutdown) = idle_policy(settings.engine_idle_unload_minutes);
    config.idle_unload = unload;
    config.idle_shutdown = shutdown;
    config
}

/// Why Pianissimo cannot start `model` right now, checked cheaply and in order.
fn precheck(model: PianissimoModel) -> Result<PathBuf, DictationError> {
    if !runtime_supported_on_this_os() {
        return Err(DictationError::TranscriptionFailed(
            PIANISSIMO_UNSUPPORTED_MESSAGE.into(),
        ));
    }
    let host = resolve_host().ok_or_else(|| {
        DictationError::TranscriptionFailed(format!(
            "Pianissimo engine host not found: this build has no bundled engine host and \
             {ENGINE_HOST_ENV} is not set"
        ))
    })?;
    if !pianissimo_model::is_downloaded(model) {
        return Err(model_not_downloaded(model));
    }
    Ok(host)
}

/// The failure of a dictation whose Pianissimo model is not on disk. It carries
/// the engine's `engine_model_missing` code, so the app offers "Download the
/// model again" instead of a bare "transcription failed" (SAGA-572).
fn model_not_downloaded(model: PianissimoModel) -> DictationError {
    DictationError::engine(
        "engine_model_missing",
        false,
        &format!(
            "{} is not downloaded. Download it in Settings, or run 'sagascript download-model {}'.",
            model.display_name(),
            model.id()
        ),
    )
}

/// Engine-host configuration for the current machine and `settings`, after the
/// platform, host and model-presence checks (no model verification, no spawn).
/// The caller loads the settings (`machine::load`): transcription does not read
/// the settings file (#372).
pub fn engine_config(
    settings: &Settings,
    model: PianissimoModel,
) -> Result<EngineHostConfig, DictationError> {
    let host = precheck(model)?;
    Ok(config_for_host(host, settings, model))
}

// ---- process-global client ------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct SharedKey {
    host: PathBuf,
    model_dir: PathBuf,
    model_id: String,
    compute_units: String,
    idle_minutes: u32,
}

struct Shared {
    key: SharedKey,
    client: EngineHostClient,
}

/// The slot of `model`'s client: one engine host per Pianissimo model, so a
/// job on one model never loses its host to a request for the other.
fn shared_slot(model: PianissimoModel) -> &'static Mutex<Option<Shared>> {
    static SHARED: OnceLock<[Mutex<Option<Shared>>; 3]> = OnceLock::new();
    let slots = SHARED.get_or_init(|| [Mutex::new(None), Mutex::new(None), Mutex::new(None)]);
    match model {
        PianissimoModel::Swedish => &slots[0],
        PianissimoModel::Danish => &slots[1],
        PianissimoModel::Norwegian => &slots[2],
    }
}

/// Every client created so far, with its model.
fn shared_clients() -> Vec<(PianissimoModel, EngineHostClient)> {
    PianissimoModel::ALL
        .into_iter()
        .filter_map(|model| {
            let slot = shared_slot(model).lock().ok()?;
            slot.as_ref().map(|shared| (model, shared.client.clone()))
        })
        .collect()
}

/// The [`EngineHostClient`] of `model` in this process (one per model).
/// Created lazily (this does not spawn the host); recreated when the host
/// path, model artifact or the idle setting of
/// `settings` (`engine_idle_unload_minutes`, the only field read) changes between
/// two calls: the next call then verifies the model again, shuts the old client
/// down and creates a new one (see `client_in_slot`). The model artifact is
/// verified once per client, when it is created.
///
/// The caller loads the settings (`machine::load`) when it asks, as this
/// function itself did before (#372).
pub fn shared_client(
    settings: &Settings,
    model: PianissimoModel,
) -> Result<EngineHostClient, DictationError> {
    shared_client_timed(settings, model).map(|(client, _)| client)
}

/// [`shared_client`], also giving how long the model check took (`None` when
/// the slot already held the client and nothing was checked).
pub fn shared_client_timed(
    settings: &Settings,
    model: PianissimoModel,
) -> Result<(EngineHostClient, Option<u64>), DictationError> {
    let host = precheck(model)?;
    let config = config_for_host(host, settings, model);
    let key = shared_key(&config, settings);
    client_in_slot(
        shared_slot(model),
        key,
        || pianissimo_model::verify_downloaded(model),
        |old| {
            if let Some(old) = old {
                old.client.shutdown();
            }
            // Audio a killed app or CLI left in the PCM temp dir (once per process).
            super::engine_host::pipeline::sweep_stale_pcm_dirs_in_background(
                config.temp_dir.clone().unwrap_or_else(std::env::temp_dir),
            );
            EngineHostClient::new(config)
        },
    )
}

/// What identifies the client a `config` and the idle setting would create.
fn shared_key(config: &EngineHostConfig, settings: &Settings) -> SharedKey {
    SharedKey {
        host: config.host_path.clone(),
        model_dir: config.load.model_dir.clone(),
        model_id: config.load.model_id.clone(),
        compute_units: config.load.compute_units.clone(),
        idle_minutes: settings.engine_idle_unload_minutes,
    }
}

/// The decision of [`shared_client`] on its `slot`, apart from where the key
/// and the client come from:
///
/// - the slot holds a client with this `key`: that client, nothing else runs;
/// - otherwise `verify_model` runs first, and when it fails the slot keeps the
///   client it had (the error is the caller's);
/// - then `replace` is given the client being retired (`None` for the first
///   one) and returns the new client, which goes into the slot.
///
/// Also returns how long `verify_model` took, `None` when it did not run.
fn client_in_slot(
    slot: &Mutex<Option<Shared>>,
    key: SharedKey,
    verify_model: impl FnOnce() -> Result<(), DictationError>,
    replace: impl FnOnce(Option<Shared>) -> EngineHostClient,
) -> Result<(EngineHostClient, Option<u64>), DictationError> {
    let mut slot = slot.lock().map_err(|_| {
        DictationError::TranscriptionFailed("Pianissimo client lock was poisoned".into())
    })?;
    if let Some(shared) = slot.as_ref() {
        if shared.key == key {
            return Ok((shared.client.clone(), None));
        }
    }
    let verify_started = Instant::now();
    verify_model()?;
    let verify_ms = elapsed_ms(verify_started);
    let client = replace(slot.take());
    *slot = Some(Shared {
        key,
        client: client.clone(),
    });
    Ok((client, Some(verify_ms)))
}

/// Shut every shared host down (CLI exit, model deletion, app quit). No-op
/// when none was created.
pub fn shutdown_shared_client() {
    for model in PianissimoModel::ALL {
        shutdown_slot(shared_slot(model));
    }
}

/// Recovered as-is (ADR 0005): the slot holds either the previous complete
/// `Shared` or the next one, whichever critical section a panic interrupted.
const SHARED_SLOT_LOCK: &str = "pianissimo.shared_slot";

/// Takes the client out of `slot` and shuts it down; whether there was one.
/// Recovers a poisoned slot: the CLI shuts the host down after a command that
/// panicked, which can be what poisoned it, and the host must not be orphaned.
fn shutdown_slot(slot: &Mutex<Option<Shared>>) -> bool {
    // The guard is gone before the (slow) shutdown.
    let Some(shared) = lock_or_recover(slot, SHARED_SLOT_LOCK).take() else {
        return false;
    };
    shared.client.shutdown();
    true
}

static HOST_IDENTITY: Mutex<Option<(String, Option<String>)>> = Mutex::new(None);

fn remember_host_identity(snapshot: &super::engine_host::HostSnapshot) {
    if let (Some(host), Ok(mut cache)) = (snapshot.host.as_ref(), HOST_IDENTITY.lock()) {
        *cache = Some((host.version.clone(), host.git_sha.clone()));
    }
}

/// Engine-host build identity `(version, git_sha)` from the last successful
/// `hello` in this process. Never starts the host.
pub fn cached_host_identity() -> Option<(String, Option<String>)> {
    for (_, client) in shared_clients() {
        remember_host_identity(&client.snapshot());
    }
    HOST_IDENTITY.lock().ok().and_then(|cache| cache.clone())
}

/// Start the host if needed and complete `hello` only (no model load) so the
/// build identity is known. Blocking; call from a blocking context.
pub fn refresh_host_identity(settings: &Settings) -> Option<(String, Option<String>)> {
    // Reuse the running client (whatever model it serves); otherwise start one
    // for an installed model, as `hello` needs no model.
    let client = shared_clients()
        .into_iter()
        .map(|(_, client)| client)
        .next()
        .or_else(|| {
            PianissimoModel::ALL
                .into_iter()
                .find(|model| pianissimo_model::is_downloaded(*model))
                .and_then(|model| shared_client(settings, model).ok())
        });
    if let Some(client) = client {
        if let Ok(snapshot) = client.connect() {
            remember_host_identity(&snapshot);
        }
    }
    cached_host_identity()
}

/// Whether a shared engine currently has its model loaded (never starts anything).
pub fn engine_is_warm() -> bool {
    shared_clients()
        .iter()
        .any(|(_, client)| client.snapshot().loaded)
}

/// An event that may warrant loading the engine ahead of the next utterance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarmTrigger {
    /// The app just started.
    AppStart,
    /// The push-to-talk key went down (the active profile is passed in).
    KeyDown,
    /// The system woke from sleep (the model may have been evicted).
    Wake,
    /// A profile's settings changed (see [`profile_change_needs_warm`]).
    ProfileChange,
}

impl WarmTrigger {
    pub fn reason(self) -> &'static str {
        match self {
            Self::AppStart => "app_start",
            Self::KeyDown => "key_down",
            Self::Wake => "wake",
            Self::ProfileChange => "profile_change",
        }
    }
}

/// Whether `trigger` should load the engine under `settings`. `active_profile`
/// is only consulted for [`WarmTrigger::KeyDown`].
///
/// App start, wake and profile changes follow `engine_prewarm = on_app_start`
/// and need some profile on Pianissimo. Key-down warms in both `on_app_start`
/// and `on_key_down` (an additional trigger after an idle unload) when the
/// active profile uses Pianissimo. `off` never warms.
#[cfg(test)]
pub(crate) fn warm_wanted(
    settings: &Settings,
    trigger: WarmTrigger,
    active_profile: Option<&str>,
) -> bool {
    warm_model(settings, trigger, active_profile).is_some()
}

/// The Pianissimo model `trigger` should load under `settings` on this
/// machine, if any (see [`warm_wanted`]).
pub fn warm_model(
    settings: &Settings,
    trigger: WarmTrigger,
    active_profile: Option<&str>,
) -> Option<PianissimoModel> {
    warm_model_gated(
        settings,
        trigger,
        active_profile,
        runtime_supported_on_this_os(),
    )
}

/// [`warm_wanted`] with the platform gate given instead of asked of this
/// machine, for a caller that decides against a gate of its own (the app's
/// tests simulate a host that cannot run Pianissimo).
pub(crate) fn warm_wanted_gated(
    settings: &Settings,
    trigger: WarmTrigger,
    active_profile: Option<&str>,
    pianissimo_supported: bool,
) -> bool {
    warm_model_gated(settings, trigger, active_profile, pianissimo_supported).is_some()
}

/// The Pianissimo model `trigger` should load under `settings`, if any (see
/// [`warm_wanted`]): the key-down profile's model, otherwise the default
/// profile's, otherwise the first profile's on Pianissimo.
pub(crate) fn warm_model_gated(
    settings: &Settings,
    trigger: WarmTrigger,
    active_profile: Option<&str>,
    pianissimo_supported: bool,
) -> Option<PianissimoModel> {
    let default_id = settings.default_profile().id;
    match (settings.engine_prewarm, trigger) {
        (EnginePrewarm::Off, _) => None,
        (_, WarmTrigger::KeyDown) => {
            let id = active_profile.unwrap_or(&default_id);
            settings.profile_pianissimo_model_gated(id, pianissimo_supported)
        }
        (EnginePrewarm::OnKeyDown, _) => None,
        (EnginePrewarm::OnAppStart, _) => settings
            .profile_pianissimo_model_gated(&default_id, pianissimo_supported)
            .or_else(|| {
                settings
                    .resolved_hotkey_profiles()
                    .iter()
                    .find_map(|profile| {
                        settings.profile_pianissimo_model_gated(&profile.id, pianissimo_supported)
                    })
            }),
    }
}

/// Call `warm(reason, model)` when `warm_wanted`. The hook is injected so tests
/// need no engine; production passes [`warm_in_background`].
pub fn warm_on(
    settings: &Settings,
    trigger: WarmTrigger,
    active_profile: Option<&str>,
    warm: impl FnOnce(&'static str, PianissimoModel),
) -> bool {
    let model = warm_model(settings, trigger, active_profile);
    if let Some(model) = model {
        warm(trigger.reason(), model);
    }
    model.is_some()
}

/// True when a settings change newly puts a profile on a Pianissimo model (or
/// newly enables `on_app_start` while one is), so that model should load now.
pub fn profile_change_needs_warm(old: &Settings, new: &Settings) -> bool {
    profile_change_warm_model(old, new).is_some()
}

/// The Pianissimo model [`profile_change_needs_warm`] would load, if any.
pub fn profile_change_warm_model(old: &Settings, new: &Settings) -> Option<PianissimoModel> {
    profile_change_warm_model_gated(old, new, runtime_supported_on_this_os())
}

/// [`profile_change_needs_warm`] with the platform gate given instead of asked
/// of this machine (see `warm_wanted_gated`).
pub fn profile_change_needs_warm_gated(
    old: &Settings,
    new: &Settings,
    pianissimo_supported: bool,
) -> bool {
    profile_change_warm_model_gated(old, new, pianissimo_supported).is_some()
}

/// [`profile_change_warm_model`] with the platform gate given: the model a
/// profile newly dictates with (a profile switched between models counts), or,
/// when pre-warm was just enabled, the model app start would load.
pub fn profile_change_warm_model_gated(
    old: &Settings,
    new: &Settings,
    pianissimo_supported: bool,
) -> Option<PianissimoModel> {
    if !warm_wanted_gated(new, WarmTrigger::ProfileChange, None, pianissimo_supported) {
        return None;
    }
    if !warm_wanted_gated(old, WarmTrigger::ProfileChange, None, pianissimo_supported) {
        return warm_model_gated(new, WarmTrigger::ProfileChange, None, pianissimo_supported);
    }
    new.resolved_hotkey_profiles().iter().find_map(|profile| {
        let model = new.profile_pianissimo_model_gated(&profile.id, pianissimo_supported)?;
        (old.profile_pianissimo_model_gated(&profile.id, pianissimo_supported) != Some(model))
            .then_some(model)
    })
}

/// After a memory-pressure unload, a wake does not load the engine for this
/// long, so it is not reloaded straight into the same pressure.
pub(crate) const PRESSURE_WARM_COOLDOWN: Duration = Duration::from_secs(5 * 60);

static LAST_PRESSURE_UNLOAD: Mutex<Option<Instant>> = Mutex::new(None);

/// True when a warm for `reason` must not *load* the engine because of a
/// recent memory-pressure unload. Only wake is held back: key-down is followed
/// by a dictation that loads the engine anyway (holding the load back would
/// only move it behind key-up, #397), and app start and profile changes are
/// never skipped. A canary on an engine that is still loaded is never held
/// back: it loads nothing.
fn warm_in_pressure_cooldown(reason: &str, last_unload: Option<Instant>, now: Instant) -> bool {
    reason == "wake"
        && last_unload.is_some_and(|at| now.saturating_duration_since(at) < PRESSURE_WARM_COOLDOWN)
}

/// What a background warm did (see [`warm_or_touch`]).
#[derive(Debug, Clone, PartialEq)]
pub enum WarmOutcome {
    /// The model was not loaded and is loaded now.
    Loaded,
    /// The model was not loaded and loading it was held back (see
    /// [`warm_in_pressure_cooldown`]).
    LoadHeldBack,
    /// The model was loaded: the host ran a canary prediction, or skipped it.
    Canary(WarmResult),
    /// The model was loaded, but the host has no `warm` op (an older host).
    CanaryUnsupported,
}

/// Load the model, or when it is already loaded run one canary prediction so
/// a Neural Engine program the OS evicted is recompiled now, while the user is
/// still speaking, and not in the dictation's window (#397). Blocks for the
/// load or the canary; callers run it on a background thread.
pub(crate) fn warm_or_touch(
    client: &EngineHostClient,
    load_allowed: bool,
) -> Result<WarmOutcome, EngineHostError> {
    warm_or_touch_timed(client, load_allowed).map(|(outcome, _)| outcome)
}

/// [`warm_or_touch`] with the phase timings of what it did (`verify_ms` is the
/// caller's to fill: the client exists already here).
pub(crate) fn warm_or_touch_timed(
    client: &EngineHostClient,
    load_allowed: bool,
) -> Result<(WarmOutcome, WarmTimings), EngineHostError> {
    if client.snapshot().loaded {
        let outcome = match client.warm_canary() {
            Ok(result) => WarmOutcome::Canary(result),
            Err(EngineHostError::Remote {
                code: ErrorCode::Unsupported,
                ..
            }) => WarmOutcome::CanaryUnsupported,
            Err(error) => return Err(error),
        };
        let canary_ms = match &outcome {
            WarmOutcome::Canary(WarmResult {
                ran: true,
                canary_ms,
                ..
            }) => *canary_ms,
            _ => None,
        };
        return Ok((
            outcome,
            WarmTimings {
                canary_ms,
                ..WarmTimings::default()
            },
        ));
    }
    if !load_allowed {
        return Ok((WarmOutcome::LoadHeldBack, WarmTimings::default()));
    }
    let (_, timings) = warm_load_timed(client)?;
    Ok((WarmOutcome::Loaded, timings))
}

/// Start the host and load the model like [`EngineHostClient::warm`], timing
/// the two phases apart. The client measures them under its lifecycle lock, so
/// a phase another caller performed while this one waited is `None` here (the
/// host start covers spawn and `hello`; the load covers the `load` request).
pub fn warm_load_timed(
    client: &EngineHostClient,
) -> Result<(Capabilities, WarmTimings), EngineHostError> {
    let (caps, work) = client.warm_timed()?;
    Ok((
        caps,
        WarmTimings {
            host_start_ms: work.host_start_ms,
            load_ms: work.load_ms,
            ..WarmTimings::default()
        },
    ))
}

fn log_warm_outcome(
    reason: &'static str,
    started: Instant,
    outcome: Result<(WarmOutcome, WarmTimings), String>,
) {
    let ms = elapsed_ms(started);
    let (outcome, timings) = match outcome {
        Ok((outcome, timings)) => (Ok(outcome), timings),
        Err(error) => (Err(error), WarmTimings::default()),
    };
    match outcome {
        Ok(WarmOutcome::Loaded) => {
            tracing::info!(reason, ms, %timings, "Pianissimo engine pre-warmed")
        }
        Ok(WarmOutcome::LoadHeldBack) => tracing::debug!(
            reason,
            "Pianissimo pre-warm skipped: recent memory-pressure unload"
        ),
        Ok(WarmOutcome::Canary(WarmResult {
            ran: true,
            canary_ms,
            probable_recompile: Some(true),
            ..
        })) => tracing::info!(
            reason,
            canary_ms,
            "Pianissimo canary absorbed a probable Neural Engine recompile"
        ),
        Ok(WarmOutcome::Canary(result)) => tracing::debug!(
            reason,
            ran = result.ran,
            skipped = result.skipped.as_deref(),
            canary_ms = result.canary_ms,
            "Pianissimo engine already warm; canary done"
        ),
        Ok(WarmOutcome::CanaryUnsupported) => tracing::debug!(
            reason,
            "Pianissimo engine already warm; the host cannot run a canary"
        ),
        Err(error) => tracing::warn!(
            reason,
            error = %scrub_paths(&error),
            "Pianissimo engine pre-warm failed"
        ),
    }
}

/// How loud the system's memory-pressure signal is (macOS dispatch source).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemoryPressure {
    Warning,
    Critical,
}

impl MemoryPressure {
    /// `DISPATCH_MEMORYPRESSURE_WARN` / `_CRITICAL` of libdispatch.
    pub const DISPATCH_WARN: u64 = 0x2;
    pub const DISPATCH_CRITICAL: u64 = 0x4;

    /// Map `dispatch_source_get_data` flags (OR-ed together) to a level; the
    /// worst level present wins. `None` when neither flag is set.
    pub fn from_dispatch_flags(flags: u64) -> Option<Self> {
        if flags & Self::DISPATCH_CRITICAL != 0 {
            Some(Self::Critical)
        } else if flags & Self::DISPATCH_WARN != 0 {
            Some(Self::Warning)
        } else {
            None
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Warning => "warning",
            Self::Critical => "critical",
        }
    }

    /// Only `critical` frees the model. `warning` is routine on a busy Mac
    /// and unloading on it cost a cold load (about 11 s) on the next
    /// dictation for no real relief (SAGA-578).
    pub fn unloads_idle_engine(self) -> bool {
        self == Self::Critical
    }
}

/// What [`handle_memory_pressure`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PressureOutcome {
    pub level: MemoryPressure,
    /// Models that were unloaded (ids); empty when nothing was.
    pub unloaded: Vec<&'static str>,
}

/// React to a memory-pressure event: on `critical`, free the model memory of
/// every idle engine (a transcribing one is left alone); on `warning`, do
/// nothing. The next utterance reloads (and shows the loading state). Never
/// starts anything. Starts the `PRESSURE_WARM_COOLDOWN` when it unloaded.
pub fn handle_memory_pressure(level: MemoryPressure) -> PressureOutcome {
    let mut unloaded = Vec::new();
    if level.unloads_idle_engine() {
        // Every idle engine goes, not just the first.
        for (model, client) in shared_clients() {
            if client.unload_if_idle() {
                unloaded.push(model.id());
            }
        }
    }
    if !unloaded.is_empty() {
        *LAST_PRESSURE_UNLOAD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Instant::now());
    }
    PressureOutcome { level, unloaded }
}

/// A model is only worth keeping resident while some profile dictates with it.
/// (Pre-warm `off` is not a reason to unload: it only skips eager loading.)
pub(crate) fn should_unload_when_unused(settings: &Settings, model: PianissimoModel) -> bool {
    let supported = runtime_supported_on_this_os();
    !settings.resolved_hotkey_profiles().iter().any(|profile| {
        settings.profile_pianissimo_model_gated(&profile.id, supported) == Some(model)
    })
}

/// Unload each resident model no profile dictates with any more, unless it is
/// transcribing; a busy engine is left to the idle timer. Never starts
/// anything. Returns the ids of the models it unloaded.
pub fn unload_if_unused(settings: &Settings) -> Vec<&'static str> {
    let mut unloaded = Vec::new();
    for (model, client) in shared_clients() {
        if should_unload_when_unused(settings, model) && client.unload_if_idle() {
            tracing::info!(
                model = model.id(),
                "Pianissimo engine unloaded: no profile uses it any more"
            );
            unloaded.push(model.id());
        }
    }
    unloaded
}

/// Load the model in the background so the next utterance starts warm, or,
/// when it is already loaded, run one canary prediction on it (see
/// [`warm_or_touch`]). Returns immediately; never blocks the caller (hotkey
/// path, main thread). Silently does nothing when Pianissimo is unsupported or
/// not installed.
///
/// `load_settings` (`machine::load`) is called on the warm-up thread, when it
/// attaches to the shared engine, not by the caller: the settings file is not
/// read on the hotkey path, and the read happens as late as it always did.
pub fn warm_in_background(
    reason: &'static str,
    model: PianissimoModel,
    load_settings: fn() -> Settings,
) {
    // One warm-up per model at a time.
    static IN_FLIGHT: [AtomicBool; 3] = [
        AtomicBool::new(false),
        AtomicBool::new(false),
        AtomicBool::new(false),
    ];
    let in_flight: &'static AtomicBool = &IN_FLIGHT[match model {
        PianissimoModel::Swedish => 0,
        PianissimoModel::Danish => 1,
        PianissimoModel::Norwegian => 2,
    }];
    if !runtime_supported_on_this_os() || !pianissimo_model::is_downloaded(model) {
        return;
    }
    let last_unload = *LAST_PRESSURE_UNLOAD
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let load_allowed = !warm_in_pressure_cooldown(reason, last_unload, Instant::now());
    let Some(claim) = WarmClaim::try_claim(in_flight) else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("pianissimo-warm".into())
        .spawn(move || {
            LOAD_SOURCE.with(|source| source.set(LoadSource::Warm));
            // The outcome is logged by `run_claimed_warm`.
            let _logged = run_claimed_warm(claim, reason, load_allowed, || {
                shared_client_timed(&load_settings(), model)
            });
        });
    if let Err(error) = spawned {
        // The closure (and with it the claim) was dropped: the flag is clear.
        tracing::warn!(%error, "could not start Pianissimo pre-warm thread");
    }
}

/// The right to run one warm-up for a model: held while it runs, released when
/// dropped, whatever way the warm-up ended (failure, panic, no thread).
pub(crate) struct WarmClaim<'a>(&'a AtomicBool);

impl<'a> WarmClaim<'a> {
    /// `None` when a warm-up already holds `in_flight`.
    pub(crate) fn try_claim(in_flight: &'a AtomicBool) -> Option<Self> {
        (!in_flight.swap(true, Ordering::SeqCst)).then(|| Self(in_flight))
    }
}

impl Drop for WarmClaim<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// One background warm-up: attach to the shared client (`attach` also reports
/// the model check time), load or canary, log. Releases `claim` last, so a
/// failed warm-up never blocks the next one.
pub(crate) fn run_claimed_warm(
    claim: WarmClaim<'_>,
    reason: &'static str,
    load_allowed: bool,
    attach: impl FnOnce() -> Result<(EngineHostClient, Option<u64>), DictationError>,
) -> Result<(WarmOutcome, WarmTimings), String> {
    let started = Instant::now();
    let outcome = attach()
        .map_err(|e| e.to_string())
        .and_then(|(client, verify_ms)| {
            let (outcome, mut timings) =
                warm_or_touch_timed(&client, load_allowed).map_err(|e| e.to_string())?;
            timings.verify_ms = verify_ms;
            Ok((outcome, timings))
        });
    log_warm_outcome(reason, started, outcome.clone());
    drop(claim);
    outcome
}

// ---- adapter --------------------------------------------------------------

/// Maps an engine-host failure to the error the callers see. A cancellation
/// stays a [`DictationError::Cancelled`]; anything else keeps the host's code
/// and retry hint (`engine_*`, see [`engine_code`]) and its text with absolute
/// paths removed: the Swift host names model files by absolute path
/// (ADR 0006, #360).
pub(crate) fn map_engine_error(error: EngineHostError) -> DictationError {
    if error.is_cancelled() {
        return cancelled_error();
    }
    let (code, retryable) = engine_code(&error);
    DictationError::engine(code, retryable, &format!("Pianissimo engine: {error}"))
}

pub(crate) fn cancelled_error() -> DictationError {
    DictationError::Cancelled
}

/// The stable wire code and retry hint of an engine-host failure. A remote
/// error keeps the host's own code and flag (`busy` is the one the protocol
/// marks retryable); the host-side failures have codes of their own. Unknown
/// remote codes collapse to `engine_failed` so a newer host cannot put free
/// text into a code.
fn engine_code(error: &EngineHostError) -> (&'static str, bool) {
    match error {
        EngineHostError::Remote {
            code, retryable, ..
        } => {
            let code = match code {
                ErrorCode::Protocol => "engine_protocol",
                ErrorCode::BadRequest => "engine_bad_request",
                ErrorCode::Unsupported => "engine_unsupported",
                ErrorCode::NotLoaded => "engine_not_loaded",
                ErrorCode::ModelMissing => "engine_model_missing",
                ErrorCode::ModelLoadFailed => "engine_model_load_failed",
                ErrorCode::Busy => "engine_busy",
                ErrorCode::Internal => "engine_internal",
                ErrorCode::Cancelled | ErrorCode::Engine | ErrorCode::Unknown(_) => "engine_failed",
            };
            (code, *retryable)
        }
        // A restart is attempted on the next request, within the crash budget.
        EngineHostError::Crashed { .. } => ("engine_crashed", true),
        // Like a transcription timeout: the same input tends to time out again.
        EngineHostError::Timeout { .. } => ("engine_timeout", false),
        EngineHostError::Spawn { .. }
        | EngineHostError::Handshake(_)
        | EngineHostError::Failed(_)
        | EngineHostError::NotRunning => ("engine_unavailable", false),
        EngineHostError::Protocol(_) => ("engine_protocol", false),
        EngineHostError::InvalidInput(_) => ("engine_bad_request", false),
        EngineHostError::Io(_) => ("engine_io", false),
        EngineHostError::Cancelled => ("engine_failed", false),
    }
}

/// What [`PianissimoBackend::transcribe_file_streaming`] learned about the audio.
#[derive(Debug, Clone, Copy)]
pub struct StreamStats {
    /// Length of the audio in 16 kHz samples (all of it, once decoded).
    pub audio_samples: usize,
    /// When the decoder finished the file. Inference normally runs on past this
    /// instant: the decode overlaps it.
    pub decode_finished_at: Instant,
}

impl StreamStats {
    /// Length of the audio in seconds.
    pub fn audio_seconds(&self) -> f64 {
        self.audio_samples as f64 / 16_000.0
    }
}

/// The error a producer returns for a refused [`Sink::append`].
fn sink_error_to_dictation(error: SinkError) -> DictationError {
    match error {
        // The transcription was cancelled, or failed (its own error wins).
        SinkError::Closed => cancelled_error(),
        SinkError::Io(e) => map_engine_error(EngineHostError::Io(e)),
    }
}

/// The audio length to expect when the container announces none: what was
/// decoded so far, scaled by the fraction of the file read. Silent until at
/// least 2% of the file was read, when the fraction means something.
fn estimate_total_from_bytes(samples: usize, consumed: u64, total: u64) -> Option<usize> {
    if total == 0 || consumed == 0 || consumed.saturating_mul(50) < total {
        return None;
    }
    let estimate = samples as u128 * u128::from(total) / u128::from(consumed);
    usize::try_from(estimate).ok()
}

/// How much more decoded audio (60 s at 16 kHz) triggers the next report of the
/// length decoded so far to the `on_audio_length` observer.
const LENGTH_REPORT_STEP_SAMPLES: usize = 60 * 16_000;

/// What a streamed file job knows of its audio's length, in 16 kHz samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioLength {
    /// Announced by the container or decoded so far: the decode is still running.
    Estimate(usize),
    /// The decode is done and the audio is exactly this long.
    Exact(usize),
}

/// The producer of a streamed file job: decode `path` into `sink`, record the
/// decoder's stats and tell `on_audio_length` what it learns of the length.
fn stream_decode_into(
    path: &Path,
    sink: &Sink<'_>,
    cancelled: &AtomicBool,
    token: &CancelToken,
    stats: &Mutex<Option<StreamStats>>,
    on_audio_length: &(dyn Fn(AudioLength) + Sync),
) -> Result<(), DictationError> {
    let checkpoint = || {
        if cancelled.load(Ordering::SeqCst) || token.is_cancelled() {
            Err(cancelled_error())
        } else {
            Ok(())
        }
    };
    let opened: std::cell::RefCell<Option<StreamInfo>> = std::cell::RefCell::new(None);
    let mut streamed = 0usize;
    let mut next_length_report = LENGTH_REPORT_STEP_SAMPLES;
    let done = decode_audio_file_streaming(
        path,
        &checkpoint,
        &mut |info| {
            if let Some(expected) = info.expected_samples {
                sink.set_expected_total(expected);
                // A header is untrusted: cap it, as the sink does.
                on_audio_length(AudioLength::Estimate(
                    expected.min(MAX_STREAMING_DECODE_SAMPLES),
                ));
            }
            *opened.borrow_mut() = Some(info.clone());
        },
        &mut |chunk| {
            sink.append(chunk).map_err(sink_error_to_dictation)?;
            streamed += chunk.len();
            // What was decoded so far is a floor for the length that no header
            // can understate.
            if streamed >= next_length_report {
                on_audio_length(AudioLength::Estimate(streamed));
                next_length_report = streamed + LENGTH_REPORT_STEP_SAMPLES;
            }
            if let Some(info) = opened.borrow().as_ref() {
                if info.expected_samples.is_none() {
                    let consumed = info.consumed_bytes.load(Ordering::Relaxed);
                    if let Some(total) =
                        estimate_total_from_bytes(streamed, consumed, info.total_bytes)
                    {
                        sink.set_expected_total(total);
                    }
                }
            }
            Ok(())
        },
    )?;
    on_audio_length(AudioLength::Exact(done.samples));
    *lock_or_recover(stats, "pianissimo.stream_stats") = Some(StreamStats {
        audio_samples: done.samples,
        decode_finished_at: Instant::now(),
    });
    Ok(())
}

pub(crate) fn to_result(transcription: Transcription) -> PianissimoResult {
    PianissimoResult {
        window_timings: transcription.windows,
        text: transcription.text,
        words: transcription
            .words
            .into_iter()
            .map(|word| PianissimoWord {
                word: word.word,
                start: word.start,
                end: word.end,
            })
            .collect(),
    }
}

/// Make the engine ready and report whether it already was.
pub(crate) fn warm_client(
    client: &EngineHostClient,
    cancel: &CancelToken,
) -> Result<WarmInfo, DictationError> {
    let was_warm = client.snapshot().loaded;
    let started = Instant::now();
    client.warm_with_cancel(cancel).map_err(map_engine_error)?;
    Ok(WarmInfo {
        was_warm,
        load_seconds: if was_warm {
            0.0
        } else {
            started.elapsed().as_secs_f64()
        },
    })
}

/// Run `job` while a scoped watcher forwards a caller-owned `AtomicBool` to the
/// job's [`CancelToken`] (the engine client polls tokens, callers own flags).
pub(crate) fn with_cancel_bridge<T>(
    cancelled: &AtomicBool,
    token: &CancelToken,
    job: impl FnOnce() -> T,
) -> T {
    let done = AtomicBool::new(false);
    std::thread::scope(|scope| {
        scope.spawn(|| {
            while !done.load(Ordering::SeqCst) {
                if cancelled.load(Ordering::SeqCst) {
                    token.cancel();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        let result = job();
        done.store(true, Ordering::SeqCst);
        result
    })
}

/// Adapter with the pre-sidecar public API over an [`EngineHostClient`].
pub struct PianissimoBackend {
    client: EngineHostClient,
    active: Mutex<Option<CancelToken>>,
    /// Per-instance context biasing, passed via [`JobOptions::with_boost`] so
    /// file/recording jobs never mutate the process-wide shared client.
    boost: Mutex<Option<std::sync::Arc<super::engine_host::BoostSpec>>>,
}

impl PianissimoBackend {
    pub fn start(settings: &Settings, model: PianissimoModel) -> Result<Self, DictationError> {
        static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);
        Self::start_with_cancel(&NEVER_CANCEL, settings, model)
    }

    /// Attach to the process-global engine client with `model`. Does not load
    /// the model; the first transcription (or [`Self::warm_up`]) does.
    /// `settings` are the current ones (see [`shared_client`]).
    pub fn start_with_cancel(
        cancelled: &AtomicBool,
        settings: &Settings,
        model: PianissimoModel,
    ) -> Result<Self, DictationError> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let client = shared_client(settings, model)?;
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        Ok(Self::with_client(client))
    }

    /// Use an explicit client (tests, benchmarks).
    pub fn with_client(client: EngineHostClient) -> Self {
        Self {
            client,
            active: Mutex::new(None),
            boost: Mutex::new(None),
        }
    }

    /// Steer decoding for this backend instance with dictionary terms (context
    /// biasing); `None` clears it without affecting other jobs sharing the client.
    pub fn set_boost(&self, boost: Option<super::engine_host::BoostSpec>) {
        *lock_or_recover(&self.boost, "pianissimo.boost") = boost.map(std::sync::Arc::new);
    }

    fn boost(&self) -> Option<std::sync::Arc<super::engine_host::BoostSpec>> {
        lock_or_recover(&self.boost, "pianissimo.boost").clone()
    }

    pub fn client(&self) -> &EngineHostClient {
        &self.client
    }

    /// Engine name the host reported in `hello` (`coreml`, `onnx`, ...), once connected.
    pub fn engine_name(&self) -> Option<String> {
        self.client.snapshot().host.map(|host| host.engine)
    }

    /// Start the host and load the model now, reporting whether it was warm.
    pub fn warm_up(&self) -> Result<WarmInfo, DictationError> {
        warm_client(&self.client, &CancelToken::new())
    }

    /// [`Self::warm_up`] that returns promptly when `cancelled` is set. Stops the
    /// wait only: the host keeps loading, so the next job reuses the model.
    pub fn warm_up_with_cancel(&self, cancelled: &AtomicBool) -> Result<WarmInfo, DictationError> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let token = CancelToken::new();
        with_cancel_bridge(cancelled, &token, || warm_client(&self.client, &token))
    }

    pub fn transcribe(
        &self,
        samples: &[f32],
        progress: impl Fn(u8),
    ) -> Result<PianissimoResult, DictationError> {
        static NEVER_CANCEL: AtomicBool = AtomicBool::new(false);
        self.transcribe_with_cancel(samples, progress, &NEVER_CANCEL)
    }

    /// Transcribe 16 kHz mono samples as a file job (batch priority, windows
    /// merged in order). `progress` receives real 0..=100 percentages as windows
    /// are merged; `cancelled` is observed continuously.
    pub fn transcribe_with_cancel(
        &self,
        samples: &[f32],
        progress: impl Fn(u8),
        cancelled: &AtomicBool,
    ) -> Result<PianissimoResult, DictationError> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let token = CancelToken::new();
        {
            let mut active = self.active.lock().map_err(|_| {
                DictationError::TranscriptionFailed("Pianissimo operation lock was poisoned".into())
            })?;
            *active = Some(token.clone());
        }
        progress(0);
        let outcome = with_cancel_bridge(cancelled, &token, || {
            let mut report = |merged: usize, total: usize| {
                let percent = (merged * 100).checked_div(total).unwrap_or(100).min(100);
                progress(percent as u8);
            };
            let opts = super::engine_host::JobOptions::with_boost(
                sagascript_engine_protocol::Priority::Batch,
                self.boost(),
            );
            self.client
                .transcribe_samples(samples, opts, &token, Some(&mut report))
        });
        if let Ok(mut active) = self.active.lock() {
            let _ = active.take();
        }
        let transcription = outcome.map_err(map_engine_error)?;
        progress(100);
        Ok(to_result(transcription))
    }

    /// Decode `path` and transcribe it as a file job, the two at once: the
    /// engine works on the first windows while the rest of the file is still
    /// being decoded and resampled, so the decode (about 2.5 times faster than
    /// inference) hides behind inference instead of preceding it.
    ///
    /// The transcript equals `transcribe_with_cancel(&decode_audio_file(path)?, ..)`:
    /// the decoder output is bit-identical to the batch decode and the windows
    /// are the same. `progress` receives non-decreasing 0..=100 percentages;
    /// while the file is decoding they are estimates (from the container's
    /// length, else from the fraction of the file read) and stay below 100
    /// until the end. `cancelled` is observed continuously, by the decoder too.
    /// Errors map as in [`Self::transcribe_with_cancel`]; decoder errors keep
    /// their own variants.
    pub fn transcribe_file_streaming(
        &self,
        path: &Path,
        progress: impl Fn(u8),
        cancelled: &AtomicBool,
    ) -> Result<(PianissimoResult, StreamStats), DictationError> {
        self.transcribe_file_streaming_with_length(path, progress, cancelled, |_| {})
    }

    /// [`Self::transcribe_file_streaming`] that also tells `on_audio_length` what
    /// is known of the audio's length, in 16 kHz samples, while the file decodes.
    /// A caller can size a time limit with it for a file whose length is not
    /// known when the job starts.
    ///
    /// `on_audio_length` runs on the decoder thread and receives, in order: the
    /// length the container announces when it opens (if it does; a header can
    /// understate or overstate, so it is capped at the longest audio the decoder
    /// accepts, about 48 hours); the length decoded so far, each time 60 s more
    /// were decoded (a floor no header can lower); and, last, the exact length. All but the last are
    /// [`AudioLength::Estimate`]; the last is [`AudioLength::Exact`], once the decode is done.
    /// The values are not monotonic (a header can be above the real length): a
    /// caller that wants a limit that never undercuts the real length keeps the
    /// largest value it has seen.
    pub fn transcribe_file_streaming_with_length(
        &self,
        path: &Path,
        progress: impl Fn(u8),
        cancelled: &AtomicBool,
        on_audio_length: impl Fn(AudioLength) + Sync,
    ) -> Result<(PianissimoResult, StreamStats), DictationError> {
        if cancelled.load(Ordering::SeqCst) {
            return Err(cancelled_error());
        }
        let token = CancelToken::new();
        {
            let mut active = self.active.lock().map_err(|_| {
                DictationError::TranscriptionFailed("Pianissimo operation lock was poisoned".into())
            })?;
            *active = Some(token.clone());
        }
        progress(0);
        let stats: Mutex<Option<StreamStats>> = Mutex::new(None);
        // Percentages only ever grow, and each is reported once.
        let last_percent = std::cell::Cell::new(0u8);
        let outcome = with_cancel_bridge(cancelled, &token, || {
            let mut report = |merged: usize, total: usize| {
                let percent = (merged * 100).checked_div(total).unwrap_or(100).min(100) as u8;
                if percent > last_percent.get() {
                    last_percent.set(percent);
                    progress(percent);
                }
            };
            let opts = super::engine_host::JobOptions::with_boost(
                sagascript_engine_protocol::Priority::Batch,
                self.boost(),
            );
            self.client.transcribe_file_stream_with_options(
                opts,
                &token,
                Some(&mut report),
                |sink| stream_decode_into(path, sink, cancelled, &token, &stats, &on_audio_length),
            )
        });
        if let Ok(mut active) = self.active.lock() {
            let _ = active.take();
        }
        let transcription = match outcome {
            Ok(transcription) => transcription,
            Err(StreamError::Engine(error)) => return Err(map_engine_error(error)),
            Err(StreamError::Producer(error)) => return Err(error),
        };
        if last_percent.get() < 100 {
            progress(100);
        }
        let stats = lock_or_recover(&stats, "pianissimo.stream_stats")
            .take()
            .ok_or_else(|| {
                DictationError::TranscriptionFailed(
                    "the decoder finished without reporting its result".into(),
                )
            })?;
        Ok((to_result(transcription), stats))
    }

    /// Cancel the running transcription (best effort, non-sticky).
    pub fn request_abort(&self) {
        if let Ok(active) = self.active.lock() {
            if let Some(token) = active.as_ref() {
                token.cancel();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle_client() -> EngineHostClient {
        // Never started (the host does not exist) and without idle supervision.
        let mut config = EngineHostConfig::new(
            "/nonexistent/sagascript-engine-host",
            LoadSpec {
                model_dir: "/nonexistent/models".into(),
                model_id: "test-model".into(),
                compute_units: "cpu".into(),
            },
        );
        config.idle_unload = None;
        config.idle_shutdown = None;
        EngineHostClient::new(config)
    }

    fn shared_for_test() -> Shared {
        Shared {
            key: SharedKey {
                host: "/nonexistent/sagascript-engine-host".into(),
                model_dir: "/nonexistent/models".into(),
                model_id: "test-model".into(),
                compute_units: "cpu".into(),
                idle_minutes: 0,
            },
            client: idle_client(),
        }
    }

    fn remote(code: ErrorCode, retryable: bool, message: &str) -> EngineHostError {
        EngineHostError::Remote {
            code,
            message: message.into(),
            retryable,
        }
    }

    #[test]
    fn the_length_of_a_streamed_file_is_estimated_from_the_fraction_read() {
        assert_eq!(estimate_total_from_bytes(16_000, 0, 1_000), None);
        assert_eq!(estimate_total_from_bytes(16_000, 100, 0), None);
        assert_eq!(
            estimate_total_from_bytes(16_000, 10, 1_000),
            None,
            "1% of the file says too little"
        );
        assert_eq!(estimate_total_from_bytes(16_000, 100, 1_000), Some(160_000));
        assert_eq!(estimate_total_from_bytes(usize::MAX, 1, u64::MAX), None);
    }

    #[test]
    fn a_refused_append_ends_the_decode_as_cancelled() {
        assert!(matches!(
            sink_error_to_dictation(SinkError::Closed),
            DictationError::Cancelled
        ));
        let io = sink_error_to_dictation(SinkError::Io(std::io::Error::other("disk full")));
        assert_eq!(io.code(), "engine_io");
    }

    #[test]
    fn a_missing_model_fails_with_the_download_code_and_names_its_language() {
        for model in PianissimoModel::ALL {
            let error = model_not_downloaded(model);
            assert_eq!(error.code(), "engine_model_missing");
            let message = error.to_string();
            assert!(message.contains(model.display_name()), "{message}");
            assert!(message.contains(model.id()), "{message}");
        }
    }

    #[test]
    fn cancellation_is_the_cancelled_error_not_a_string() {
        assert!(matches!(cancelled_error(), DictationError::Cancelled));
        assert!(matches!(
            map_engine_error(EngineHostError::Cancelled),
            DictationError::Cancelled
        ));
        assert!(matches!(
            map_engine_error(remote(ErrorCode::Cancelled, false, "stopped")),
            DictationError::Cancelled
        ));
    }

    #[test]
    fn engine_errors_keep_the_hosts_code_and_retry_hint() {
        let cases = [
            (ErrorCode::ModelMissing, false, "engine_model_missing"),
            (
                ErrorCode::ModelLoadFailed,
                false,
                "engine_model_load_failed",
            ),
            (ErrorCode::NotLoaded, false, "engine_not_loaded"),
            (ErrorCode::Busy, true, "engine_busy"),
            (ErrorCode::Unsupported, false, "engine_unsupported"),
            (ErrorCode::BadRequest, false, "engine_bad_request"),
            (ErrorCode::Protocol, false, "engine_protocol"),
            (ErrorCode::Engine, false, "engine_failed"),
            (ErrorCode::Internal, false, "engine_internal"),
            (
                ErrorCode::Unknown("quantum_flux".into()),
                false,
                "engine_failed",
            ),
        ];
        for (code, retryable, expected) in cases {
            let mapped = map_engine_error(remote(code.clone(), retryable, "text"));
            assert_eq!(mapped.code(), expected, "{code:?}");
            assert_eq!(mapped.retryable(), retryable, "{code:?}");
            assert!(matches!(mapped, DictationError::Engine(_)), "{code:?}");
        }
    }

    #[test]
    fn host_side_failures_have_their_own_codes() {
        let crash = map_engine_error(EngineHostError::Crashed {
            status: "signal: 11".into(),
            stderr_tail: "boom".into(),
        });
        assert_eq!((crash.code(), crash.retryable()), ("engine_crashed", true));
        let timeout = map_engine_error(EngineHostError::Timeout {
            op: "transcribe",
            after: Duration::from_secs(5),
        });
        assert_eq!(
            (timeout.code(), timeout.retryable()),
            ("engine_timeout", false)
        );
        for unavailable in [
            EngineHostError::NotRunning,
            EngineHostError::Failed("restart budget spent".into()),
            EngineHostError::Handshake("bad hello".into()),
            EngineHostError::Spawn {
                path: "/nonexistent/host".into(),
                source: std::io::Error::other("denied"),
            },
        ] {
            let mapped = map_engine_error(unavailable);
            assert_eq!(
                (mapped.code(), mapped.retryable()),
                ("engine_unavailable", false)
            );
        }
        assert_eq!(
            map_engine_error(EngineHostError::Protocol("bad line".into())).code(),
            "engine_protocol"
        );
        assert_eq!(
            map_engine_error(EngineHostError::InvalidInput("empty".into())).code(),
            "engine_bad_request"
        );
        assert_eq!(
            map_engine_error(EngineHostError::Io(std::io::Error::other("pipe"))).code(),
            "engine_io"
        );
    }

    /// The Swift host formats `Failed to load model at <absolute path>: …`
    /// (CoreMLEngine.swift, CompiledModelCache.swift). The text must reach the
    /// UI and the log without the user's home directory (ADR 0006).
    #[test]
    fn a_swift_error_with_a_user_path_loses_the_path() {
        let swift = "Failed to load model at /Users/x/Library/Application Support/Sagascript/models/foo.mlmodelc: The file couldn't be opened.";
        let mapped = map_engine_error(remote(ErrorCode::ModelLoadFailed, false, swift));
        let shown = mapped.to_string();
        assert!(!shown.contains("/Users/x"), "{shown}");
        assert!(shown.contains("foo.mlmodelc"), "{shown}");
        assert!(shown.starts_with("Pianissimo engine: "), "{shown}");
        assert!(!format!("{mapped:?}").contains("/Users/x"));

        let crashed = map_engine_error(EngineHostError::Crashed {
            status: "exit status: 1".into(),
            stderr_tail:
                "fatal: cannot open /Users/x/Library/Caches/Sagascript/a.bin\nat /home/x/b".into(),
        });
        let shown = crashed.to_string();
        assert!(
            !shown.contains("/Users/x") && !shown.contains("/home/x"),
            "{shown}"
        );
    }

    #[test]
    fn shutdown_takes_the_client_out_of_the_slot() {
        let slot = Mutex::new(Some(shared_for_test()));
        assert!(shutdown_slot(&slot));
        assert!(slot.lock().unwrap().is_none());
        assert!(!shutdown_slot(&slot), "nothing left to shut down");
    }

    /// The CLI shuts the host down after a command that panicked, and a
    /// panic can be what poisoned the slot (ADR 0005): the host must still
    /// be stopped, not orphaned.
    #[test]
    fn shutdown_still_runs_when_a_panic_poisoned_the_slot() {
        let slot = Mutex::new(Some(shared_for_test()));
        std::thread::scope(|scope| {
            let panicked = scope
                .spawn(|| {
                    let _guard = slot.lock().unwrap();
                    panic!("panic while holding the shared engine slot");
                })
                .join();
            assert!(panicked.is_err());
        });
        assert!(slot.is_poisoned());

        assert!(shutdown_slot(&slot), "the client was not shut down");
        assert!(slot.lock().is_ok_and(|slot| slot.is_none()));
    }

    // ---- the shared client and the settings it was made from ----------------
    //
    // `shared_client` caches one client per process, keyed by the host path, the
    // model, the compute units and `engine_idle_unload_minutes`. These tests pin
    // what a change of that setting between two calls does: the next call finds a
    // different key, verifies the model again, retires the old client (the caller
    // shuts it down) and creates a new one; an unchanged key hands out the same
    // client without any of that.

    fn key_with_idle_minutes(idle_minutes: u32) -> SharedKey {
        SharedKey {
            idle_minutes,
            ..shared_for_test().key
        }
    }

    /// A slot plus counters for what `client_in_slot` ran.
    #[derive(Default)]
    struct Calls {
        verified: std::cell::Cell<u32>,
        created: std::cell::Cell<u32>,
        retired: std::cell::RefCell<Vec<EngineHostClient>>,
    }

    fn client_for(
        slot: &Mutex<Option<Shared>>,
        idle_minutes: u32,
        calls: &Calls,
    ) -> EngineHostClient {
        client_in_slot(
            slot,
            key_with_idle_minutes(idle_minutes),
            || {
                calls.verified.set(calls.verified.get() + 1);
                Ok(())
            },
            |old| {
                calls.created.set(calls.created.get() + 1);
                calls
                    .retired
                    .borrow_mut()
                    .extend(old.map(|shared| shared.client));
                idle_client()
            },
        )
        .expect("verification passes")
        .0
    }

    #[test]
    fn the_same_settings_give_the_same_client_without_verifying_again() {
        let slot = Mutex::new(None);
        let calls = Calls::default();
        let first = client_for(&slot, 10, &calls);
        let second = client_for(&slot, 10, &calls);
        assert!(std::sync::Arc::ptr_eq(&first.inner, &second.inner));
        assert_eq!(
            (calls.verified.get(), calls.created.get()),
            (1, 1),
            "the model is verified once, when the client is created"
        );
        assert!(calls.retired.borrow().is_empty());
    }

    #[test]
    fn a_changed_idle_setting_between_calls_replaces_the_client() {
        let slot = Mutex::new(None);
        let calls = Calls::default();
        let before = client_for(&slot, 10, &calls);
        let after = client_for(&slot, 3, &calls);
        assert!(
            !std::sync::Arc::ptr_eq(&before.inner, &after.inner),
            "a new idle setting is a new client"
        );
        assert_eq!(
            (calls.verified.get(), calls.created.get()),
            (2, 2),
            "the replacement verifies the model again"
        );
        let retired = calls.retired.borrow();
        assert_eq!(
            retired.len(),
            1,
            "the old client is handed back to be shut down"
        );
        assert!(std::sync::Arc::ptr_eq(&retired[0].inner, &before.inner));
        // And the slot now holds the new one: asking again changes nothing.
        let again = client_for(&slot, 3, &calls);
        assert!(std::sync::Arc::ptr_eq(&again.inner, &after.inner));
        assert_eq!(calls.created.get(), 2);
    }

    #[test]
    fn going_back_to_an_earlier_setting_is_a_replacement_too() {
        // The slot holds one client, not one per setting.
        let slot = Mutex::new(None);
        let calls = Calls::default();
        let a = client_for(&slot, 10, &calls);
        let _b = client_for(&slot, 3, &calls);
        let c = client_for(&slot, 10, &calls);
        assert!(!std::sync::Arc::ptr_eq(&a.inner, &c.inner));
        assert_eq!(calls.created.get(), 3);
        assert_eq!(calls.retired.borrow().len(), 2);
    }

    #[test]
    fn concurrent_callers_with_the_same_key_verify_and_create_once() {
        let slot = Mutex::new(None);
        let verified = std::sync::atomic::AtomicUsize::new(0);
        let created = std::sync::atomic::AtomicUsize::new(0);
        let timed = std::thread::scope(|scope| {
            let callers: Vec<_> = (0..6)
                .map(|_| {
                    scope.spawn(|| {
                        client_in_slot(
                            &slot,
                            key_with_idle_minutes(10),
                            || {
                                verified.fetch_add(1, Ordering::SeqCst);
                                // Long enough for the others to queue on the slot.
                                std::thread::sleep(Duration::from_millis(50));
                                Ok(())
                            },
                            |_| {
                                created.fetch_add(1, Ordering::SeqCst);
                                idle_client()
                            },
                        )
                        .expect("verification passes")
                    })
                })
                .collect();
            callers
                .into_iter()
                .map(|caller| caller.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(verified.load(Ordering::SeqCst), 1);
        assert_eq!(created.load(Ordering::SeqCst), 1);
        assert_eq!(
            timed
                .iter()
                .filter(|(_, verify_ms)| verify_ms.is_some())
                .count(),
            1,
            "only the caller that created the client reports a model check"
        );
        assert!(timed
            .iter()
            .all(|(client, _)| std::sync::Arc::ptr_eq(&client.inner, &timed[0].0.inner)));
    }

    #[test]
    fn a_cached_client_reports_no_model_check_time() {
        let slot = Mutex::new(None);
        let first = client_in_slot(
            &slot,
            key_with_idle_minutes(10),
            || Ok(()),
            |_| idle_client(),
        )
        .unwrap();
        assert!(first.1.is_some(), "creating a client verifies the model");
        let second = client_in_slot(
            &slot,
            key_with_idle_minutes(10),
            || unreachable!("a cached client is not verified again"),
            |_| unreachable!(),
        )
        .unwrap();
        assert_eq!(second.1, None);
    }

    #[test]
    fn a_failed_model_check_keeps_the_client_the_slot_had() {
        let slot = Mutex::new(None);
        let calls = Calls::default();
        let kept = client_for(&slot, 10, &calls);
        let refused = client_in_slot(
            &slot,
            key_with_idle_minutes(3),
            || {
                Err(DictationError::TranscriptionFailed(
                    "model changed on disk".into(),
                ))
            },
            |_| unreachable!("nothing is replaced when the model check fails"),
        );
        assert!(refused.is_err());
        let still = client_for(&slot, 10, &calls);
        assert!(std::sync::Arc::ptr_eq(&kept.inner, &still.inner));
        assert!(calls.retired.borrow().is_empty());
    }

    #[test]
    fn the_key_takes_the_idle_minutes_from_the_settings_it_is_given() {
        let config = |minutes| {
            let settings = Settings {
                engine_idle_unload_minutes: minutes,
                ..Settings::default()
            };
            let config = config_for_host(
                "/nonexistent/host".into(),
                &settings,
                PianissimoModel::Swedish,
            );
            shared_key(&config, &settings)
        };
        assert_eq!(config(7).idle_minutes, 7);
        assert_ne!(config(7), config(0));
        assert_eq!(config(7), config(7));
    }

    #[test]
    fn gate_matrix_allows_only_macos_14_on_apple_silicon() {
        // (os, arch, macOS version, expected)
        let cases = [
            ("macos", "aarch64", Some("14.0"), true),
            ("macos", "aarch64", Some("14.7.6\n"), true),
            ("macos", "aarch64", Some("26.6.2"), true),
            ("macos", "aarch64", Some("13.7.6"), false),
            ("macos", "aarch64", Some("12.6.9"), false),
            ("macos", "aarch64", Some("unknown"), false),
            ("macos", "aarch64", None, false),
            ("macos", "x86_64", Some("15.0"), false),
            ("windows", "x86_64", None, false),
            ("windows", "aarch64", None, false),
            ("windows", "aarch64", Some("14.0"), false),
            ("linux", "x86_64", None, false),
            ("linux", "aarch64", Some("14.0"), false),
        ];
        for (os, arch, version, expected) in cases {
            assert_eq!(
                platform_supported(os, arch, version),
                expected,
                "{os}/{arch}/{version:?}"
            );
        }
    }

    #[test]
    fn full_gate_adds_windows_arm_only_with_the_bundled_host() {
        // (os, arch, macOS version, windows host present, expected)
        let cases = [
            ("windows", "aarch64", None, true, true),
            ("windows", "aarch64", None, false, false),
            ("windows", "x86_64", None, true, false),
            ("linux", "aarch64", None, true, false),
            ("linux", "x86_64", None, true, false),
            ("macos", "aarch64", Some("14.0"), false, true),
            ("macos", "aarch64", Some("13.0"), true, false),
            ("macos", "x86_64", Some("15.0"), true, false),
        ];
        for (os, arch, version, host, expected) in cases {
            assert_eq!(
                platform_gate(os, arch, version, host),
                expected,
                "{os}/{arch}/{version:?}/host={host}"
            );
        }
    }

    #[test]
    fn windows_host_resolves_beside_the_executable() {
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("sagascript.exe");
        assert_eq!(bundled_windows_host(&exe), None);
        let dir = root.path().join("engine-host");
        std::fs::create_dir_all(&dir).unwrap();
        let host = dir.join("sagascript-engine-host-ort.exe");
        std::fs::write(&host, b"x").unwrap();
        assert_eq!(bundled_windows_host(&exe), Some(host.clone()));
        assert_eq!(resolve_host_for(true, None, Some(&exe)), Some(host.clone()));
        // The macOS layout is not consulted on Windows and vice versa.
        assert_eq!(resolve_host_for(false, None, Some(&exe)), None);
        // An explicit override wins, even when missing.
        assert_eq!(
            resolve_host_for(true, Some("C:\\dev\\host.exe".into()), Some(&exe)),
            Some(PathBuf::from("C:\\dev\\host.exe"))
        );
    }

    #[test]
    fn windows_gate_requires_host_and_both_runtime_dlls() {
        let root = tempfile::tempdir().unwrap();
        let host = root.path().join("sagascript-engine-host-ort.exe");
        assert!(!windows_runtime_complete(&host));
        std::fs::write(&host, b"x").unwrap();
        assert!(!windows_runtime_complete(&host));
        std::fs::write(root.path().join("onnxruntime.dll"), b"x").unwrap();
        assert!(!windows_runtime_complete(&host));
        std::fs::write(root.path().join("onnxruntime_providers_shared.dll"), b"x").unwrap();
        assert!(windows_runtime_complete(&host));
        std::fs::remove_file(root.path().join("onnxruntime.dll")).unwrap();
        assert!(!windows_runtime_complete(&host));
    }

    #[test]
    fn compute_units_default_per_platform() {
        assert_eq!(default_compute_units(false), "ane");
        assert_eq!(default_compute_units(true), "cpu");
    }

    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    #[test]
    fn unsupported_hosts_report_unsupported() {
        assert!(!runtime_supported_on_this_os());
    }

    #[test]
    fn idle_policy_shuts_down_after_twice_the_unload_time() {
        assert_eq!(idle_policy(0), (None, None));
        assert_eq!(
            idle_policy(10),
            (
                Some(Duration::from_secs(600)),
                Some(Duration::from_secs(1200))
            )
        );
    }

    fn pianissimo_settings(prewarm: EnginePrewarm) -> Settings {
        let mut settings = Settings {
            language: crate::models::Language::Swedish,
            engine_prewarm: prewarm,
            ..Default::default()
        };
        settings
            .set_profile_model_gated(
                "default",
                crate::settings::FileModelPreference::Pianissimo(PianissimoModel::Swedish),
                true,
            )
            .unwrap();
        settings
    }

    fn whisper_settings(prewarm: EnginePrewarm) -> Settings {
        let mut settings = Settings {
            language: crate::models::Language::Swedish,
            engine_prewarm: prewarm,
            ..Default::default()
        };
        settings
            .set_profile_model_gated(
                "default",
                crate::settings::FileModelPreference::Whisper(
                    crate::models::WhisperModel::KbWhisperMedium,
                ),
                true,
            )
            .unwrap();
        settings
    }

    #[test]
    fn warm_triggers_follow_prewarm_mode_and_pianissimo_use() {
        let on_start = pianissimo_settings(EnginePrewarm::OnAppStart);
        assert!(on_start.any_profile_uses_pianissimo());
        for trigger in [
            WarmTrigger::AppStart,
            WarmTrigger::Wake,
            WarmTrigger::ProfileChange,
            WarmTrigger::KeyDown,
        ] {
            assert!(warm_wanted(&on_start, trigger, None), "{trigger:?}");
        }
        let on_key = pianissimo_settings(EnginePrewarm::OnKeyDown);
        assert!(warm_wanted(&on_key, WarmTrigger::KeyDown, None));
        for trigger in [
            WarmTrigger::AppStart,
            WarmTrigger::Wake,
            WarmTrigger::ProfileChange,
        ] {
            assert!(!warm_wanted(&on_key, trigger, None), "{trigger:?}");
        }
        let off = pianissimo_settings(EnginePrewarm::Off);
        for trigger in [
            WarmTrigger::AppStart,
            WarmTrigger::Wake,
            WarmTrigger::ProfileChange,
            WarmTrigger::KeyDown,
        ] {
            assert!(!warm_wanted(&off, trigger, None), "{trigger:?}");
        }
    }

    #[test]
    fn prewarm_off_never_calls_the_warm_hook_for_any_trigger() {
        let off = pianissimo_settings(EnginePrewarm::Off);
        for trigger in [
            WarmTrigger::AppStart,
            WarmTrigger::Wake,
            WarmTrigger::ProfileChange,
            WarmTrigger::KeyDown,
        ] {
            assert!(
                !warm_on(&off, trigger, None, |_, _| panic!(
                    "{trigger:?} must not warm when off"
                )),
                "{trigger:?}"
            );
        }
    }

    #[test]
    fn a_warm_claim_is_exclusive_and_released_on_drop() {
        let flag = AtomicBool::new(false);
        let first = WarmClaim::try_claim(&flag).expect("free");
        assert!(
            WarmClaim::try_claim(&flag).is_none(),
            "one warm-up at a time"
        );
        drop(first);
        assert!(WarmClaim::try_claim(&flag).is_some(), "free again");
    }

    #[test]
    fn warm_timings_display_marks_phases_that_did_not_run() {
        let timings = WarmTimings {
            verify_ms: Some(12),
            host_start_ms: None,
            load_ms: Some(830),
            canary_ms: None,
        };
        assert_eq!(
            timings.to_string(),
            "verify_ms=12 host_start_ms=- load_ms=830 canary_ms=-"
        );
    }

    #[test]
    fn warm_triggers_do_nothing_without_a_pianissimo_profile() {
        let settings = whisper_settings(EnginePrewarm::OnAppStart);
        assert!(!settings.any_profile_uses_pianissimo());
        for trigger in [
            WarmTrigger::AppStart,
            WarmTrigger::Wake,
            WarmTrigger::ProfileChange,
            WarmTrigger::KeyDown,
        ] {
            assert!(!warm_wanted(&settings, trigger, None), "{trigger:?}");
        }
    }

    #[test]
    fn wake_and_key_down_call_the_injected_warm_hook_with_their_reason() {
        let settings = pianissimo_settings(EnginePrewarm::OnAppStart);
        assert!(settings.any_profile_uses_pianissimo());
        let calls = std::cell::RefCell::new(Vec::new());
        assert!(warm_on(&settings, WarmTrigger::Wake, None, |r, _| calls
            .borrow_mut()
            .push(r)));
        assert!(warm_on(
            &settings,
            WarmTrigger::KeyDown,
            Some("default"),
            |r, _| calls.borrow_mut().push(r)
        ));
        assert_eq!(*calls.borrow(), vec!["wake", "key_down"]);
        let off = pianissimo_settings(EnginePrewarm::Off);
        assert!(!warm_on(&off, WarmTrigger::Wake, None, |_, _| panic!(
            "must not warm when off"
        )));
    }

    #[test]
    fn switching_a_profile_to_pianissimo_warms_but_other_changes_do_not() {
        let before = whisper_settings(EnginePrewarm::OnAppStart);
        let after = pianissimo_settings(EnginePrewarm::OnAppStart);
        assert!(after.any_profile_uses_pianissimo() && !before.any_profile_uses_pianissimo());
        assert!(profile_change_needs_warm(&before, &after));
        // Already on Pianissimo: an unrelated edit does not re-warm.
        assert!(!profile_change_needs_warm(&after, &after.clone()));
        // Switching away does not warm.
        assert!(!profile_change_needs_warm(&after, &before));
        // Turning pre-warm on while a profile is on Pianissimo warms once.
        let mut was_off = after.clone();
        was_off.engine_prewarm = EnginePrewarm::Off;
        assert!(profile_change_needs_warm(&was_off, &after));
        // With pre-warm off nothing warms.
        assert!(!profile_change_needs_warm(&before, &was_off));
    }

    #[test]
    fn the_warm_decision_asks_the_gate_it_is_given() {
        let selected = pianissimo_settings(EnginePrewarm::OnAppStart);
        let mut demoted = selected.clone();
        assert!(demoted.demote_unsupported_pianissimo(false));
        let other = whisper_settings(EnginePrewarm::OnAppStart);

        // A host that cannot run it: a demoted copy never wants the engine, and
        // a pair of demoted copies is no change; the file's selection set
        // against the demoted copy would be one.
        assert!(!warm_wanted_gated(
            &demoted,
            WarmTrigger::ProfileChange,
            None,
            false
        ));
        assert!(!profile_change_needs_warm_gated(
            &demoted,
            &demoted.clone(),
            false
        ));
        assert!(!profile_change_needs_warm_gated(&other, &demoted, false));
        assert!(profile_change_needs_warm_gated(&demoted, &selected, false));
        // A host that can: Auto for a Swedish profile is Pianissimo there.
        assert!(warm_wanted_gated(
            &demoted,
            WarmTrigger::ProfileChange,
            None,
            true
        ));
        assert!(!profile_change_needs_warm_gated(
            &demoted,
            &demoted.clone(),
            true
        ));
        // The ungated functions ask this machine and decide the same way.
        let supported = runtime_supported_on_this_os();
        assert_eq!(
            profile_change_needs_warm(&other, &selected),
            profile_change_needs_warm_gated(&other, &selected, supported)
        );
    }

    #[test]
    fn each_pianissimo_model_has_its_own_client_slot() {
        // A request for one model must never shut down the other's host (and
        // the job running on it): their clients live in different slots.
        assert!(!std::ptr::eq(
            shared_slot(PianissimoModel::Swedish),
            shared_slot(PianissimoModel::Danish)
        ));
    }

    /// Settings with the Swedish default profile on Swedish Pianissimo and a
    /// Danish profile on `danish`.
    fn swedish_and_danish(danish: crate::settings::FileModelPreference) -> Settings {
        let mut settings = pianissimo_settings(EnginePrewarm::OnAppStart);
        let mut profile = crate::settings::HotkeyProfile::legacy_default(
            "Super+D".into(),
            crate::models::Language::Danish,
        );
        profile.id = "danish".into();
        settings.hotkey_profiles = settings.resolved_hotkey_profiles();
        settings.hotkey_profiles.push(profile);
        settings
            .set_profile_model_gated("danish", danish, true)
            .unwrap();
        settings
    }

    #[test]
    fn a_profile_change_warms_the_model_that_was_added() {
        use crate::settings::FileModelPreference;
        let before = swedish_and_danish(FileModelPreference::Whisper(
            crate::models::WhisperModel::Small,
        ));
        let after = swedish_and_danish(FileModelPreference::Pianissimo(PianissimoModel::Danish));
        // The default profile is Swedish, but the change is the Danish model.
        assert_eq!(
            profile_change_warm_model_gated(&before, &after, true),
            Some(PianissimoModel::Danish)
        );
        assert_eq!(profile_change_warm_model_gated(&after, &after, true), None);
        assert_eq!(profile_change_warm_model_gated(&after, &before, true), None);
        // Key-down on the Danish profile warms the Danish model.
        assert_eq!(
            warm_model_gated(&after, WarmTrigger::KeyDown, Some("danish"), true),
            Some(PianissimoModel::Danish)
        );
        assert_eq!(
            warm_model_gated(&after, WarmTrigger::KeyDown, Some("default"), true),
            Some(PianissimoModel::Swedish)
        );
    }

    #[test]
    fn model_unloads_when_no_profile_uses_pianissimo_even_with_prewarm_off() {
        for prewarm in [
            EnginePrewarm::Off,
            EnginePrewarm::OnAppStart,
            EnginePrewarm::OnKeyDown,
        ] {
            for model in PianissimoModel::ALL {
                assert!(
                    should_unload_when_unused(&whisper_settings(prewarm), model),
                    "{prewarm:?}"
                );
            }
            // The Swedish profile keeps the Swedish model, not the Danish one.
            assert!(
                !should_unload_when_unused(&pianissimo_settings(prewarm), PianissimoModel::Swedish),
                "{prewarm:?}"
            );
            assert!(
                should_unload_when_unused(&pianissimo_settings(prewarm), PianissimoModel::Danish),
                "{prewarm:?}"
            );
        }
        // Nothing created yet: nothing to unload, and it never starts anything.
        assert!(unload_if_unused(&whisper_settings(EnginePrewarm::Off)).is_empty());
    }

    #[test]
    fn only_critical_memory_pressure_unloads_the_engine() {
        // Regression (SAGA-578): `warning` used to unload an idle model.
        assert_eq!(
            MemoryPressure::from_dispatch_flags(0x2),
            Some(MemoryPressure::Warning)
        );
        assert_eq!(
            MemoryPressure::from_dispatch_flags(0x4),
            Some(MemoryPressure::Critical)
        );
        assert_eq!(
            MemoryPressure::from_dispatch_flags(0x6),
            Some(MemoryPressure::Critical)
        );
        assert_eq!(MemoryPressure::from_dispatch_flags(0x0), None);
        assert!(!MemoryPressure::Warning.unloads_idle_engine());
        assert!(MemoryPressure::Critical.unloads_idle_engine());
        let outcome = handle_memory_pressure(MemoryPressure::Warning);
        assert!(outcome.unloaded.is_empty());
        assert_eq!(outcome.level.as_str(), "warning");
    }

    #[test]
    fn pressure_cooldown_holds_back_only_a_wake_load() {
        let now = Instant::now();
        let recent = Some(now);
        assert!(warm_in_pressure_cooldown(
            "wake",
            recent,
            now + Duration::from_secs(10)
        ));
        // Key-down is followed by a dictation that loads anyway (#397).
        assert!(!warm_in_pressure_cooldown(
            "key_down",
            recent,
            now + Duration::from_secs(10)
        ));
        assert!(!warm_in_pressure_cooldown("app_start", recent, now));
        assert!(!warm_in_pressure_cooldown("profile_change", recent, now));
        assert!(!warm_in_pressure_cooldown(
            "wake",
            recent,
            now + PRESSURE_WARM_COOLDOWN
        ));
        assert!(!warm_in_pressure_cooldown("wake", None, now));
    }

    #[test]
    fn load_state_payload_is_cached_tagged_and_generic() {
        let _guard = LOAD_TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        reset_last_load_for_test();
        assert_eq!(current_load_state_payload()["state"], "unknown");
        forward_load_event(LoadEvent::Started);
        let p = current_load_state_payload();
        assert_eq!(
            (p["state"].as_str(), p["source"].as_str()),
            (Some("loading"), Some("request"))
        );
        forward_load_event(LoadEvent::Failed("/Users/x/secret/path: boom".into()));
        let p = current_load_state_payload();
        assert_eq!(p["state"], "failed");
        assert_eq!(p["message"], GENERIC_LOAD_FAILURE);
        assert!(!p.to_string().contains("secret"), "{p}");
        forward_load_event(LoadEvent::Cancelled);
        assert_eq!(current_load_state_payload()["state"], "unknown");
        forward_load_event(LoadEvent::Ready { load_ms: 42 });
        assert_eq!(current_load_state_payload()["loadMs"], 42);
        // Warm-thread loads are tagged as warm.
        std::thread::spawn(|| {
            LOAD_SOURCE.with(|source| source.set(LoadSource::Warm));
            forward_load_event(LoadEvent::Failed("x".into()));
        })
        .join()
        .unwrap();
        let p = current_load_state_payload();
        assert_eq!(
            (p["state"].as_str(), p["source"].as_str()),
            (Some("failed"), Some("warm"))
        );
        reset_last_load_for_test();
    }

    static LOAD_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn app_layout(root: &Path) -> (PathBuf, PathBuf) {
        let contents = root.join("Sagascript.app/Contents");
        let host_dir = contents.join("Resources/EngineHost");
        let app_executable = contents.join("MacOS/sagascript");
        std::fs::create_dir_all(&host_dir).unwrap();
        std::fs::create_dir_all(app_executable.parent().unwrap()).unwrap();
        let host = host_dir.join("sagascript-engine-host");
        std::fs::write(&host, b"").unwrap();
        std::fs::write(&app_executable, b"").unwrap();
        (host, app_executable)
    }

    #[test]
    fn bundled_host_resolves_relative_to_app_executable() {
        let root = tempfile::tempdir().unwrap();
        let (host, app_executable) = app_layout(root.path());
        assert_eq!(
            bundled_macos_host(&app_executable).unwrap(),
            host.canonicalize().unwrap()
        );
    }

    #[test]
    fn bundled_host_is_none_when_missing() {
        let root = tempfile::tempdir().unwrap();
        let (host, app_executable) = app_layout(root.path());
        std::fs::remove_file(host).unwrap();
        assert!(bundled_macos_host(&app_executable).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn bundled_host_resolves_from_cli_symlink_outside_app_bundle() {
        let root = tempfile::tempdir().unwrap();
        let (host, app_executable) = app_layout(root.path());
        let cli_dir = root.path().join("usr-local-bin");
        std::fs::create_dir_all(&cli_dir).unwrap();
        let cli_symlink = cli_dir.join("sagascript");
        std::os::unix::fs::symlink(&app_executable, &cli_symlink).unwrap();

        assert_eq!(
            bundled_macos_host(&cli_symlink).unwrap(),
            host.canonicalize().unwrap()
        );
    }

    #[test]
    fn env_override_wins_over_bundle_and_empty_env_is_ignored() {
        let root = tempfile::tempdir().unwrap();
        let (host, app_executable) = app_layout(root.path());
        assert_eq!(
            resolve_host_for(false, Some("/dev/host".into()), Some(&app_executable)),
            Some(PathBuf::from("/dev/host"))
        );
        assert_eq!(
            resolve_host_for(false, Some("".into()), Some(&app_executable)).unwrap(),
            host.canonicalize().unwrap()
        );
        assert_eq!(
            resolve_host_for(false, None, Some(&root.path().join("nope"))),
            None
        );
        assert_eq!(resolve_host_for(false, None, None), None);
    }
}
