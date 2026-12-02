//! `sagascript engine ...`: inspect and exercise the Pianissimo engine host.
//!
//! `status` reports what would run, `doctor` runs the full chain (resolve host,
//! hello, load, transcribe one second of silence) and fails loudly, `warm`
//! loads the model and holds it (benchmarks, signed-build smoke tests).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use clap::{Args, Subcommand};
use sagascript_core::error::DictationError;
use sagascript_core::models::PianissimoModel;
use sagascript_core::path_scrub::scrub_paths;
use sagascript_core::transcription::engine_host::{
    pipeline, CancelToken, EngineHostClient, EngineHostConfig, EngineHostError, ErrorCode,
    WarmResult,
};
use sagascript_core::transcription::pianissimo_backend::{self, WarmTimings};
use sagascript_core::transcription::pianissimo_model;
use serde_json::{json, Value};

use crate::exit::CliError;
use crate::output::{errln, ignore_closed, outln, Out, WriteError};

#[derive(Args)]
pub struct EngineArgs {
    #[command(subcommand)]
    pub action: EngineAction,
}

#[derive(Subcommand)]
pub enum EngineAction {
    /// Show the engine host, protocol and Pianissimo model state
    #[command(
        long_about = "\
Show which engine host would run Pianissimo (path and where it was found), the \
host's own build identity from its protocol handshake, the protocol version, and \
whether the model is installed and verified. The host is started only to \
read its identity and is stopped again; no model is loaded.

Pianissimo requires macOS 14+ on Apple Silicon or Windows on ARM (Snapdragon); on other systems the \
report says so and exits zero.

The host is found in the copy bundled with the app (Sagascript.app, or engine-host\\ beside the Windows executable). Development builds \
(debug, or built with the `dev-overrides` feature) also honor \
SAGASCRIPT_ENGINE_HOST and SAGASCRIPT_PIANISSIMO_MODEL_DIR or \
SAGASCRIPT_PIANISSIMO_DA_MODEL_DIR (an existing model directory instead of the \
downloaded one); release builds ignore them.",
        after_long_help = "EXAMPLES:\n  sagascript engine status\n  sagascript engine status --json --model pianissimo-da"
    )]
    Status {
        /// Machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
        /// Pianissimo model to report on (pianissimo-sv, pianissimo-da, pianissimo-no)
        #[arg(long, value_name = "ID", default_value = "pianissimo-sv", value_parser = parse_pianissimo)]
        model: PianissimoModel,
    },
    /// Check that the engine works end to end
    #[command(
        long_about = "\
Run the full engine chain and report each step: platform gate, host lookup, \
model presence and verification, host start and handshake, model load, and a \
one-second silence transcription. Exits non-zero on the first failing step \
(after printing the report).

--verify-model ignores cached verification stamps and re-hashes every model \
file (slow on first run of a fresh install; use it after suspected corruption).

It also removes the PCM temp dirs that killed processes left behind (the sweep \
the app runs at startup) and reports how many it removed and how many are in use \
(`pcm_sweep` in the JSON output). The sweep never fails the check.",
        after_long_help = "EXAMPLES:\n  sagascript engine doctor\n  sagascript engine doctor --json --verify-model"
    )]
    Doctor {
        /// Machine-readable JSON on stdout
        #[arg(long)]
        json: bool,
        /// Re-hash all model files instead of trusting verification stamps
        #[arg(long)]
        verify_model: bool,
        /// Pianissimo model to check (pianissimo-sv, pianissimo-da, pianissimo-no)
        #[arg(long, value_name = "ID", default_value = "pianissimo-sv", value_parser = parse_pianissimo)]
        model: PianissimoModel,
    },
    /// Load the model and hold the engine warm
    #[command(
        long_about = "\
Start the engine host, load the Pianissimo model and keep it loaded until \
Ctrl+C or --seconds elapse. Idle unloading is disabled while holding. Useful for \
benchmarking warm latency or smoke-testing a signed build.

After the load it runs one canary prediction, as the app does on push-to-talk \
key-down, and prints its time. --canary-every repeats it while holding: a canary \
that takes seconds instead of milliseconds means macOS had evicted the model's \
Neural Engine program and the canary recompiled it (#397). A canary still \
running when --seconds elapse is waited for (it may be recompiling); a failed \
canary makes the command exit non-zero once the hold ends.",
        after_long_help = "EXAMPLES:\n  sagascript engine warm --seconds 30\n  sagascript engine warm --model pianissimo-da --seconds 30\n  sagascript engine warm --seconds 3600 --canary-every 300"
    )]
    Warm {
        /// Stop after this many seconds (default: until Ctrl+C)
        #[arg(long, value_name = "N")]
        seconds: Option<u64>,
        /// While holding, run a canary prediction every N seconds and print its time
        #[arg(long, value_name = "N", value_parser = clap::value_parser!(u64).range(1..))]
        canary_every: Option<u64>,
        /// Pianissimo model to load (pianissimo-sv, pianissimo-da, pianissimo-no)
        #[arg(long, value_name = "ID", default_value = "pianissimo-sv", value_parser = parse_pianissimo)]
        model: PianissimoModel,
    },
}

/// `--model` of the engine commands: a Pianissimo model id.
fn parse_pianissimo(id: &str) -> Result<PianissimoModel, String> {
    PianissimoModel::from_id(id).ok_or_else(|| {
        let ids: Vec<&str> = PianissimoModel::ALL
            .iter()
            .map(|model| model.id())
            .collect();
        format!(
            "unknown Pianissimo model '{id}' (expected {})",
            ids.join(", ")
        )
    })
}

pub fn run(args: EngineArgs, out: &Out) -> Result<(), CliError> {
    match args.action {
        EngineAction::Status { json, model } => {
            let probe = Probe::detect(model);
            let report = status_report(&probe);
            print_status(&report, json, out)?;
            Ok(())
        }
        EngineAction::Doctor {
            json,
            verify_model,
            model,
        } => {
            let probe = Probe::detect(model);
            doctor(&probe, verify_model, json, out)
        }
        EngineAction::Warm {
            seconds,
            canary_every,
            model,
        } => Ok(warm(seconds, canary_every, model, out)?),
    }
}

/// Runs the doctor and prints its report. A failing step is a failed check
/// (exit 3) after the full report.
fn doctor(probe: &Probe, verify_model: bool, json: bool, out: &Out) -> Result<(), CliError> {
    let report = doctor_report(probe, verify_model);
    // The verdict does not depend on a reader: a closed stdout keeps exit 3.
    ignore_closed(print_doctor(&report, json, out))?;
    if report.ok {
        Ok(())
    } else {
        Err(CliError::CheckFailed(DictationError::TranscriptionFailed(
            format!(
                "engine doctor failed at step '{}'",
                report.failed_step.as_deref().unwrap_or("unknown")
            ),
        )))
    }
}

// ---- inputs (injectable for tests) ----------------------------------------

/// Everything `status` and `doctor` learn from the environment, so tests can
/// substitute a fake host and skip the platform gate.
pub struct Probe {
    pub supported: bool,
    pub os: String,
    pub arch: String,
    pub host: Option<(PathBuf, &'static str)>,
    pub model: PianissimoModel,
    pub model_id: String,
    pub model_dir: PathBuf,
    pub model_overridden: bool,
    pub model_installed: bool,
    /// Config used to start the host (`None` when the prechecks fail).
    pub config: Option<EngineHostConfig>,
    pub verify: fn(force: bool) -> Result<(), DictationError>,
}

impl Probe {
    pub fn detect(model: PianissimoModel) -> Self {
        let host = pianissimo_backend::resolve_host().map(|path| {
            let source = if std::env::var_os(pianissimo_backend::ENGINE_HOST_ENV)
                .is_some_and(|value| !value.is_empty())
            {
                "env"
            } else {
                "bundled"
            };
            (path, source)
        });
        let config = host.as_ref().map(|(path, _)| {
            pianissimo_backend::config_for_host(
                path.clone(),
                &sagascript_core::machine::load(),
                model,
            )
        });
        Self {
            supported: pianissimo_backend::runtime_supported_on_this_os(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            host,
            model,
            model_id: pianissimo_model::model_id(model),
            model_dir: pianissimo_model::model_dir(model),
            model_overridden: pianissimo_model::is_overridden(model),
            model_installed: pianissimo_model::is_downloaded(model),
            config,
            verify: match model {
                PianissimoModel::Swedish => |force| verify_model(PianissimoModel::Swedish, force),
                PianissimoModel::Danish => |force| verify_model(PianissimoModel::Danish, force),
                PianissimoModel::Norwegian => {
                    |force| verify_model(PianissimoModel::Norwegian, force)
                }
            },
        }
    }
}

fn verify_model(model: PianissimoModel, force: bool) -> Result<(), DictationError> {
    if force {
        pianissimo_model::verify_downloaded_forced(model)
    } else {
        pianissimo_model::verify_downloaded(model)
    }
}

fn build_identity() -> Value {
    json!({
        "version": env!("CARGO_PKG_VERSION"),
        "git": crate::GIT_HASH,
        "built": env!("SAGASCRIPT_CLI_BUILD_DATE"),
    })
}

fn quiet(config: &EngineHostConfig) -> EngineHostClient {
    let mut config = config.clone();
    config.idle_unload = None;
    config.idle_shutdown = None;
    EngineHostClient::new(config)
}

// ---- status ---------------------------------------------------------------

pub fn status_report(probe: &Probe) -> Value {
    let requirement = sagascript_core::models::PIANISSIMO_UNSUPPORTED_MESSAGE;
    let mut host = json!({
        "path": probe.host.as_ref().map(|(p, _)| p.display().to_string()),
        "source": probe.host.as_ref().map_or("none", |(_, s)| *s),
        "exists": probe.host.as_ref().is_some_and(|(p, _)| p.is_file()),
        "hello": Value::Null,
        "error": Value::Null,
    });
    if probe.supported {
        match (&probe.host, &probe.config) {
            (Some((path, _)), Some(config)) if path.is_file() => {
                let client = quiet(config);
                match client.connect() {
                    Ok(snapshot) => {
                        host["hello"] = json!({
                            "name": snapshot.host.as_ref().map(|h| h.name.clone()),
                            "version": snapshot.host.as_ref().map(|h| h.version.clone()),
                            "git_sha": snapshot.host.as_ref().and_then(|h| h.git_sha.clone()),
                            "engine": snapshot.host.as_ref().map(|h| h.engine.clone()),
                            "engine_version": snapshot.host.as_ref().map(|h| h.engine_version.clone()),
                            "pid": snapshot.pid,
                            "capabilities": snapshot.capabilities.as_ref().map(|c| json!({
                                "sample_rate": c.sample_rate,
                                "max_window_s": c.max_window_s,
                                "preferred_window_s": c.preferred_window_s,
                                "preferred_overlap_s": c.preferred_overlap_s,
                                "max_in_flight": c.max_in_flight,
                                "compute_units": c.compute_units,
                                "min_macos": c.min_macos,
                            })),
                        });
                    }
                    Err(error) => host["error"] = json!(error.to_string()),
                }
                client.shutdown();
            }
            (Some((path, _)), _) if !path.is_file() => {
                host["error"] = json!(format!("host binary not found at {}", path.display()));
            }
            (None, _) => {
                host["error"] = json!(format!(
                    "no engine host: not bundled and {} is not set",
                    pianissimo_backend::ENGINE_HOST_ENV
                ));
            }
            _ => {}
        }
    }

    let verified: Value = if probe.model_installed {
        match (probe.verify)(false) {
            Ok(()) => json!(true),
            Err(error) => json!({ "error": error.to_string() }),
        }
    } else {
        Value::Null
    };
    json!({
        "supported": probe.supported,
        "requirement": requirement,
        "os": probe.os,
        "arch": probe.arch,
        "cli_build": build_identity(),
        "protocol": sagascript_core::transcription::engine_host::protocol::PROTOCOL_VERSION,
        "host": host,
        "model": {
            "id": probe.model_id,
            "dir": probe.model_dir.display().to_string(),
            "overridden": probe.model_overridden,
            "installed": probe.model_installed,
            "verified": verified,
        },
    })
}

fn print_status(report: &Value, json: bool, out: &Out) -> Result<(), WriteError> {
    if json {
        return out.json(report);
    }
    let text = |v: &Value| v.as_str().unwrap_or("-").to_string();
    outln!(
        out,
        "Engine (Pianissimo, {})",
        if cfg!(windows) {
            "ONNX Runtime"
        } else {
            "Core ML"
        }
    )?;
    if report["supported"] == true {
        outln!(
            out,
            "  Platform:    supported ({} {})",
            text(&report["os"]),
            text(&report["arch"])
        )?;
    } else {
        outln!(
            out,
            "  Platform:    NOT supported on {} {} ({})",
            text(&report["os"]),
            text(&report["arch"]),
            text(&report["requirement"])
        )?;
    }
    let build = &report["cli_build"];
    outln!(
        out,
        "  CLI build:   {} (git {}, built {})",
        text(&build["version"]),
        text(&build["git"]),
        text(&build["built"])
    )?;
    outln!(out, "  Protocol:    {}", report["protocol"])?;
    let host = &report["host"];
    outln!(
        out,
        "  Host:        {} (source: {})",
        text(&host["path"]),
        text(&host["source"])
    )?;
    if let Some(hello) = host["hello"].as_object().filter(|h| !h.is_empty()) {
        outln!(
            out,
            "  Host build:  {} {} git {} engine {} {}",
            hello["name"].as_str().unwrap_or("-"),
            hello["version"].as_str().unwrap_or("-"),
            hello["git_sha"].as_str().unwrap_or("-"),
            hello["engine"].as_str().unwrap_or("-"),
            hello["engine_version"].as_str().unwrap_or("")
        )?;
    }
    if let Some(error) = host["error"].as_str() {
        outln!(out, "  Host error:  {error}")?;
    }
    let model = &report["model"];
    let state = match (&model["installed"], &model["verified"]) {
        (Value::Bool(false), _) => "not installed".to_string(),
        (_, Value::Bool(true)) => "installed, verified".to_string(),
        (_, other) => format!("installed, verification FAILED: {other}"),
    };
    outln!(out, "  Model:       {} {}", text(&model["id"]), state)?;
    outln!(out, "  Model dir:   {}", text(&model["dir"]))
}

// ---- doctor ---------------------------------------------------------------

pub struct DoctorReport {
    pub ok: bool,
    pub failed_step: Option<String>,
    pub steps: Vec<Value>,
    /// The stale PCM temp dir sweep (see [`pcm_sweep_report`]); not a step,
    /// because it never fails the check.
    pub pcm_sweep: Value,
}

impl DoctorReport {
    fn to_json(&self) -> Value {
        json!({
            "ok": self.ok,
            "failed_step": self.failed_step,
            "steps": self.steps,
            "pcm_sweep": self.pcm_sweep,
        })
    }
}

pub fn doctor_report(probe: &Probe, verify_model: bool) -> DoctorReport {
    let pcm_sweep = pcm_sweep_report(&pcm_temp_dir(probe));
    DoctorReport {
        pcm_sweep,
        ..doctor_steps(probe, verify_model)
    }
}

/// Where this engine configuration writes its PCM temp dirs.
fn pcm_temp_dir(probe: &Probe) -> PathBuf {
    probe
        .config
        .as_ref()
        .and_then(|config| config.temp_dir.clone())
        .unwrap_or_else(std::env::temp_dir)
}

/// Remove the PCM temp dirs that killed processes left behind in `dir` (the
/// sweep the app runs at startup) and report the counts.
fn pcm_sweep_report(dir: &Path) -> Value {
    match pipeline::sweep_stale_pcm_dirs(dir) {
        Ok(sweep) => json!({
            "dir": dir.display().to_string(),
            "removed": sweep.removed,
            "kept": sweep.kept,
        }),
        Err(error) => json!({
            "dir": dir.display().to_string(),
            "error": error.to_string(),
        }),
    }
}

/// One text line (with its newline) for the sweep, or nothing.
fn pcm_sweep_line(sweep: &Value) -> String {
    let dir = sweep["dir"].as_str().unwrap_or("-");
    if let Some(error) = sweep["error"].as_str() {
        format!("PCM temp dirs in {dir}: sweep failed: {error}\n")
    } else if let (Some(removed), Some(kept)) = (sweep["removed"].as_u64(), sweep["kept"].as_u64())
    {
        format!(
            "PCM temp dirs in {dir}: removed {removed} left behind by killed processes, {kept} in use\n"
        )
    } else {
        String::new()
    }
}

fn doctor_steps(probe: &Probe, verify_model: bool) -> DoctorReport {
    let mut steps: Vec<Value> = Vec::new();
    let mut failed: Option<String> = None;
    let mut step = |name: &str, started: Instant, result: Result<String, String>| {
        let (ok, detail) = match result {
            Ok(detail) => (true, detail),
            Err(detail) => (false, detail),
        };
        steps.push(json!({
            "step": name,
            "ok": ok,
            "detail": detail,
            "ms": started.elapsed().as_millis() as u64,
        }));
        if !ok && failed.is_none() {
            failed = Some(name.to_string());
        }
        ok
    };

    let t = Instant::now();
    let supported = probe.supported;
    if !step(
        "platform",
        t,
        if supported {
            Ok(format!("{} {}", probe.os, probe.arch))
        } else {
            Err(format!(
                "{} ({} {})",
                sagascript_core::models::PIANISSIMO_UNSUPPORTED_MESSAGE,
                probe.os,
                probe.arch
            ))
        },
    ) {
        return finish(steps, failed);
    }

    let t = Instant::now();
    let host_ok = match &probe.host {
        Some((path, source)) if path.is_file() => Ok(format!("{} ({source})", path.display())),
        Some((path, _)) => Err(format!("host binary not found at {}", path.display())),
        None => Err(format!(
            "no engine host: not bundled and {} is not set",
            pianissimo_backend::ENGINE_HOST_ENV
        )),
    };
    if !step("host", t, host_ok) {
        return finish(steps, failed);
    }

    let t = Instant::now();
    let installed = if probe.model_installed {
        Ok(probe.model_dir.display().to_string())
    } else {
        Err(format!(
            "model {} is not installed. Run: sagascript download-model {}",
            probe.model_id,
            probe.model.id()
        ))
    };
    if !step("model_installed", t, installed) {
        return finish(steps, failed);
    }

    let t = Instant::now();
    let verified = (probe.verify)(verify_model)
        .map(|()| {
            if verify_model {
                "all files re-hashed".into()
            } else {
                "verified".to_string()
            }
        })
        .map_err(|e| e.to_string());
    if !step("model_verified", t, verified) {
        return finish(steps, failed);
    }

    let Some(config) = &probe.config else {
        let t = Instant::now();
        step(
            "host_start",
            t,
            Err("engine configuration is unavailable".into()),
        );
        return finish(steps, failed);
    };
    let client = quiet(config);

    let t = Instant::now();
    let started = client.connect();
    let started_detail = started
        .as_ref()
        .map(|snapshot| {
            let host = snapshot.host.as_ref();
            format!(
                "{} {} git {} engine {}",
                host.map_or("-", |h| h.name.as_str()),
                host.map_or("-", |h| h.version.as_str()),
                host.and_then(|h| h.git_sha.as_deref()).unwrap_or("-"),
                host.map_or("-", |h| h.engine.as_str()),
            )
        })
        .map_err(|e| e.to_string());
    if !step("host_start", t, started_detail) {
        client.shutdown();
        return finish(steps, failed);
    }

    let t = Instant::now();
    let loaded = client
        .warm()
        .map(|_| {
            client
                .snapshot()
                .last_load
                .map_or("loaded".to_string(), |l| {
                    let backend = l
                        .backend
                        .as_deref()
                        .map_or(String::new(), |b| format!(", backend: {b}"));
                    format!("load {} ms (compiled: {}{backend})", l.load_ms, l.compiled)
                })
        })
        .map_err(|e| e.to_string());
    if !step("model_load", t, loaded) {
        client.shutdown();
        return finish(steps, failed);
    }

    let t = Instant::now();
    let silence = vec![0.0_f32; 16_000];
    let transcribed = client
        .transcribe_file_samples(&silence, &CancelToken::new(), None)
        .map(|r| {
            format!(
                "1 s of silence -> {} chars, {} window(s)",
                r.text.chars().count(),
                r.windows.len()
            )
        })
        .map_err(|e| e.to_string());
    step("transcribe", t, transcribed);

    client.shutdown();
    finish(steps, failed)
}

fn finish(steps: Vec<Value>, failed: Option<String>) -> DoctorReport {
    DoctorReport {
        ok: failed.is_none(),
        failed_step: failed,
        steps,
        pcm_sweep: Value::Null,
    }
}

fn print_doctor(report: &DoctorReport, json: bool, out: &Out) -> Result<(), WriteError> {
    if json {
        return out.json(&report.to_json());
    }
    for step in &report.steps {
        outln!(
            out,
            "[{}] {:<15} {} ({} ms)",
            if step["ok"] == true { " ok " } else { "FAIL" },
            step["step"].as_str().unwrap_or("?"),
            step["detail"].as_str().unwrap_or(""),
            step["ms"]
        )?;
    }
    outln!(
        out,
        "{}{}",
        pcm_sweep_line(&report.pcm_sweep),
        if report.ok {
            "Engine OK."
        } else {
            "Engine check FAILED."
        }
    )
}

// ---- warm -----------------------------------------------------------------

/// One line for a `warm` canary result (or why there was none), and whether
/// the canary failed. A host that predates `warm` is not a failure.
fn canary_report(result: &Result<WarmResult, EngineHostError>) -> (String, bool) {
    match result {
        Ok(WarmResult {
            ran: true,
            canary_ms,
            probable_recompile,
            ..
        }) => (
            format!(
                "Canary {} ms{}",
                canary_ms.unwrap_or_default(),
                if *probable_recompile == Some(true) {
                    " (probable Neural Engine recompile)"
                } else {
                    ""
                }
            ),
            false,
        ),
        Ok(WarmResult { skipped, .. }) => (
            format!("Canary skipped: {}", skipped.as_deref().unwrap_or("?")),
            false,
        ),
        Err(EngineHostError::Remote {
            code: ErrorCode::Unsupported,
            ..
        }) => (
            "Canary not supported by this engine host".to_string(),
            false,
        ),
        Err(error) => (
            format!("Canary failed: {}", scrub_paths(&error.to_string())),
            true,
        ),
    }
}

/// One line per warm phase, named like the `engine doctor` steps; a phase that
/// did not run says so. The canary is reported on its own line by `run_canary`.
fn warm_phase_lines(timings: &WarmTimings) -> Vec<String> {
    let line = |name: &str, ms: Option<u64>| match ms {
        Some(ms) => format!("  {name}: {ms} ms"),
        None => format!("  {name}: skipped"),
    };
    vec![
        line("model_verified", timings.verify_ms),
        line("host_start", timings.host_start_ms),
        line("model_load", timings.load_ms),
    ]
}

/// Runs one canary and returns its line, counting a failure in `failures`.
fn run_canary(client: &EngineHostClient, failures: &mut u32) -> String {
    let (line, failed) = canary_report(&client.warm_canary());
    *failures += u32::from(failed);
    line
}

fn warm(
    seconds: Option<u64>,
    canary_every: Option<u64>,
    model: PianissimoModel,
    out: &Out,
) -> Result<(), DictationError> {
    let config = pianissimo_backend::engine_config(&sagascript_core::machine::load(), model)?;
    let verify_started = Instant::now();
    pianissimo_model::verify_downloaded(model)?;
    let verify_ms = u64::try_from(verify_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let client = quiet(&config);
    let started = Instant::now();
    let (_, mut timings) = pianissimo_backend::warm_load_timed(&client)
        .map_err(|e| DictationError::TranscriptionFailed(e.to_string()))?;
    timings.verify_ms = Some(verify_ms);
    let snapshot = client.snapshot();
    for line in warm_phase_lines(&timings) {
        errln!(out, "{line}");
    }
    errln!(
        out,
        "Engine warm in {:.2} s (host pid {}). {}",
        started.elapsed().as_secs_f64(),
        snapshot.pid.map_or("?".into(), |p| p.to_string()),
        match seconds {
            Some(n) => format!("Holding for {n} s..."),
            None => "Holding until Ctrl+C...".to_string(),
        }
    );
    // A failed canary does not end the hold; it fails the command at the end.
    let mut failures = 0;
    errln!(out, "{}", run_canary(&client, &mut failures));
    let deadline = seconds.map(|n| Instant::now() + Duration::from_secs(n));
    let every = canary_every.map(Duration::from_secs);
    let mut next_canary = every.map(|every| Instant::now() + every);
    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            break;
        }
        if let (Some(at), Some(every)) = (next_canary, every) {
            if Instant::now() >= at {
                errln!(
                    out,
                    "{:>6.0} s: {}",
                    started.elapsed().as_secs_f64(),
                    run_canary(&client, &mut failures)
                );
                next_canary = Some(Instant::now() + every);
            }
        }
        // Detect a host that died while holding; Ctrl+C ends the process and the
        // host exits on stdin EOF.
        if !client.snapshot().running {
            client.shutdown();
            return Err(DictationError::TranscriptionFailed(
                "engine host exited while warm".into(),
            ));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    client.shutdown();
    if failures > 0 {
        return Err(DictationError::TranscriptionFailed(format!(
            "{failures} canary prediction(s) failed"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use sagascript_core::transcription::engine_host::LoadSpec;
    use std::path::Path;

    fn fake_host_executable_from_cargo_messages(stdout: &str) -> Option<PathBuf> {
        stdout.lines().find_map(|line| {
            let message: Value = serde_json::from_str(line).ok()?;
            if message["reason"] != "compiler-artifact"
                || message["target"]["name"] != "sagascript-fake-engine-host"
                || !message["target"]["kind"]
                    .as_array()?
                    .iter()
                    .any(|kind| kind == "bin")
            {
                return None;
            }
            message["executable"].as_str().map(PathBuf::from)
        })
    }

    /// The fake host lives in sagascript-core's bins; it is built by core's own
    /// tests, so build it on demand when running this crate alone.
    fn fake_host() -> PathBuf {
        let exe = std::env::current_exe().unwrap();
        let profile_dir = exe.parent().and_then(Path::parent).unwrap().to_path_buf();
        let name = format!(
            "sagascript-fake-engine-host{}",
            std::env::consts::EXE_SUFFIX
        );
        let path = profile_dir.join(&name);
        if !path.is_file() {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let output = std::process::Command::new(cargo)
                .args([
                    "build",
                    "-p",
                    "sagascript-core",
                    "--bin",
                    "sagascript-fake-engine-host",
                    "--message-format=json",
                ])
                .stderr(std::process::Stdio::inherit())
                .output()
                .expect("run cargo build for the fake engine host");
            assert!(
                output.status.success(),
                "building the fake engine host failed ({})",
                output.status
            );
            let emitted_path =
                fake_host_executable_from_cargo_messages(&String::from_utf8_lossy(&output.stdout))
                    .expect("cargo did not report the fake engine host executable");
            assert!(
                emitted_path.is_file(),
                "cargo reported a missing fake host at {}",
                emitted_path.display()
            );
            return emitted_path;
        }
        assert!(path.is_file(), "fake host missing at {}", path.display());
        path
    }

    #[test]
    fn fake_host_build_selects_only_its_reported_cargo_artifact() {
        let stdout = [
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"other-bin"},"executable":"/tmp/other"}"#,
            "not json",
            r#"{"reason":"compiler-artifact","target":{"kind":["bin"],"name":"sagascript-fake-engine-host"},"executable":"/tmp/target-triple/debug/sagascript-fake-engine-host"}"#,
            r#"{"reason":"compiler-artifact","target":{"kind":["test"],"name":"sagascript-fake-engine-host"},"executable":"/tmp/not-a-bin"}"#,
        ]
        .join("\n");
        assert_eq!(
            fake_host_executable_from_cargo_messages(&stdout),
            Some(PathBuf::from(
                "/tmp/target-triple/debug/sagascript-fake-engine-host"
            ))
        );
        assert_eq!(fake_host_executable_from_cargo_messages("not json"), None);
    }

    /// A [`Probe`] whose engine writes its PCM temp dirs into a private
    /// temp dir (removed with this value), so the doctor's sweep never
    /// touches the system temp dir.
    struct TestProbe {
        probe: Probe,
        pcm_dir: tempfile::TempDir,
    }

    impl std::ops::Deref for TestProbe {
        type Target = Probe;
        fn deref(&self) -> &Probe {
            &self.probe
        }
    }

    fn probe(host: PathBuf, supported: bool, installed: bool) -> TestProbe {
        probe_with(host, supported, installed, |_| Ok(()))
    }

    /// A probe whose verifier is `verify`: a test that needs a failing verifier passes one in,
    /// so no test touches the process-global environment (`set_var` is `unsafe` in edition 2024
    /// and races the parallel tests).
    fn probe_with(
        host: PathBuf,
        supported: bool,
        installed: bool,
        verify: fn(bool) -> Result<(), DictationError>,
    ) -> TestProbe {
        let pcm_dir = tempfile::tempdir().unwrap();
        let mut config = EngineHostConfig::new(
            host.clone(),
            LoadSpec {
                model_dir: "/models/ok".into(),
                model_id: "pianissimo-sv-coreml-test".into(),
                compute_units: "cpu".into(),
            },
        );
        config.temp_dir = Some(pcm_dir.path().to_path_buf());
        let probe = Probe {
            supported,
            os: "testos".into(),
            arch: "testarch".into(),
            host: Some((host, "env")),
            model: PianissimoModel::Swedish,
            model_id: "pianissimo-sv-coreml-test".into(),
            model_dir: "/models/ok".into(),
            model_overridden: false,
            model_installed: installed,
            config: Some(config),
            verify,
        };
        TestProbe { probe, pcm_dir }
    }

    #[test]
    fn status_json_reports_host_identity_protocol_and_model_state() {
        let report = status_report(&probe(fake_host(), true, true));

        assert_eq!(report["supported"], true);
        assert_eq!(report["protocol"], 1);
        assert_eq!(report["host"]["source"], "env");
        assert_eq!(report["host"]["exists"], true);
        assert_eq!(report["host"]["hello"]["engine"], "fake");
        assert_eq!(
            report["host"]["hello"]["git_sha"],
            "0123456789abcdef0123456789abcdef01234567"
        );
        assert_eq!(report["host"]["error"], Value::Null);
        assert_eq!(report["model"]["installed"], true);
        assert_eq!(report["model"]["verified"], true);
        assert_eq!(report["cli_build"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(!report["cli_build"]["git"].as_str().unwrap().is_empty());
    }

    #[test]
    fn status_on_unsupported_system_says_so_without_starting_a_host() {
        let report = status_report(&probe(PathBuf::from("/nonexistent/host"), false, false));
        assert_eq!(report["supported"], false);
        assert!(report["requirement"].as_str().unwrap().contains("macOS 14"));
        assert_eq!(report["host"]["hello"], Value::Null);
        assert_eq!(report["model"]["installed"], false);
        assert_eq!(report["model"]["verified"], Value::Null);
    }

    #[test]
    fn status_reports_a_missing_host_binary() {
        let report = status_report(&probe(PathBuf::from("/nonexistent/host"), true, true));
        assert_eq!(report["host"]["exists"], false);
        assert!(report["host"]["error"]
            .as_str()
            .unwrap()
            .contains("not found"));
    }

    #[test]
    fn doctor_passes_every_step_against_the_fake_host() {
        let report = doctor_report(&probe(fake_host(), true, true), false);

        assert!(report.ok, "{:?}", report.steps);
        let names: Vec<_> = report
            .steps
            .iter()
            .map(|s| s["step"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "platform",
                "host",
                "model_installed",
                "model_verified",
                "host_start",
                "model_load",
                "transcribe"
            ]
        );
        assert!(report.steps.iter().all(|s| s["ok"] == true));
        let json = report.to_json();
        assert_eq!(json["ok"], true);
        assert_eq!(json["failed_step"], Value::Null);
    }

    #[test]
    fn doctor_stops_at_the_first_failing_step() {
        let report = doctor_report(&probe(fake_host(), true, false), false);
        assert!(!report.ok);
        assert_eq!(report.failed_step.as_deref(), Some("model_installed"));
        assert_eq!(report.steps.len(), 3);

        let report = doctor_report(&probe(fake_host(), false, true), false);
        assert_eq!(report.failed_step.as_deref(), Some("platform"));
        assert_eq!(report.steps.len(), 1);

        let report = doctor_report(
            &probe(PathBuf::from("/nonexistent/host"), true, true),
            false,
        );
        assert_eq!(report.failed_step.as_deref(), Some("host"));
    }

    #[test]
    fn a_failing_doctor_is_a_failed_check_after_its_full_report() {
        let probe = probe(PathBuf::from("/nonexistent/host"), false, true);
        let (out, captured) = Out::capture();
        let error = doctor(&probe, false, true, &out).unwrap_err();
        assert_eq!(error.exit(), crate::exit::Exit::CheckFailed);
        assert_eq!(
            error.to_string(),
            "Transcription failed: engine doctor failed at step 'platform'"
        );
        let report: Value = serde_json::from_str(&captured.stdout()).unwrap();
        assert_eq!(report["ok"], false);
        assert_eq!(report["failed_step"], "platform");

        let (out, captured) = Out::capture();
        doctor(&probe, false, false, &out).unwrap_err();
        assert!(
            captured.stdout().ends_with("Engine check FAILED.\n"),
            "{}",
            captured.stdout()
        );
    }

    #[test]
    fn a_failing_doctor_keeps_its_verdict_when_stdout_is_closed() {
        use crate::output::test_writers::ClosedPipe;
        let probe = probe(PathBuf::from("/nonexistent/host"), false, true);
        for json in [false, true] {
            let (out, _captured) = Out::capture_stderr(ClosedPipe);
            let error = doctor(&probe, false, json, &out).unwrap_err();
            assert_eq!(error.exit(), crate::exit::Exit::CheckFailed, "json={json}");
        }
    }

    #[test]
    fn doctor_reports_a_host_that_cannot_start() {
        // A regular file that is not executable as a host.
        let dir = tempfile::tempdir().unwrap();
        let bogus = dir.path().join("host");
        std::fs::write(&bogus, b"not a program").unwrap();
        let report = doctor_report(&probe(bogus, true, true), false);
        assert_eq!(report.failed_step.as_deref(), Some("host_start"));
    }

    /// `engine doctor` sweeps the PCM temp dirs of its configuration and
    /// reports the counts as an additive JSON field and one text line.
    #[test]
    fn doctor_sweeps_stale_pcm_dirs_and_reports_the_counts() {
        let probe = probe(fake_host(), false, true);
        let tmp = probe.pcm_dir.path();
        assert_eq!(pcm_temp_dir(&probe), tmp);
        // A dir whose owner was killed: owner marker present, lock free.
        let dead = tmp.join("sagascript-pcm-DeadOwner123");
        std::fs::create_dir(&dead).unwrap();
        std::fs::write(dead.join("owner.lock"), b"sagascript-pcm-owner pid=1\n").unwrap();
        std::fs::write(dead.join("audio.f32le"), b"pcm").unwrap();
        // A dir of a live owner (this process).
        let live = pipeline::PcmFile::write(&[0.0; 16], Some(tmp)).unwrap();

        let report = doctor_report(&probe, false);
        // The sweep runs even when a step fails (here: the platform gate).
        assert_eq!(report.failed_step.as_deref(), Some("platform"));
        let json = report.to_json();
        assert_eq!(json["pcm_sweep"]["removed"], 1, "{json}");
        assert_eq!(json["pcm_sweep"]["kept"], 1, "{json}");
        assert_eq!(json["pcm_sweep"]["dir"], tmp.display().to_string().as_str());
        assert!(!dead.exists());
        assert!(live.path().is_file());
        let line = pcm_sweep_line(&json["pcm_sweep"]);
        assert!(
            line.contains("removed 1 left behind") && line.contains("1 in use"),
            "{line}"
        );
        assert_eq!(pcm_sweep_line(&Value::Null), "");
    }

    #[test]
    fn verify_model_flag_reaches_the_forced_verifier() {
        // The probe's verifier fails only for forced verification.
        fn verify(force: bool) -> Result<(), DictationError> {
            if force {
                Err(DictationError::ModelDownloadFailed("hash mismatch".into()))
            } else {
                Ok(())
            }
        }
        let normal = doctor_report(&probe_with(fake_host(), true, true, verify), false);
        let forced = doctor_report(&probe_with(fake_host(), true, true, verify), true);
        assert!(normal.ok, "{:?}", normal.steps);
        assert_eq!(forced.failed_step.as_deref(), Some("model_verified"));
    }

    #[test]
    fn warm_phase_lines_name_each_phase_and_mark_the_ones_that_did_not_run() {
        let cold = WarmTimings {
            verify_ms: Some(12),
            host_start_ms: Some(40),
            load_ms: Some(830),
            canary_ms: None,
        };
        assert_eq!(
            warm_phase_lines(&cold),
            [
                "  model_verified: 12 ms",
                "  host_start: 40 ms",
                "  model_load: 830 ms"
            ]
        );
        let running = WarmTimings {
            verify_ms: Some(3),
            ..WarmTimings::default()
        };
        assert_eq!(
            warm_phase_lines(&running),
            [
                "  model_verified: 3 ms",
                "  host_start: skipped",
                "  model_load: skipped"
            ]
        );
    }

    #[test]
    fn only_a_failed_canary_fails_engine_warm() {
        let ran = Ok(WarmResult {
            ran: true,
            skipped: None,
            canary_ms: Some(1200),
            probable_recompile: Some(true),
        });
        assert_eq!(
            canary_report(&ran),
            (
                "Canary 1200 ms (probable Neural Engine recompile)".into(),
                false
            )
        );
        let skipped = Ok(WarmResult {
            ran: false,
            skipped: Some("recent".into()),
            canary_ms: None,
            probable_recompile: None,
        });
        assert_eq!(
            canary_report(&skipped),
            ("Canary skipped: recent".into(), false)
        );
        // A host that predates `warm` (#397) is tolerated, not a failure.
        let unsupported = Err(EngineHostError::Remote {
            code: ErrorCode::Unsupported,
            message: "unknown op".into(),
            retryable: false,
        });
        assert_eq!(
            canary_report(&unsupported),
            ("Canary not supported by this engine host".into(), false)
        );
        let failed = Err(EngineHostError::Remote {
            code: ErrorCode::Engine,
            message: "/Users/someone/Model.mlmodelc failed".into(),
            retryable: false,
        });
        let (line, is_failure) = canary_report(&failed);
        assert!(is_failure, "{line}");
        assert!(line.starts_with("Canary failed:"), "{line}");
        assert!(!line.contains("/Users/someone"), "{line}");
        let timed_out = Err(EngineHostError::Timeout {
            op: "warm",
            after: Duration::from_secs(180),
        });
        assert!(canary_report(&timed_out).1);
    }
}
