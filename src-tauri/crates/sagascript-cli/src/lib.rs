// All CLI output goes through `output::Out` (#364): `println!`/`eprintln!`
// would bypass its broken-pipe handling and the JSON error objects. The crate
// is at zero for both print lints, so it denies them (CONTRIBUTING.md, "Clippy
// policy lints"); tests may still print (src-tauri/clippy.toml).
#![deny(clippy::print_stdout, clippy::print_stderr)]

pub mod acceptance;
pub(crate) mod benchmark_config;
pub mod benchmark_dictation;
mod benchmark_quality;
pub mod cancel;
pub mod config;
pub mod diarization;
pub mod engine;
pub mod exit;
pub mod glossary;
pub mod latency;
pub mod meeting;
pub mod meeting_proposal;
#[cfg(feature = "diarization")]
pub mod meeting_reprocessing_cli;
pub mod models;
pub mod open;
pub mod output;
pub mod permissions;
pub(crate) mod run_request;
#[cfg(feature = "diarization")]
pub mod speaker_args;
pub mod voice_samples;
// Live recording is optional (`record` feature, on by default) so a pure
// batch-transcribe build (`--no-default-features`) carries no audio-capture
// stack — on Linux, no cpal/ALSA.
#[cfg(feature = "record")]
pub mod devices;
#[cfg(feature = "record")]
pub mod record;
#[cfg(feature = "record")]
mod recorder;
mod recording_text;
pub mod recordings;
#[cfg(feature = "record")]
mod recordings_transcribe;
pub mod transcribe;

use std::path::PathBuf;
use std::process::ExitCode;

use clap::{CommandFactory, Parser, Subcommand};
use sagascript_core::error::DictationError;

use crate::exit::{conclude, CliError, Exit, JsonOutput};
use crate::output::{errln, outln, Out};

/// Default CLI logging keeps application warnings/errors but suppresses native
/// Whisper/GGML messages below error. Those libraries classify routine Metal
/// capability probes as warnings, so a plain `warn` filter still produces
/// thousands of non-actionable lines on long machine-readable runs.
pub const NATIVE_LOG_SUPPRESSION: &str =
    "whisper_rs::whisper_logging_hook=error,whisper_rs::ggml_logging_hook=error";
pub const DEFAULT_CLI_LOG_FILTER: &str =
    "warn,whisper_rs::whisper_logging_hook=error,whisper_rs::ggml_logging_hook=error";

#[cfg(target_os = "windows")]
const WINDOWS_INFERENCE_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Preserve an application's requested log level without accidentally opting
/// into noisy native Whisper/GGML diagnostics. Native logging is enabled only
/// when the filter names `whisper_rs` explicitly.
pub fn effective_log_filter(configured: Option<&str>, default_level: &str) -> String {
    let configured = configured.map(str::trim).filter(|value| !value.is_empty());
    match configured {
        Some(filter) if filter.contains("whisper_rs") => filter.to_owned(),
        Some(filter) => format!("{filter},{NATIVE_LOG_SUPPRESSION}"),
        None if default_level == "warn" => DEFAULT_CLI_LOG_FILTER.to_owned(),
        None => format!("{default_level},{NATIVE_LOG_SUPPRESSION}"),
    }
}
use clap_complete::{Generator, Shell};

pub(crate) fn set_transcription_progress(progress: &indicatif::ProgressBar, percentage: i32) {
    progress.set_position(percentage.clamp(0, 100) as u64);
}

/// `--version` deliberately includes the source revision and build date, and marks an
/// unoptimized (`debug build`) binary. A
/// semantic version alone cannot distinguish a stale app-bundle executable
/// from a rebuilt release candidate with the same pre-release version.
pub const LONG_VERSION: &str = concat!(
    env!("CARGO_PKG_VERSION"),
    " (git ",
    env!("SAGASCRIPT_CLI_GIT_HASH"),
    ", built ",
    env!("SAGASCRIPT_CLI_BUILD_DATE"),
    env!("SAGASCRIPT_CLI_VERSION_TAIL")
);

/// Cargo profile of this build: `release` or `debug` (any non-release profile).
pub const BUILD_PROFILE: &str = env!("SAGASCRIPT_BUILD_PROFILE");

/// Short source revision of this build (`--version`, tray menu, engine host handshake).
pub const GIT_HASH: &str = env!("SAGASCRIPT_CLI_GIT_HASH");

/// Announce this build's identity to the Pianissimo engine host.
pub fn install_engine_identity() {
    sagascript_core::transcription::pianissimo_backend::set_client_identity(
        sagascript_core::transcription::engine_host::ClientIdentity {
            name: "sagascript".into(),
            version: env!("CARGO_PKG_VERSION").into(),
            git_sha: GIT_HASH.into(),
        },
    );
}

// Root help text is feature-aware: a batch-only build (`--no-default-features`)
// has no `record` subcommand, so the workflow/examples must not advertise it.
#[cfg(feature = "record")]
const ROOT_LONG_ABOUT: &str = "\
Sagascript is a privacy-first dictation app that transcribes speech to text \
using local Whisper models. It runs as a macOS menu bar app (GUI) or as a \
standalone CLI tool.

When invoked without a subcommand, the desktop build launches the GUI; \
the headless CLI build prints this help. Use any subcommand below to \
operate in CLI mode.

Workflow:
  1. Download a model:   sagascript download-model base.en
  2. Transcribe a file:  sagascript transcribe recording.wav
  3. Or record live:      sagascript record

Supported languages: English (en), Swedish (sv), Norwegian (no), Finnish (fi), Danish (da), Auto-detect (auto).
Models are downloaded from pinned publisher revisions and stored locally.

NOTE: Auto-detect uses a generic multilingual model which is less accurate \
than the dedicated language models (KBLab for Swedish, NbAiLab for Norwegian). \
Finnish uses the generic multilingual Base model by default; optional \
Finnish-optimized Tiny is available as fi-whisper-tiny. \
Danish uses pianissimo-da where Pianissimo runs, otherwise the generic \
multilingual Medium model. \
Norwegian (Bokmål) can use pianissimo-no, chosen with --model. \
For best results, set a specific language.";

#[cfg(not(feature = "record"))]
const ROOT_LONG_ABOUT: &str = "\
Sagascript is a privacy-first dictation app that transcribes speech to text \
using local Whisper models. This batch-transcription build operates on \
audio/video files (live recording is not included).

When invoked without a subcommand, the desktop build launches the GUI; \
the headless CLI build prints this help. Use any subcommand below to \
operate in CLI mode.

Workflow:
  1. Download a model:   sagascript download-model base.en
  2. Transcribe a file:  sagascript transcribe recording.wav

Supported languages: English (en), Swedish (sv), Norwegian (no), Finnish (fi), Danish (da), Auto-detect (auto).
Models are downloaded from pinned publisher revisions and stored locally.

NOTE: Auto-detect uses a generic multilingual model which is less accurate \
than the dedicated language models (KBLab for Swedish, NbAiLab for Norwegian). \
Finnish uses the generic multilingual Base model by default; optional \
Finnish-optimized Tiny is available as fi-whisper-tiny. \
Danish uses pianissimo-da where Pianissimo runs, otherwise the generic \
multilingual Medium model. \
Norwegian (Bokmål) can use pianissimo-no, chosen with --model. \
For best results, set a specific language.";

#[cfg(feature = "record")]
const ROOT_AFTER_LONG_HELP: &str = "\
EXAMPLES:
  # Transcribe an audio file with auto-detected language
  sagascript transcribe meeting.mp3 --language auto

  # Record from microphone for 30 seconds, copy result to clipboard
  sagascript record --duration 30 --clipboard

  # Keep a recording as FLAC files, then list what you have
  sagascript record --name 'Team meeting'
  sagascript recordings list

  # List all available models for Swedish
  sagascript list-models --language sv

  # Download and use a specific model
  sagascript download-model kb-whisper-base
  sagascript transcribe tal.wav --model kb-whisper-base

  # View and change settings
  sagascript config list
  sagascript config set language sv
  sagascript config set hotkey 'Option+Space'

  # Generate shell completions
  sagascript completions zsh > ~/.zfunc/_sagascript

ENVIRONMENT:
  RUST_LOG    Set log level (default: warn for CLI). Example: RUST_LOG=info";

#[cfg(not(feature = "record"))]
const ROOT_AFTER_LONG_HELP: &str = "\
EXAMPLES:
  # Transcribe an audio file with auto-detected language
  sagascript transcribe meeting.mp3 --language auto

  # List all available models for Swedish
  sagascript list-models --language sv

  # Download and use a specific model
  sagascript download-model kb-whisper-base
  sagascript transcribe tal.wav --model kb-whisper-base

  # View and change settings
  sagascript config list
  sagascript config set language sv
  sagascript config set hotkey 'Option+Space'

  # Generate shell completions
  sagascript completions zsh > ~/.zfunc/_sagascript

ENVIRONMENT:
  RUST_LOG    Set log level (default: warn for CLI). Example: RUST_LOG=info";

#[derive(Parser)]
#[command(
    name = "sagascript",
    version,
    long_version = LONG_VERSION,
    about = "Low-latency dictation app",
    long_about = ROOT_LONG_ABOUT,
    after_long_help = ROOT_AFTER_LONG_HELP
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Validate, export, inspect, and score offline diarization artifacts.
    #[command(
        long_about = "Validate, export, inspect, and score bounded native diarization artifacts offline. This command reads no audio or settings, loads no models, contacts no network service, and writes results only to stdout."
    )]
    Diarization(diarization::DiarizationArgs),

    /// Benchmark cold and warm in-process live dictation inference
    #[command(
        long_about = "\
Benchmark the live dictation inference path on one supplied audio/video fixture.\
 The fixture is decoded once, then transcribed once as a cold run and repeatedly\
 through one in-process backend for warm timing samples. The command uses the\
 recommended model for the selected language unless --model is supplied, and\
 never downloads a model or changes saved settings. Decoder overrides are\
 local to this invocation. Timings end at the inference call, not visible text.\n\n\
 Normal JSON output contains timings and counts, never transcript text.\
 --quality-output explicitly writes plaintext transcripts to a NEW local file\
 in an existing directory (0600 on Unix; parent ACL on Windows). Keep it out of\
 shared or synced folders. Inputs are limited to 128 MiB and 120 decoded seconds\
 for this export. --allow-empty captures silence cases without judging quality.\
 A report's cli_checks_passed is not an accuracy or adoption verdict.",
        after_long_help = "\
EXAMPLES:\n  sagascript benchmark-dictation test-audio/english-jfk.wav --language en\n  sagascript benchmark-dictation sample.wav --language sv --iterations 10 --max-warm-ms 250\n  sagascript benchmark-dictation sample.wav --language en --expect-word hello"
    )]
    BenchmarkDictation(benchmark_dictation::BenchmarkDictationArgs),

    /// Transcribe audio/video files or directories
    #[command(
        long_about = "\
Transcribe audio/video files or directories using one shared local Whisper model.

Each file is decoded independently to 16 kHz mono PCM. Directories include \
WAV, MP3, M4A, AAC, MP4, MOV, QTA, OGG, WebM, and FLAC files in deterministic \
path order; use --recursive to include subdirectories.

With more than one input, --json emits an array and --jsonl emits one compact \
{source,status,result|error} object per line. Item failures do not hide later \
results, but the command exits non-zero after the batch; --fail-fast stops early.

Ctrl-C (or SIGTERM) cancels the run cleanly: decoding stops promptly, the engine \
host is shut down, the command prints \"Cancelled\" and exits with status 130 \
(143 for SIGTERM); --progress-json emits a final \"cancelled\" phase. \
A batch is cancelled as a whole and the interrupted file's partial result is \
discarded. A second Ctrl-C force-quits.

By default, uses the language and model from your persisted settings \
(see 'sagascript config list'). Override with --language and --model.

NOTE: --language auto uses a generic multilingual model which is less \
accurate than the dedicated language models. Finnish uses the generic \
multilingual Base model by default; optional Finnish-optimized Tiny is \
available as fi-whisper-tiny. Danish uses pianissimo-da where Pianissimo \
runs, otherwise the generic multilingual Medium model. Norwegian (Bokmål) \
can use pianissimo-no, chosen with --model.

INTERRUPTION: Press Ctrl+C to terminate the CLI invocation. A retry uses a \
fresh in-process model backend with no on-disk warm-state lock. Re-run the \
same command to retry. Compare models/decoding on one file with --model / \
--beam variants (e.g. greedy vs beam).",
        after_long_help = "\
EXAMPLES:
  # Basic transcription (uses configured language/model)
  sagascript transcribe meeting.wav

  # Re-run the same file to retry after an interruption or error
  sagascript transcribe meeting.wav

  # Model A/B on one file: greedy Base vs beam-search Small
  sagascript transcribe talk.m4a --model kb-whisper-base --beam 0
  sagascript transcribe talk.m4a --model kb-whisper-small --beam 5

  # Transcribe in Swedish with a specific model
  sagascript transcribe tal.m4a --language sv --model kb-whisper-base

  # Transcribe in Finnish with the generic multilingual Base model
  sagascript transcribe tal.m4a --language fi --model base

  # Transcribe in Danish with the generic multilingual Medium model
  sagascript transcribe tale.m4a --language da --model medium

  # Output as JSON (includes metadata)
  sagascript transcribe podcast.mp3 --json

  # Transcribe and copy to clipboard
  sagascript transcribe note.wav --clipboard

  # Pipe-friendly: JSON to jq
  sagascript transcribe call.wav --json | jq -r .text

  # Batch a directory with streaming machine-readable output
  sagascript transcribe recordings/ --recursive --jsonl"
    )]
    Transcribe(transcribe::TranscribeArgs),

    /// Summarize copied live-dictation latency JSONL without launching the app
    #[command(
        long_about = "Summarize explicitly copied dictation_phase_timings JSONL, including Pianissimo engine-host breakdowns and encode_ms outliers. Valid input emits JSON by default (or pass --human for a readable summary) and exits zero. An explicit budget failure emits the report and exits nonzero; invalid input or arguments exit nonzero without output. This command never reads the default log directory, starts the app, captures audio, loads a model, changes settings, or contacts a remote service.",
        after_long_help = "EXAMPLES:\n  sagascript latency-report --input /tmp/sagascript.log\n  sagascript latency-report --input /tmp/sagascript.log --human\n  sagascript latency-report --input /tmp/sagascript.log --budget-length short --max-warm-p95-ms 800 --min-samples 20"
    )]
    LatencyReport(latency::LatencyReportArgs),

    /// Inspect, correct and export validated meeting transcript documents
    #[command(
        long_about = "Read validated meeting transcript or review JSON documents and inspect, correct, undo, reset, or export them without modifying the input. Proposal commands preserve previous corrections while comparing a new machine transcript; explicit --output destinations create new private files and never overwrite existing files. Review audio-info and audio-range read only an explicitly selected, source-hash-matched local recording; audio-range emits bounded raw bytes for a player pipeline. Document commands do not implicitly play or copy audio, run inference, change settings, or contact a network service.",
        after_long_help = "EXAMPLES:\n  sagascript meeting inspect meeting.json\n  sagascript meeting export meeting.json --format markdown\n  sagascript meeting rename meeting.json --speaker speaker-1 --label Chair\n  sagascript meeting merge meeting.json --from speaker-2 --into speaker-1"
    )]
    Meeting(meeting::MeetingArgs),

    /// Record from microphone and transcribe
    #[cfg(feature = "record")]
    #[command(
        long_about = "\
Record audio from the default microphone and transcribe it.

Recording continues until you press Ctrl+C, or until --duration seconds \
have elapsed. The captured audio is then transcribed using the selected model.

Use --output to save the raw audio as a WAV file without transcribing \
(useful for capturing audio to process later with 'sagascript transcribe').

RECORDER MODE: --quality, --dir, --name or --transcribe keep the recording as \
a folder of FLAC files plus a manifest instead of audio in memory. --quality \
lossless stores the microphone as the device delivers it (24-bit, native \
sample rate, about 300 MB per hour); compact stores 16 kHz, 16-bit (about \
50 MB per hour). The folder goes under --dir (default: the recording_directory \
setting, else the Sagascript folder in your Music folder); --name is the \
title. Recorder mode is never silent: stderr shows a start banner, a status \
line every 10 seconds (elapsed time, level, gaps, free disk) and a summary. \
Ctrl+C, SIGTERM and --duration stop and finish the recording. stdout is the \
folder path, or with --json one object describing the recording; with \
--transcribe the saved recording is then transcribed and stdout is the text \
(the JSON object gains 'transcript'). The recorder flags cannot be combined \
with --output or --clipboard. Recording other people may need their consent; \
a microphone picks up the whole room. Manage recordings with \
'sagascript recordings'.

NOTE: --language auto uses a generic multilingual model which is less \
accurate than the dedicated language models. Finnish uses the generic \
multilingual Base model by default; optional Finnish-optimized Tiny is \
available as fi-whisper-tiny. Danish uses pianissimo-da where Pianissimo \
runs, otherwise the generic multilingual Medium model. Norwegian (Bokmål) \
can use pianissimo-no, chosen with --model.",
        after_long_help = "\
EXAMPLES:
  # Record until Ctrl+C, then transcribe
  sagascript record

  # Record for 10 seconds in Norwegian
  sagascript record --duration 10 --language no

  # Save raw audio without transcribing
  sagascript record --output capture.wav

  # Record, transcribe, and copy to clipboard
  sagascript record --clipboard

  # Record with JSON output
  sagascript record --duration 5 --json

  # Keep a lossless recording in a folder until Ctrl+C
  sagascript record --quality lossless --name \"Team meeting\"

  # Compact recording for 10 minutes, then transcribe it
  sagascript record --quality compact --duration 600 --transcribe"
    )]
    Record(record::RecordArgs),

    /// List the microphones live dictation can record from.
    #[cfg(feature = "record")]
    #[command(
        long_about = "List the input devices (microphones) the audio system offers, mark the system default and the one dictation will use. Choose another with 'sagascript config set input_device \"NAME\"'; an empty value means the system default. A configured name that is not connected falls back to the system default.",
        after_long_help = "EXAMPLES:\n  sagascript devices\n  sagascript devices --json\n  sagascript config set input_device \"MacBook Microphone\"\n  sagascript config reset input_device"
    )]
    Devices(devices::DevicesArgs),

    /// List, show, export, recover and delete recordings made with `record`
    #[command(
        long_about = "\
Work with the recording folders that 'sagascript record' (recorder mode) and the \
Sagascript app write: one folder per recording with lossless or compact FLAC \
tracks and a manifest.

All actions take --dir (default: the recording_directory setting, else the \
Sagascript folder in your Music folder) and --json. A recording is named by its \
folder name, by its recording id (6 or more characters of it) or by its folder path.

'delete' removes the folder for good and needs --yes; the app moves recordings \
to the Trash instead.",
        after_long_help = "\
EXAMPLES:
  # What is there?
  sagascript recordings list

  # Details of one recording
  sagascript recordings show a1b2c3d4

  # A mixdown as a single WAV file
  sagascript recordings export a1b2c3d4 --format wav --layout mixdown --output talk.wav

  # Finish recordings a crash interrupted
  sagascript recordings recover

  # Remove a recording for good
  sagascript recordings delete a1b2c3d4 --yes"
    )]
    Recordings(recordings::RecordingsArgs),

    /// Inspect and exercise the Pianissimo engine host
    #[command(
        long_about = "\
Inspect and exercise the persistent engine host that runs Pianissimo (Swedish \
pianissimo-sv, Danish pianissimo-da or Norwegian pianissimo-no, chosen with --model; Core ML on the Apple Neural Engine, or ONNX Runtime on the CPU on Windows). Requires \
macOS 14+ on Apple Silicon or Windows on ARM (Snapdragon).

  status   host path and build identity, protocol version, model state
  doctor   run host -> load -> transcribe end to end (non-zero exit on failure)
  warm     load the model and hold it warm (benchmarks, smoke tests)",
        after_long_help = "EXAMPLES:\n  sagascript engine status --json\n  sagascript engine doctor --verify-model\n  sagascript engine warm --seconds 30"
    )]
    Engine(engine::EngineArgs),

    /// List available whisper models
    #[command(
        long_about = "\
List all available Whisper models with their size and download status.

Models are organized by language. English uses OpenAI Whisper models, \
Swedish uses KBLab models, Norwegian uses NbAiLab models, and Finnish uses \
generic multilingual Whisper models plus an optional Finnish-optimized Tiny \
(Base is recommended). Danish uses pianissimo-da where Pianissimo runs, \
otherwise the generic multilingual Whisper models (Medium is recommended). \
Use --language to filter the list.

The DOWNLOADED column shows whether each model is already available locally.",
        after_long_help = "\
EXAMPLES:
  # List all models
  sagascript list-models

  # List only Swedish models
  sagascript list-models --language sv

  # List English models
  sagascript list-models --language en

  # List Finnish models
  sagascript list-models --language fi

  # List Danish models
  sagascript list-models --language da"
    )]
    ListModels(models::ListModelsArgs),

    /// Download a whisper model
    #[command(
        long_about = "\
Download a verified Whisper model from its pinned source to the local model directory.

Models are stored in ~/.sagascript/models/. If the model is already \
downloaded, prints its path and exits without re-downloading.

A progress indicator shows download progress. On success, prints the \
path to the downloaded model file on stdout.",
        after_long_help = "\
EXAMPLES:
  # Download the recommended English model
  sagascript download-model base.en

  # Download a Swedish model
  sagascript download-model kb-whisper-base

  # Download and verify
  sagascript download-model nb-whisper-small && echo 'Done!'

AVAILABLE MODELS:
  English:    tiny.en, base.en
  Swedish:    kb-whisper-tiny, kb-whisper-base, kb-whisper-small
  Norwegian:  nb-whisper-tiny, nb-whisper-base, nb-whisper-small
  Finnish:    base (generic multilingual default), fi-whisper-tiny
  Danish:     medium (generic multilingual default)
  Multilingual: tiny, base

DIARIZATION MODELS (requires --features diarization):
  pyannote-segmentation   Speaker segmentation (~6 MB)
  wespeaker-embedding     Speaker embeddings (~27 MB)
  diarization             Download both models at once"
    )]
    DownloadModel(models::DownloadModelArgs),

    /// Delete a downloaded model
    #[command(
        long_about = "\
Delete a previously downloaded Whisper model from disk.

Frees up disk space by removing the model file. The model can be \
re-downloaded later with 'sagascript download-model'.",
        after_long_help = "\
EXAMPLES:
  # Delete a specific model
  sagascript delete-model base.en

  # List models to see which are downloaded
  sagascript list-models"
    )]
    DeleteModel(models::DeleteModelArgs),

    /// Open or focus the installed Sagascript desktop app
    #[command(
        long_about = "\
Open the installed Sagascript desktop app or focus its Settings window when it is already running.

This is a recovery path when the menu-bar status item is unavailable. On macOS, the command asks Launch Services to open the signed app bundle; it never changes saved settings or permissions.",
        after_long_help = "EXAMPLES:\n  sagascript open"
    )]
    Open,

    /// Check, install, and restart through the installed signed macOS app
    #[cfg(target_os = "macos")]
    #[command(
        long_about = "Request a signed in-app update through the installed Sagascript desktop app. The desktop updater checks the stable release manifest, verifies the signed bundle, waits for active work and unsaved results to be resolved, then installs and restarts. This command starts the app-mediated flow; it does not download or install a bundle in the CLI process."
    )]
    Update,

    /// Reset first-launch onboarding (re-run setup wizard on next launch)
    #[command(long_about = "\
Reset the onboarding flag so the setup wizard runs again on next GUI launch.

Useful for testing or if you want to re-configure language and permissions.")]
    ResetOnboarding,

    /// Manage settings (list, get, set, reset, path)
    #[command(
        long_about = "\
View and modify Sagascript settings. Settings are persisted to a JSON file \
and take effect immediately (the GUI hot-reloads changes made via CLI).

Available setting keys:
  language           Language for transcription (en, sv, no, fi, da, auto)
  whisper_model      Whisper model ID (e.g. base.en, kb-whisper-base)
  hotkey_mode        Hotkey behavior: push (push-to-talk) or toggle
  show_overlay       Show recording overlay (true/false)
  auto_paste         Auto-paste transcription result (true/false)
  auto_select_model  Auto-select best model for language (true/false)
  hotkey             Modifier+Key; bare F13-F24 on macOS (Accessibility) or Windows.
                     IntlBackslash is the ISO section key (§ left of 1 on Swedish/UK Macs); macOS/Windows only",
        after_long_help = "\
EXAMPLES:
  # Show all settings with current and default values
  sagascript config list

  # Get a single setting
  sagascript config get language

  # Change language to Swedish
  sagascript config set language sv

  # Change the global hotkey
  sagascript config set hotkey 'Option+Space'
  sagascript config set hotkey F13
  sagascript config set hotkey 'Command+IntlBackslash'   # Command+§ on an ISO Mac keyboard

  # Reset a single setting to its default
  sagascript config reset language

  # Reset ALL settings to defaults
  sagascript config reset

  # Print the settings file path (for manual editing)
  sagascript config path"
    )]
    Config(config::ConfigArgs),

    /// Inspect microphone permission for this CLI process without changing it.
    #[command(
        long_about = "Inspect microphone permission for this CLI process. This command is read-only: it does not access saved settings, record audio, or request a permission prompt. The report describes this CLI process and does not inspect the running Sagascript GUI app.",
        after_long_help = "EXAMPLES:\n  sagascript permissions status\n  sagascript permissions status --json"
    )]
    Permissions(permissions::PermissionsArgs),
    /// Read-only acceptance diagnostics for the current process.
    #[command(
        long_about = "Inspect the current process against an expected clean source revision, without recording, permission prompts, engine startup or implicit settings access. Reports remaining manual checks; it does not control or inspect another GUI process.",
        after_long_help = "EXAMPLES:\n  sagascript acceptance preflight --expect-revision <40-character-sha> --json"
    )]
    Acceptance(acceptance::AcceptanceArgs),

    /// Manage global hint terms and explicit profile-scoped aliases used by live and batch transcription
    #[command(
        long_about = "Add preferred spellings and optional exact mishearings. Global and one-run terms prime Whisper as hint-only context; deterministic aliases require a selected known profile with an explicit language. No stored text is migrated or deleted.",
        after_long_help = "EXAMPLES:\n  sagascript glossary path\n  sagascript glossary path --profile swedish\n  sagascript glossary list\n  sagascript glossary add OpenRouter\n  sagascript glossary add OpenRouter --alias 'open router' --alias 'open vrouter' --profile swedish\n  sagascript glossary add merge --alias merch --profile swedish\n  sagascript glossary suggest heard.txt --corrected corrected.txt --profile swedish\n  sagascript glossary suggest heard.txt --corrected corrected.txt --profile swedish --apply\n  sagascript glossary remove OpenRouter --profile swedish\n  sagascript glossary clear --yes"
    )]
    Glossary(glossary::GlossaryArgs),

    /// Manage the local voice samples saved for later personal fine-tuning
    #[command(
        name = "voice-samples",
        long_about = "When `config set voice_samples_enabled true` is on, each successful dictation keeps its audio and text in one folder on this computer so a later local training run can adapt the model to your voice. Samples are never uploaded. Turning the setting off stops saving but keeps what is saved; delete explicitly. `correct` sets the right text of a sample; `export` copies WAV files and a manifest.jsonl to a folder you choose.",
        after_long_help = "EXAMPLES:\n  sagascript config set voice_samples_enabled true\n  sagascript voice-samples status\n  sagascript voice-samples list\n  sagascript voice-samples correct <id> 'Rätt text'\n  sagascript voice-samples export ~/Desktop/my-voice\n  sagascript voice-samples delete <id>\n  sagascript voice-samples delete --all --yes"
    )]
    VoiceSamples(voice_samples::VoiceSamplesArgs),

    /// List supported audio/video file formats
    #[command(long_about = "\
Print all audio and video file formats that Sagascript can decode \
for transcription. These formats are supported by both the 'transcribe' \
subcommand and the GUI file-drop feature.")]
    Formats,

    /// Generate shell completions
    #[command(
        long_about = "\
Generate shell completion scripts for the specified shell.

Output is written to stdout. Redirect to a file and source it \
in your shell configuration to enable tab-completion for all \
Sagascript commands, subcommands, and options.",
        after_long_help = "\
EXAMPLES:
  # Zsh (add to ~/.zshrc or place in fpath)
  sagascript completions zsh > ~/.zfunc/_sagascript

  # Bash (add to ~/.bashrc)
  sagascript completions bash > ~/.local/share/bash-completion/completions/sagascript

  # Fish
  sagascript completions fish > ~/.config/fish/completions/sagascript.fish

  # PowerShell
  sagascript completions powershell >> $PROFILE"
    )]
    Completions {
        /// Shell to generate completions for
        shell: Shell,
    },

    /// Generate man pages
    #[command(
        long_about = "\
Generate roff man pages for Sagascript and all subcommands.

If --dir is given, writes one .1 file per command into that directory. \
Otherwise, writes the main man page to stdout.",
        after_long_help = "\
EXAMPLES:
  # View the man page directly
  sagascript manpages | man -l -

  # Generate all man pages into a directory
  sagascript manpages --dir /usr/local/share/man/man1

  # Generate into a local directory
  mkdir -p man && sagascript manpages --dir man"
    )]
    Manpages {
        /// Directory to write man page files into (one .1 file per command)
        #[arg(short, long, value_name = "DIR")]
        dir: Option<PathBuf>,
    },
}

/// Try to parse CLI args. Returns Some(Cli) if a subcommand was given, None for bare invocation (GUI mode).
pub fn try_parse() -> Option<Cli> {
    let cli = Cli::parse();
    if cli.command.is_some() {
        Some(cli)
    } else {
        None
    }
}

/// Run the CLI subcommand on the process's stdout and stderr and return the
/// exit status for `main` to return. Blocks until complete.
pub fn run(cli: Cli) -> ExitCode {
    run_with(cli, &Out::stdio()).into()
}

/// Run the CLI subcommand, writing through `out`, and return how the run
/// ended (docs/recipes/add-cli-subcommand.md, "Exit codes"). Never exits the
/// process, so tests call it directly with [`Out::capture`].
pub fn run_with(cli: Cli, out: &Out) -> Exit {
    run_with_build(
        cli,
        out,
        sagascript_core::acceptance::BuildObservation::new(
            env!("CARGO_PKG_VERSION"),
            env!("SAGASCRIPT_SOURCE_REVISION"),
            env!("SAGASCRIPT_SOURCE_DIRTY"),
        ),
    )
}

/// Run with the embedding executable's generated build observation.
/// The desktop binary must supply its own metadata: this library can remain
/// cached while desktop or frontend source changes. Standalone callers use
/// [`run_with`], which selects this crate's generated identity.
pub fn run_with_build(
    cli: Cli,
    out: &Out,
    build: sagascript_core::acceptance::BuildObservation,
) -> Exit {
    let Some(command) = cli.command else {
        errln!(
            out,
            "Error: a subcommand is required; see 'sagascript --help'"
        );
        return Exit::Usage;
    };
    install_engine_identity();
    let json = json_output(&command);
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        dispatch(command, out, build)
    }));

    // Stop the engine host (if this command started one) before exiting, also
    // when the command panicked: the panic then continues as before (exit 101).
    sagascript_core::transcription::pianissimo_backend::shutdown_shared_client();
    let result = result.unwrap_or_else(|panic| std::panic::resume_unwind(panic));

    // A Ctrl-C/SIGTERM during file transcription unwinds to here with whatever
    // error the aborted work produced; `conclude` reports it as a cancellation.
    conclude(
        result,
        json,
        out,
        cancel::is_cancelled().then(cancel::exit_code),
    )
}

/// The framing of the command's machine-readable stdout, when it was asked
/// for one with `--json`/`--jsonl`. A failure before any output then writes a
/// structured error object (`exit::conclude`). A command whose stdout is
/// always JSON has no such flag and is deliberately absent: when it fails
/// before it has a report, stdout stays empty (`latency-report`,
/// `benchmark-dictation`, `diarization *`, `transcribe --meeting-json`).
fn json_output(command: &Command) -> Option<JsonOutput> {
    match command {
        Command::Transcribe(args) if args.jsonl => Some(JsonOutput::Compact),
        Command::Transcribe(args) if args.json => Some(JsonOutput::Pretty),
        #[cfg(feature = "record")]
        Command::Record(args) if args.json => Some(JsonOutput::Pretty),
        #[cfg(feature = "record")]
        Command::Devices(args) if args.json => Some(JsonOutput::Pretty),
        Command::Engine(args) => match args.action {
            engine::EngineAction::Status { json: true, .. }
            | engine::EngineAction::Doctor { json: true, .. } => Some(JsonOutput::Pretty),
            _ => None,
        },
        Command::Acceptance(args) => match args.action {
            acceptance::AcceptanceAction::Preflight { json: true, .. } => Some(JsonOutput::Pretty),
            _ => None,
        },
        Command::Permissions(args) => match args.action {
            permissions::PermissionsAction::Status { json: true } => Some(JsonOutput::Pretty),
            _ => None,
        },
        Command::Recordings(args) if args.action.json() => Some(JsonOutput::Pretty),
        Command::Glossary(args) => match args.action {
            glossary::GlossaryAction::Suggest { json: true, .. } => Some(JsonOutput::Compact),
            _ => None,
        },
        Command::VoiceSamples(args) if voice_samples::json_requested(&args.action) => {
            Some(JsonOutput::Pretty)
        }
        _ => None,
    }
}

fn dispatch(
    command: Command,
    out: &Out,
    build: sagascript_core::acceptance::BuildObservation,
) -> Result<(), CliError> {
    match command {
        Command::Diarization(args) => diarization::run(args, out)?,
        Command::BenchmarkDictation(args) => {
            let out = out.clone();
            run_inference_command("benchmark-dictation", move || {
                benchmark_dictation::run(args, &out)
            })?
        }
        Command::Transcribe(args) => {
            let out = out.clone();
            run_inference_command("transcribe", move || Ok(transcribe::run(args, &out)?))?
        }
        Command::LatencyReport(args) => return latency::run(args, out),
        Command::Meeting(args) => meeting::run(args, out)?,
        #[cfg(feature = "record")]
        Command::Record(args) => {
            let out = out.clone();
            run_inference_command("record", move || Ok(record::run(args, &out)?))?
        }
        #[cfg(feature = "record")]
        Command::Devices(args) => devices::run(args, out)?,
        Command::Recordings(args) => recordings::run(args, out)?,
        Command::ListModels(args) => models::list(args, out)?,
        Command::DownloadModel(args) => tokio::runtime::Runtime::new()
            .map_err(|error| {
                DictationError::ModelDownloadFailed(format!(
                    "could not start the download runtime: {error}"
                ))
            })?
            .block_on(models::download(args, out))?,
        Command::DeleteModel(args) => models::delete(args, out)?,
        Command::Open => open::run(out)?,
        #[cfg(target_os = "macos")]
        Command::Update => open::run_update(out)?,
        Command::ResetOnboarding => {
            sagascript_core::machine::update(|settings| {
                settings.has_completed_onboarding = false;
            })
            .map_err(DictationError::from)?;
            errln!(
                out,
                "Onboarding reset. The setup wizard will run on next launch."
            );
        }
        Command::Config(args) => config::run(args, out)?,
        Command::Permissions(args) => permissions::run(args, out)?,
        Command::Acceptance(args) => return acceptance::run(args, out, build),
        Command::Engine(args) => return engine::run(args, out),
        Command::Glossary(args) => glossary::run(args, out)?,
        Command::VoiceSamples(args) => voice_samples::run(args, out)?,
        Command::Formats => formats(out)?,
        Command::Completions { shell } => generate_completions(shell, out)?,
        Command::Manpages { dir } => generate_manpages(dir, out)?,
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn run_inference_command(
    command: &'static str,
    task: impl FnOnce() -> Result<(), CliError> + Send + 'static,
) -> Result<(), CliError> {
    // MSVC executables start with a much smaller main-thread stack than the
    // worker threads used by the desktop app. Whisper inference exhausted it
    // with STATUS_STACK_OVERFLOW (0xC00000FD) in the real Windows CI gate.
    std::thread::Builder::new()
        .name(format!("sagascript-cli-{command}"))
        .stack_size(WINDOWS_INFERENCE_STACK_BYTES)
        .spawn(task)
        .map_err(|error| {
            sagascript_core::error::DictationError::ApplicationLaunchError(format!(
                "Failed to start Windows {command} worker: {error}"
            ))
        })?
        .join()
        .map_err(|_| {
            sagascript_core::error::DictationError::TranscriptionFailed(format!(
                "Windows {command} worker terminated unexpectedly"
            ))
        })?
}

#[cfg(not(target_os = "windows"))]
fn run_inference_command(
    _command: &'static str,
    task: impl FnOnce() -> Result<(), CliError>,
) -> Result<(), CliError> {
    task()
}

fn formats(out: &Out) -> Result<(), DictationError> {
    use sagascript_core::audio::decoder::SUPPORTED_EXTENSIONS;

    outln!(out, "Supported audio/video formats:")?;
    for ext in SUPPORTED_EXTENSIONS {
        outln!(out, "  .{ext}")?;
    }
    Ok(())
}

/// clap_complete panics when its writer fails, so the script is rendered in
/// memory and written through `out` (a closed pipe then ends the run quietly).
fn generate_completions<G: Generator>(gen: G, out: &Out) -> Result<(), DictationError> {
    let mut script = Vec::new();
    clap_complete::generate(gen, &mut Cli::command(), "sagascript", &mut script);
    out.bytes(&script)?;
    Ok(())
}

fn generate_manpages(dir: Option<PathBuf>, out: &Out) -> Result<(), DictationError> {
    let cmd = Cli::command();

    let map_err = |e: std::io::Error| {
        DictationError::SettingsError(format!("Failed to generate man pages: {e}"))
    };

    match dir {
        Some(dir) => {
            std::fs::create_dir_all(&dir).map_err(|e| {
                DictationError::SettingsError(format!(
                    "Failed to create directory '{}': {e}",
                    dir.display()
                ))
            })?;

            // Generate man pages for root command and all subcommands
            render_manpage_tree(&cmd, &dir, out).map_err(map_err)?;

            Ok(())
        }
        None => {
            // Write just the root man page to stdout
            let man = clap_mangen::Man::new(cmd);
            let mut buf = Vec::new();
            man.render(&mut buf).map_err(map_err)?;
            out.bytes(&buf)?;
            Ok(())
        }
    }
}

fn render_manpage_tree(
    cmd: &clap::Command,
    dir: &PathBuf,
    out: &Out,
) -> Result<(), std::io::Error> {
    let man = clap_mangen::Man::new(cmd.clone());
    let name = cmd.get_name().replace(' ', "-");
    let path = dir.join(format!("{name}.1"));
    let mut file = std::fs::File::create(&path)?;
    man.render(&mut file)?;
    errln!(out, "Generated: {}", path.display());

    for sub in cmd.get_subcommands() {
        if sub.get_name() == "help" {
            continue;
        }
        let mut sub = sub.clone();
        let full_name = format!("{}-{}", cmd.get_name(), sub.get_name());
        sub = sub.name(&full_name);
        render_manpage_tree(&sub, dir, out)?;
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_inference_command_has_a_large_named_worker_stack() {
        run_inference_command("stack-test", || {
            let stack_probe = [0_u8; 4 * 1024 * 1024];
            assert_eq!(
                std::thread::current().name(),
                Some("sagascript-cli-stack-test")
            );
            std::hint::black_box(&stack_probe);
            Ok(())
        })
        .unwrap();
    }

    #[test]
    fn log_filter_suppresses_native_diagnostics_by_default() {
        assert_eq!(effective_log_filter(None, "warn"), DEFAULT_CLI_LOG_FILTER);
        assert_eq!(
            effective_log_filter(Some("info"), "warn"),
            format!("info,{NATIVE_LOG_SUPPRESSION}")
        );
        assert_eq!(
            effective_log_filter(Some("  "), "info"),
            format!("info,{NATIVE_LOG_SUPPRESSION}")
        );
    }

    #[test]
    fn log_filter_preserves_explicit_native_diagnostics_opt_in() {
        let configured = "warn,whisper_rs=info";
        assert_eq!(effective_log_filter(Some(configured), "warn"), configured);
    }

    #[test]
    fn transcription_progress_bar_never_renders_outside_zero_to_one_hundred() {
        let progress = indicatif::ProgressBar::new(100);

        set_transcription_progress(&progress, 101);
        assert_eq!(progress.position(), 100);

        set_transcription_progress(&progress, -1);
        assert_eq!(progress.position(), 0);
    }

    #[test]
    fn long_version_identifies_the_exact_build() {
        assert!(LONG_VERSION.contains(env!("CARGO_PKG_VERSION")));
        assert!(LONG_VERSION.contains("git "));
        assert!(LONG_VERSION.contains("built "));

        // The release shape `(git X, built D)` is parsed by the release identity gates.
        if BUILD_PROFILE == "release" {
            assert!(LONG_VERSION.ends_with(")") && !LONG_VERSION.contains("debug build"));
        } else {
            assert!(LONG_VERSION.ends_with(", debug build)"));
        }

        let command = Cli::command();
        assert_eq!(command.get_long_version(), Some(LONG_VERSION));
    }

    #[test]
    fn benchmark_dictation_is_discoverable_with_gate_arguments() {
        let command = Cli::command();
        let benchmark = command
            .find_subcommand("benchmark-dictation")
            .expect("benchmark-dictation should be a root subcommand");
        assert!(benchmark
            .get_arguments()
            .any(|arg| arg.get_id() == "language"));
        assert!(benchmark
            .get_arguments()
            .any(|arg| arg.get_id() == "iterations"));
        assert!(benchmark
            .get_arguments()
            .any(|arg| arg.get_id() == "max_warm_ms"));
        assert!(benchmark
            .get_arguments()
            .any(|arg| arg.get_id() == "expect_word"));
    }

    #[test]
    fn removed_presenter_command_is_not_discoverable_or_parseable() {
        let command = Cli::command();
        assert!(command.find_subcommand("presenter").is_none());
        assert!(Cli::try_parse_from(["sagascript", "presenter", "start"]).is_err());
        for marker in [
            "--presenter-start",
            "--presenter-start=swedish",
            "--presenter-finish",
            "--presenter-cancel",
        ] {
            let error = Cli::try_parse_from(["sagascript", marker])
                .err()
                .expect("retired marker must be rejected");
            assert_eq!(error.exit_code(), 2);
        }
    }

    // -- Completions generation --

    #[test]
    fn completions_generate_bash() {
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Bash, &mut Cli::command(), "sagascript", &mut buf);
        assert!(!buf.is_empty(), "bash completions should not be empty");
        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("sagascript"),
            "should reference the binary name"
        );
    }

    #[test]
    fn completions_generate_zsh() {
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Zsh, &mut Cli::command(), "sagascript", &mut buf);
        assert!(!buf.is_empty(), "zsh completions should not be empty");
    }

    #[test]
    fn completions_generate_fish() {
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Fish, &mut Cli::command(), "sagascript", &mut buf);
        assert!(!buf.is_empty(), "fish completions should not be empty");
    }

    #[test]
    fn completions_generate_powershell() {
        let mut buf = Vec::new();
        clap_complete::generate(
            Shell::PowerShell,
            &mut Cli::command(),
            "sagascript",
            &mut buf,
        );
        assert!(
            !buf.is_empty(),
            "powershell completions should not be empty"
        );
    }

    #[test]
    fn completions_generate_elvish() {
        let mut buf = Vec::new();
        clap_complete::generate(Shell::Elvish, &mut Cli::command(), "sagascript", &mut buf);
        assert!(!buf.is_empty(), "elvish completions should not be empty");
    }

    // -- Man page rendering --

    #[test]
    fn manpage_renders_root() {
        let cmd = Cli::command();
        let man = clap_mangen::Man::new(cmd);
        let mut buf = Vec::new();
        man.render(&mut buf).expect("root man page should render");
        let output = String::from_utf8(buf).unwrap();
        assert!(
            output.contains("sagascript"),
            "man page should contain binary name"
        );
    }

    #[test]
    fn manpage_renders_all_subcommands_to_dir() {
        let temp = sagascript_testsupport::TempDir::new();
        let dir = temp.path().to_path_buf();

        let cmd = Cli::command();
        let (out, captured) = Out::capture();
        render_manpage_tree(&cmd, &dir, &out).expect("man page tree should render");
        assert!(
            captured.stderr().starts_with(&format!(
                "Generated: {}\n",
                dir.join("sagascript.1").display()
            )),
            "each page is reported on stderr: {}",
            captured.stderr()
        );
        assert_eq!(captured.stdout(), "");

        // Root page must exist
        assert!(dir.join("sagascript.1").exists(), "root man page missing");

        // Subcommand pages
        let expected = [
            "sagascript-transcribe.1",
            #[cfg(feature = "record")]
            "sagascript-record.1",
            "sagascript-list-models.1",
            "sagascript-download-model.1",
            "sagascript-config.1",
            "sagascript-formats.1",
            "sagascript-completions.1",
            "sagascript-manpages.1",
        ];
        for name in expected {
            assert!(dir.join(name).exists(), "missing man page: {name}");
        }

        // Nested config subcommand pages
        let config_subs = [
            "sagascript-config-list.1",
            "sagascript-config-get.1",
            "sagascript-config-set.1",
            "sagascript-config-reset.1",
            "sagascript-config-path.1",
        ];
        for name in config_subs {
            assert!(dir.join(name).exists(), "missing config man page: {name}");
        }
    }

    // -- Help text content --

    fn get_long_help(cmd: &clap::Command) -> String {
        cmd.clone().render_long_help().to_string()
    }

    #[test]
    fn root_help_contains_examples() {
        let help = get_long_help(&Cli::command());
        assert!(
            help.contains("EXAMPLES:"),
            "root help should contain EXAMPLES section"
        );
        assert!(
            help.contains("sagascript transcribe"),
            "root help should show transcribe example"
        );
        #[cfg(feature = "record")]
        assert!(
            help.contains("sagascript record"),
            "root help should show record example"
        );
    }

    #[test]
    fn root_help_contains_auto_detect_caveat() {
        let help = get_long_help(&Cli::command());
        assert!(
            help.contains("Auto-detect uses a generic multilingual model"),
            "root help should warn about auto-detect accuracy: {help}"
        );
    }

    #[test]
    fn transcribe_help_contains_examples() {
        let cmd = Cli::command();
        let sub = cmd
            .find_subcommand("transcribe")
            .expect("transcribe subcommand missing");
        let help = get_long_help(sub);
        assert!(
            help.contains("EXAMPLES:"),
            "transcribe help should contain EXAMPLES"
        );
        assert!(
            help.contains("--json"),
            "transcribe help should mention --json"
        );
    }

    #[test]
    fn transcribe_help_contains_auto_detect_caveat() {
        let cmd = Cli::command();
        let sub = cmd.find_subcommand("transcribe").unwrap();
        let help = get_long_help(sub);
        assert!(
            help.contains("auto uses a generic multilingual model"),
            "transcribe help should warn about auto-detect"
        );
    }

    #[test]
    fn transcribe_help_documents_rerun_model_comparison_and_interrupt() {
        // #234 (CLI parity) + #235 (model A/B): the transcribe help must
        // document re-running one file, --model/--beam variants, and that
        // Ctrl+C never wedges the next run (fresh in-process backend).
        let cmd = Cli::command();
        let sub = cmd
            .find_subcommand("transcribe")
            .expect("transcribe subcommand missing");
        let help = get_long_help(sub);
        assert!(
            help.contains("Re-run the same file"),
            "transcribe help should document re-run"
        );
        assert!(
            help.contains("--model"),
            "transcribe help should document --model variants"
        );
        assert!(
            help.contains("--beam"),
            "transcribe help should document --beam variants"
        );
        assert!(
            help.contains("Ctrl+C"),
            "transcribe help should document interruption"
        );
        assert!(
            help.contains("fresh in-process model backend"),
            "transcribe help should describe the fresh process: {help}"
        );
    }

    #[test]
    fn config_set_help_explains_auto_paste_permission_requirement() {
        let cmd = Cli::command();
        let config = cmd.find_subcommand("config").unwrap();
        let set = config.find_subcommand("set").unwrap();
        let help = get_long_help(set);
        assert!(
            help.contains("enabling requires Accessibility approval for the installed GUI"),
            "config set help should explain the auto-paste permission requirement"
        );
    }

    /// Batch-only builds must not advertise the absent `record` subcommand
    /// anywhere in the root help (workflow, examples) — the batch contract
    /// is "no record", and stale mentions would send users to a command
    /// that doesn't exist.
    #[cfg(not(feature = "record"))]
    #[test]
    fn record_fully_absent_without_feature() {
        let mut cmd = Cli::command();
        assert!(
            cmd.find_subcommand("record").is_none(),
            "record subcommand must not exist without the record feature"
        );
        let help = cmd.render_long_help().to_string();
        assert!(
            !help.contains("sagascript record"),
            "root help must not mention 'sagascript record' without the record feature"
        );
    }

    #[cfg(feature = "record")]
    #[test]
    fn record_help_contains_examples() {
        let cmd = Cli::command();
        let sub = cmd
            .find_subcommand("record")
            .expect("record subcommand missing");
        let help = get_long_help(sub);
        assert!(
            help.contains("EXAMPLES:"),
            "record help should contain EXAMPLES"
        );
        assert!(help.contains("Ctrl+C"), "record help should mention Ctrl+C");
        for flag in ["--quality", "--dir", "--name", "--transcribe"] {
            assert!(help.contains(flag), "record help should describe {flag}");
        }
        assert!(help.contains("RECORDER MODE"));
        assert!(help.contains("sagascript record --quality lossless"));
    }

    #[test]
    fn recordings_help_lists_every_action_with_examples() {
        let cmd = Cli::command();
        let sub = cmd
            .find_subcommand("recordings")
            .expect("recordings subcommand missing");
        let help = get_long_help(sub);
        assert!(help.contains("EXAMPLES:"));
        let mut actions = vec!["list", "show", "export", "recover", "delete"];
        if cfg!(feature = "record") {
            actions.push("transcribe");
        }
        for action in actions {
            let action_cmd = sub
                .find_subcommand(action)
                .unwrap_or_else(|| panic!("recordings {action} missing"));
            assert!(
                get_long_help(action_cmd).contains("EXAMPLES:"),
                "recordings {action} help should contain EXAMPLES"
            );
        }
        let delete = get_long_help(sub.find_subcommand("delete").unwrap());
        assert!(delete.contains("--yes") && delete.contains("Trash"));
    }

    #[test]
    fn all_subcommands_have_long_about() {
        let cmd = Cli::command();
        for sub in cmd.get_subcommands() {
            if sub.get_name() == "help" {
                continue;
            }
            assert!(
                sub.get_long_about().is_some(),
                "subcommand '{}' is missing long_about",
                sub.get_name()
            );
        }
    }

    // -- Clap arg parsing --

    #[test]
    fn parse_transcribe_minimal() {
        let cli = Cli::try_parse_from(["sagascript", "transcribe", "file.wav"]).unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(args.files, vec![PathBuf::from("file.wav")]);
                assert!(args.language.is_none());
                assert!(args.model.is_none());
                assert!(!args.json);
                assert!(!args.jsonl);
                assert!(!args.recursive);
                assert!(!args.fail_fast);
                assert!(!args.clipboard);
            }
            other => panic!(
                "expected Transcribe, got {:?}",
                std::mem::discriminant(&other)
            ),
        }
    }

    #[test]
    fn parse_transcribe_all_flags() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "meeting.mp3",
            "--language",
            "sv",
            "--model",
            "kb-whisper-base",
            "--json",
            "--clipboard",
            "--prompt",
            "Notre Dame, Sara",
            "--correct-hints",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(args.files, vec![PathBuf::from("meeting.mp3")]);
                assert_eq!(args.language.as_deref(), Some("sv"));
                assert_eq!(args.model.as_deref(), Some("kb-whisper-base"));
                assert!(args.json);
                assert!(args.clipboard);
                assert_eq!(args.prompt.as_deref(), Some("Notre Dame, Sara"));
                assert!(args.prompt_file.is_none());
                assert!(args.correct_hints);
            }
            _ => panic!("expected Transcribe"),
        }
    }

    #[cfg(feature = "diarization")]
    #[test]
    fn diarization_cache_requires_diarization() {
        assert!(Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "meeting.m4a",
            "--diarize-cache",
            "analysis.json",
        ])
        .is_err());

        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "meeting.m4a",
            "--diarize",
            "--diarize-cache",
            "analysis.json",
        ])
        .unwrap();
        let Command::Transcribe(args) = cli.command.unwrap() else {
            panic!("expected Transcribe");
        };
        assert_eq!(args.diarize_cache, Some(PathBuf::from("analysis.json")));
    }

    #[test]
    fn parse_transcribe_batch_flags_and_inputs() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "one.wav",
            "recordings",
            "--recursive",
            "--jsonl",
            "--fail-fast",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(
                    args.files,
                    vec![PathBuf::from("one.wav"), PathBuf::from("recordings")]
                );
                assert!(args.recursive);
                assert!(args.jsonl);
                assert!(args.fail_fast);
            }
            _ => panic!("expected Transcribe"),
        }
    }

    #[test]
    fn parse_transcribe_hint_alias() {
        // --hint is a visible alias of --prompt and populates the same field.
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "f.wav",
            "--hint",
            "Estrid, Grimnir",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(args.prompt.as_deref(), Some("Estrid, Grimnir"));
            }
            _ => panic!("expected Transcribe"),
        }
    }

    #[test]
    fn parse_transcribe_prompt_file() {
        // --hint-file is a visible alias of --prompt-file.
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "f.wav",
            "--hint-file",
            "vocab.txt",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(args.prompt_file, Some(PathBuf::from("vocab.txt")));
                assert!(args.prompt.is_none());
            }
            _ => panic!("expected Transcribe"),
        }
    }

    #[test]
    fn parse_transcribe_prompt_and_file_conflict() {
        // --prompt and --prompt-file are mutually exclusive.
        let result = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "f.wav",
            "--prompt",
            "inline",
            "--prompt-file",
            "vocab.txt",
        ]);
        assert!(
            result.is_err(),
            "expected --prompt + --prompt-file to conflict"
        );
    }

    #[test]
    fn parse_transcribe_correct_hints_requires_json() {
        let result = Cli::try_parse_from(["sagascript", "transcribe", "f.wav", "--correct-hints"]);
        assert!(
            result.is_err(),
            "expected --correct-hints to require --json"
        );
    }

    #[test]
    fn parse_transcribe_correct_names_requires_json() {
        assert!(
            Cli::try_parse_from(["sagascript", "transcribe", "f.wav", "--correct-names"]).is_err()
        );
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "f.wav",
            "--json",
            "--correct-names",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => assert!(args.correct_names),
            _ => panic!("expected transcribe"),
        }
    }

    #[test]
    fn parse_transcribe_short_flags() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "transcribe",
            "f.wav",
            "-l",
            "en",
            "-m",
            "base.en",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Transcribe(args) => {
                assert_eq!(args.language.as_deref(), Some("en"));
                assert_eq!(args.model.as_deref(), Some("base.en"));
            }
            _ => panic!("expected Transcribe"),
        }
    }

    #[cfg(feature = "record")]
    #[test]
    fn parse_record_minimal() {
        let cli = Cli::try_parse_from(["sagascript", "record"]).unwrap();
        match cli.command.unwrap() {
            Command::Record(args) => {
                assert!(args.language.is_none());
                assert!(args.model.is_none());
                assert!(args.duration.is_none());
                assert!(args.output.is_none());
                assert!(!args.json);
                assert!(!args.clipboard);
                assert!(args.prompt.is_none());
                assert!(args.prompt_file.is_none());
            }
            _ => panic!("expected Record"),
        }
    }

    #[cfg(feature = "record")]
    #[test]
    fn parse_record_all_flags() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "record",
            "--language",
            "no",
            "--model",
            "nb-whisper-base",
            "--duration",
            "30.5",
            "--output",
            "capture.wav",
            "--json",
            "--clipboard",
            "--hint",
            "Notre Dame, Sara",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Record(args) => {
                assert_eq!(args.language.as_deref(), Some("no"));
                assert_eq!(args.model.as_deref(), Some("nb-whisper-base"));
                assert!((args.duration.unwrap() - 30.5).abs() < f64::EPSILON);
                assert_eq!(args.output.as_deref(), Some("capture.wav"));
                assert!(args.json);
                assert!(args.clipboard);
                // --hint populates the same `prompt` field as --prompt.
                assert_eq!(args.prompt.as_deref(), Some("Notre Dame, Sara"));
            }
            _ => panic!("expected Record"),
        }
    }

    #[test]
    fn parse_glossary_add_with_repeated_aliases() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "glossary",
            "add",
            "OpenRouter",
            "--alias",
            "open router",
            "--alias",
            "open vrouter",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Glossary(args) => match args.action {
                glossary::GlossaryAction::Add {
                    term,
                    aliases,
                    profile,
                } => {
                    assert_eq!(term, "OpenRouter");
                    assert_eq!(aliases, vec!["open router", "open vrouter"]);
                    assert!(profile.is_none());
                }
                _ => panic!("expected glossary add"),
            },
            _ => panic!("expected Glossary"),
        }
    }

    #[test]
    fn parse_profile_glossary_path() {
        let cli = Cli::try_parse_from(["sagascript", "glossary", "path", "--profile", "swedish"])
            .unwrap();
        match cli.command.unwrap() {
            Command::Glossary(args) => match args.action {
                glossary::GlossaryAction::Path { profile } => {
                    assert_eq!(profile.as_deref(), Some("swedish"));
                }
                _ => panic!("expected glossary path"),
            },
            _ => panic!("expected Glossary"),
        }
    }

    #[test]
    fn parse_glossary_suggest_is_dry_run_by_default_and_profile_scoped() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "glossary",
            "suggest",
            "heard.txt",
            "--corrected",
            "corrected.txt",
            "--profile",
            "swedish",
            "--json",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Glossary(args) => match args.action {
                glossary::GlossaryAction::Suggest {
                    heard,
                    corrected,
                    profile,
                    json,
                    apply,
                } => {
                    assert_eq!(heard, PathBuf::from("heard.txt"));
                    assert_eq!(corrected, PathBuf::from("corrected.txt"));
                    assert_eq!(profile.as_deref(), Some("swedish"));
                    assert!(json);
                    assert!(!apply);
                }
                _ => panic!("expected glossary suggest"),
            },
            _ => panic!("expected Glossary"),
        }
    }

    #[test]
    fn parse_glossary_suggest_without_profile_uses_default_at_execution() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "glossary",
            "suggest",
            "heard.txt",
            "--corrected",
            "corrected.txt",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Glossary(args) => match args.action {
                glossary::GlossaryAction::Suggest { profile, .. } => assert!(profile.is_none()),
                _ => panic!("expected glossary suggest"),
            },
            _ => panic!("expected Glossary"),
        }
    }

    #[test]
    fn parse_list_models_with_language() {
        let cli = Cli::try_parse_from(["sagascript", "list-models", "-l", "sv"]).unwrap();
        match cli.command.unwrap() {
            Command::ListModels(args) => {
                assert_eq!(args.language.as_deref(), Some("sv"));
            }
            _ => panic!("expected ListModels"),
        }
    }

    #[test]
    fn parse_download_model() {
        let cli = Cli::try_parse_from(["sagascript", "download-model", "base.en"]).unwrap();
        match cli.command.unwrap() {
            Command::DownloadModel(args) => {
                assert_eq!(args.model, "base.en");
            }
            _ => panic!("expected DownloadModel"),
        }
    }

    #[test]
    fn parse_open_gui() {
        let cli = Cli::try_parse_from(["sagascript", "open"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Open)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn parse_update_command() {
        let cli = Cli::try_parse_from(["sagascript", "update"]).unwrap();
        assert!(matches!(cli.command, Some(Command::Update)));
    }

    #[test]
    fn parse_config_set() {
        let cli = Cli::try_parse_from(["sagascript", "config", "set", "language", "sv"]).unwrap();
        match cli.command.unwrap() {
            Command::Config(args) => match args.action {
                config::ConfigAction::Set { key, value } => {
                    assert_eq!(key, "language");
                    assert_eq!(value, "sv");
                }
                _ => panic!("expected ConfigAction::Set"),
            },
            _ => panic!("expected Config"),
        }
    }

    #[test]
    fn parse_config_reset_all() {
        let cli = Cli::try_parse_from(["sagascript", "config", "reset"]).unwrap();
        match cli.command.unwrap() {
            Command::Config(args) => match args.action {
                config::ConfigAction::Reset { key } => {
                    assert!(key.is_none(), "reset without key should be None");
                }
                _ => panic!("expected ConfigAction::Reset"),
            },
            _ => panic!("expected Config"),
        }
    }

    #[test]
    fn parse_config_profile_create() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "config",
            "profiles",
            "create",
            "swedish",
            "--name",
            "Swedish",
            "--hotkey",
            "Option+Space",
            "--language",
            "sv",
            "--model",
            "pianissimo-sv",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Config(args) => match args.action {
                config::ConfigAction::Profiles {
                    action:
                        config::ProfileAction::Create {
                            id,
                            name,
                            hotkey,
                            language,
                            model,
                            ..
                        },
                } => {
                    assert_eq!(id, "swedish");
                    assert_eq!(name.as_deref(), Some("Swedish"));
                    assert_eq!(hotkey.as_deref(), Some("Option+Space"));
                    assert_eq!(language, "sv");
                    assert_eq!(model.as_deref(), Some("pianissimo-sv"));
                }
                _ => panic!("expected profile create"),
            },
            _ => panic!("expected Config"),
        }
    }

    #[test]
    fn parse_config_profile_add_explicit_shortcuts() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "config",
            "profiles",
            "add",
            "swedish",
            "--name",
            "Swedish",
            "--push-to-talk-shortcut",
            "Control+Shift+P",
            "--toggle-shortcut",
            "Control+Shift+T",
            "--language",
            "sv",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Config(args) => match args.action {
                config::ConfigAction::Profiles {
                    action:
                        config::ProfileAction::Create {
                            id,
                            hotkey,
                            push_to_talk_shortcut,
                            toggle_shortcut,
                            ..
                        },
                } => {
                    assert_eq!(id, "swedish");
                    assert!(hotkey.is_none());
                    assert_eq!(push_to_talk_shortcut.as_deref(), Some("Control+Shift+P"));
                    assert_eq!(toggle_shortcut.as_deref(), Some("Control+Shift+T"));
                }
                _ => panic!("expected profile add"),
            },
            _ => panic!("expected Config"),
        }
    }

    #[test]
    fn parse_config_profile_set_clear_explicit_shortcuts() {
        let cli = Cli::try_parse_from([
            "sagascript",
            "config",
            "profiles",
            "set",
            "swedish",
            "--clear-push-to-talk-shortcut",
            "--clear-toggle-shortcut",
        ])
        .unwrap();
        match cli.command.unwrap() {
            Command::Config(args) => match args.action {
                config::ConfigAction::Profiles {
                    action:
                        config::ProfileAction::Update {
                            id,
                            clear_push_to_talk_shortcut,
                            clear_toggle_shortcut,
                            ..
                        },
                } => {
                    assert_eq!(id, "swedish");
                    assert!(clear_push_to_talk_shortcut);
                    assert!(clear_toggle_shortcut);
                }
                _ => panic!("expected profile set"),
            },
            _ => panic!("expected Config"),
        }
    }

    #[test]
    fn parse_completions() {
        let cli = Cli::try_parse_from(["sagascript", "completions", "zsh"]).unwrap();
        match cli.command.unwrap() {
            Command::Completions { shell } => {
                assert_eq!(shell, Shell::Zsh);
            }
            _ => panic!("expected Completions"),
        }
    }

    #[test]
    fn parse_manpages_with_dir() {
        let cli = Cli::try_parse_from(["sagascript", "manpages", "--dir", "/tmp/man"]).unwrap();
        match cli.command.unwrap() {
            Command::Manpages { dir } => {
                assert_eq!(dir, Some(PathBuf::from("/tmp/man")));
            }
            _ => panic!("expected Manpages"),
        }
    }

    #[test]
    fn parse_no_subcommand_is_none() {
        let cli = Cli::try_parse_from(["sagascript"]).unwrap();
        assert!(
            cli.command.is_none(),
            "no subcommand should yield None (GUI mode)"
        );
    }

    #[test]
    fn parse_unknown_subcommand_is_error() {
        let result = Cli::try_parse_from(["sagascript", "nonexistent"]);
        assert!(result.is_err());
    }

    // -- Exit codes of run_with, in-process (#364) --

    fn run_captured(args: &[&str]) -> (Exit, output::Captured) {
        let cli = Cli::try_parse_from(std::iter::once("sagascript").chain(args.iter().copied()))
            .expect("valid arguments");
        let (out, captured) = Out::capture();
        (run_with(cli, &out), captured)
    }

    #[test]
    fn run_with_succeeds_with_the_result_on_stdout() {
        let (exit, captured) = run_captured(&["formats"]);
        assert_eq!(exit, Exit::Success);
        assert_eq!(exit.code(), 0);
        assert!(
            captured
                .stdout()
                .starts_with("Supported audio/video formats:\n  .wav\n  .mp3\n"),
            "{}",
            captured.stdout()
        );
        assert_eq!(captured.stderr(), "");
    }

    #[test]
    fn run_with_reports_a_failed_command_on_stderr_with_exit_one() {
        let temp = sagascript_testsupport::TempDir::new();
        let missing = temp.join("missing-events.jsonl");
        let (exit, captured) =
            run_captured(&["latency-report", "--input", missing.to_str().unwrap()]);
        assert_eq!(exit, Exit::Failure);
        assert_eq!(exit.code(), 1);
        assert_eq!(captured.stdout(), "");
        assert_eq!(
            captured.stderr(),
            "Error: File decode error: latency-report input could not be opened (NotFound)\n"
        );
    }

    #[test]
    fn run_with_without_a_subcommand_is_a_usage_error() {
        let (out, captured) = Out::capture();
        let exit = run_with(Cli { command: None }, &out);
        assert_eq!(exit, Exit::Usage);
        assert_eq!(exit.code(), 2);
        assert_eq!(captured.stdout(), "");
        assert!(captured.stderr().starts_with("Error: "));
    }

    #[test]
    fn run_with_reports_a_failed_check_with_exit_three_after_its_report() {
        let temp = sagascript_testsupport::TempDir::new();
        let input = temp.join("events.jsonl");
        std::fs::write(&input, "").unwrap();
        let (exit, captured) = run_captured(&[
            "latency-report",
            "--input",
            input.to_str().unwrap(),
            "--budget-length",
            "short",
            "--max-warm-p95-ms",
            "100",
        ]);
        assert_eq!(exit, Exit::CheckFailed);
        assert_eq!(exit.code(), 3);
        let report: serde_json::Value =
            serde_json::from_str(&captured.stdout()).expect("the report is on stdout");
        assert_eq!(report["budget"]["passed"], false);
        assert_eq!(
            captured.stderr(),
            "Error: Settings error: latency budget check failed\n"
        );
    }

    #[test]
    fn run_with_reports_an_unready_reference_qualification_with_exit_three() {
        let temp = sagascript_testsupport::TempDir::new();
        let reference = temp.join("reference.json");
        let manifest = temp.join("manifest.json");
        std::fs::write(&reference, "{\"not\":\"a reference\"}").unwrap();
        std::fs::write(&manifest, "{\"not\":\"a manifest\"}").unwrap();
        let (exit, captured) = run_captured(&[
            "diarization",
            "reference-qualify",
            reference.to_str().unwrap(),
            "--manifest",
            manifest.to_str().unwrap(),
        ]);
        assert_eq!(exit, Exit::CheckFailed);
        assert_eq!(exit.code(), 3);
        let report: serde_json::Value =
            serde_json::from_str(&captured.stdout()).expect("the report is on stdout");
        assert_eq!(report["status"], "invalid-input");
        assert_eq!(
            captured.stderr(),
            "Error: Transcription failed: reference qualification is not ready\n"
        );
    }

    #[test]
    fn run_with_ends_quietly_with_zero_when_stdout_is_closed() {
        use crate::output::test_writers::ClosedPipe;
        for args in [&["formats"][..], &["completions", "bash"], &["manpages"]] {
            let cli =
                Cli::try_parse_from(std::iter::once("sagascript").chain(args.iter().copied()))
                    .unwrap();
            let (out, captured) = Out::capture_stderr(ClosedPipe);
            let exit = run_with(cli, &out);
            assert_eq!(exit, Exit::StdoutClosed, "{args:?}");
            assert_eq!(exit.code(), 0, "{args:?}");
            assert_eq!(captured.stderr(), "", "{args:?}");
        }
    }

    #[test]
    fn run_with_keeps_a_failed_budget_when_stdout_is_closed() {
        use crate::output::test_writers::ClosedPipe;
        let temp = sagascript_testsupport::TempDir::new();
        let input = temp.join("events.jsonl");
        std::fs::write(&input, "").unwrap();
        let cli = |extra: &[&str]| {
            let mut args = vec![
                "sagascript".to_owned(),
                "latency-report".to_owned(),
                "--input".to_owned(),
                input.to_str().unwrap().to_owned(),
            ];
            args.extend(extra.iter().map(|arg| (*arg).to_owned()));
            Cli::try_parse_from(args).unwrap()
        };

        // The reader leaving does not change whether the budget passed.
        let (out, captured) = Out::capture_stderr(ClosedPipe);
        let exit = run_with(
            cli(&["--budget-length", "short", "--max-warm-p95-ms", "100"]),
            &out,
        );
        assert_eq!(exit, Exit::CheckFailed);
        assert_eq!(
            captured.stderr(),
            "Error: Settings error: latency budget check failed\n"
        );

        // Without a budget there is no verdict: a closed reader ends it quietly.
        let (out, captured) = Out::capture_stderr(ClosedPipe);
        assert_eq!(run_with(cli(&[]), &out), Exit::StdoutClosed);
        assert_eq!(captured.stderr(), "");
    }

    #[test]
    fn run_with_fails_with_the_cause_when_stdout_cannot_be_written() {
        use crate::output::test_writers::FullDisk;
        let cli = Cli::try_parse_from(["sagascript", "formats"]).unwrap();
        let (out, captured) = Out::capture_stderr(FullDisk);
        let exit = run_with(cli, &out);
        assert_eq!(exit, Exit::Failure);
        assert_eq!(
            captured.stderr(),
            "Error: could not write to stdout: No space left on device\n"
        );
    }

    #[test]
    fn run_with_writes_an_error_object_for_a_failed_json_command() {
        let temp = sagascript_testsupport::TempDir::new();
        let heard = temp.join("heard.txt");
        std::fs::write(&heard, "heard\n").unwrap();
        let corrected = temp.join("missing-corrected.txt");
        let (exit, captured) = run_captured(&[
            "glossary",
            "suggest",
            heard.to_str().unwrap(),
            "--corrected",
            corrected.to_str().unwrap(),
            "--json",
        ]);
        assert_eq!(exit, Exit::Failure);
        let error: serde_json::Value =
            serde_json::from_str(&captured.stdout()).expect("one JSON document on stdout");
        assert_eq!(error["status"], "error");
        assert_eq!(error["code"], "settings_error");
        assert!(error["error"]
            .as_str()
            .unwrap()
            .starts_with("Settings error: Failed to read corrected transcript"));
        assert_eq!(
            captured.stderr(),
            format!("Error: {}\n", error["error"].as_str().unwrap())
        );
    }
}
