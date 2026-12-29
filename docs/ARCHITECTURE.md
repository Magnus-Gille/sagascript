# Sagascript architecture

A map for agents and humans: what lives where, how the four main flows move through the
code, which threads and locks are involved, which feature flags exist, and where tests run.
It describes the code as it is; lines starting with **Planned:** link the issue that will
change a mechanism. Read [AGENTS.md](../AGENTS.md) first for the invariants and the
verification commands, [docs/recipes/](recipes/README.md) for step-by-step changes and
[docs/adr/](adr/README.md) for the reasons behind the rules.

## 1. Repository map

| Path | Responsibility |
|---|---|
| `src/` | Svelte 5 frontend (runes). `App.svelte` picks the view from the URL: `?overlay`, `?onboarding`, otherwise Settings. |
| `src/lib/api.ts`, `src/lib/meeting-reprocessing-api.ts` | The only `invoke` wrappers, plus hand-written TypeScript copies of Rust DTOs (`Settings`, `HotkeyProfile`, …). |
| `src/lib/ipc-contract.generated.ts`, `src/lib/events.ts` | The IPC surface: `CommandMap`, generated from the Rust command signatures, and `EventMap`, the payload of every event the frontend listens for ([contracts/README.md](../contracts/README.md)). |
| `src/lib/*.svelte` | `Settings.svelte` (the shell of the Settings window; its tabs and controllers are in `src/lib/settings/`), `Onboarding.svelte`, `Overlay.svelte`, `FileTranscription.svelte`, `Meeting*.svelte`, `TranscriptionStages.svelte`. |
| `src/lib/*.ts`, `src/lib/*.js` | DOM-free logic (reducers, queues, update recovery), tested by Vitest next to the module and by the remaining `scripts/test-*.mjs`. |
| `src/lib/settings/` | The Settings window behind its shell `Settings.svelte` ([SAGA-379](https://tickets.gille.ai/gille/browse/SAGA-379/)), each part with its tests next to it. `tabs.ts` holds `SETTINGS_TABS`, the one list of tabs (id, label, panel component, whether the panel stays mounted): the tab strip, `TabPanel.svelte`, the tray's `navigate_tab` and the URL's `?tab=` all go by it, so a new panel is one component and one entry ([recipe](recipes/add-settings-tab.md)). The panels (`DictateTab.svelte`, `TranscribeTab.svelte`, and `SettingsTab.svelte` with `GlossaryEditor.svelte` and `AdvancedPanel.svelte`) take `{ win, active }` and are views; `QueueStatus.svelte` and `DownloadStatusBar.svelte` are the parts of the shell that show on every tab. State and logic are controllers, wired together by `settingsWindow.svelte.ts` (`SettingsWindow`, the composition root: it creates them and registers the window's listeners, effects and startup reads): `settingsSession.svelte.ts` (the settings as shown, the reads that confirm them, `apply`/`applyScalar`/`save`), `tabRouter.svelte.ts` (the active tab, the leave guard of the dictionary editor, the hold a language change puts on the tabs), `hotkeyProfiles.svelte.ts`, `profileModels.svelte.ts` and `dictation.svelte.ts` (Dictate), `fileQueue.svelte.ts` and `fileModel.svelte.ts` (Transcribe), `modelDownloads.svelte.ts` (`SettingsModelDownloads`: the one running download, its progress and the messages under a profile's model and the file model, on top of `models.svelte.ts`) and `updateRecovery.svelte.ts` (`UpdateRecoveryController`: the one write queue for update-recovery.json, the startup restore, the snapshot for `update-preparing`, delivery cleanup and discard; the backend commands are injected, and `dictation` and `fileQueue` are its two ports). `languageLabel.ts` is shared by the panels. |
| `src/lib/tauri-events.svelte.ts`, `models.svelte.ts`, `permissions.ts`, `platform.ts` | Shared by the windows. Tauri events are only listened to through `useTauriEvent`/`useDragDropEvent`/`subscribeTauriEvent` (they own the unlisten; ESLint forbids raw `listen()` in `src/`) and take their payload types from `EventMap` in `events.ts`; `models.svelte.ts` holds `PIANISSIMO_ID` and `downloadModelById`; `permissions.ts` the macOS Accessibility request and wait; `platform.ts` one `get_platform` lookup per window. |
| `src-tauri/src/` | App crate `sagascript`: CLI dispatch, Tauri shell, tray, hotkeys, paste, overlay, updater, Tauri commands. |
| `src-tauri/crates/sagascript-core/` | Library: audio decode/resample/capture, Whisper and Pianissimo transcription, engine-host client, model catalog (`models/`), settings store, model downloads, diarization (`diarization/`), shared meeting pipeline (`meeting/pipeline/`), and with the `diarization` feature the native reprocessing backend (`meeting/reprocess/native.rs`); meeting documents (`meeting/`), `fsutil` (publish a new file without ever replacing one, [ADR 0008](adr/0008-publishing-new-files.md)). |
| `src-tauri/crates/sagascript-cli/` | Library + headless `sagascript` binary: clap subcommands, CLI adapters, batch orchestration and output. Its `transcribe/` modules call the shared core meeting pipeline; with the `diarization` feature, `meeting_reprocessing_cli.rs` calls the native reprocessing backend. The app uses this crate for dispatch and launch integration. |
| `src-tauri/crates/sagascript-engine-protocol/` | Wire types for the engine-host JSON Lines protocol ([spec](engine-host-protocol.md)); used by the core client, the ORT host and the fake host. |
| `src-tauri/crates/sagascript-testsupport/` | Dev-only test helpers shared by core, CLI and app tests: `TempDir` (unique, removed on drop), `fake_settings` (a settings file alone in its own `TempDir`), `sha256_hex`, `isolated_cli_env` (spawned CLI without inherited credentials, with `SAGASCRIPT_SETTINGS_PATH`). Never linked into a shipped binary. |
| `src-tauri/engine-host/coreml/` | Swift package: Core ML host `sagascript-engine-host` (Pianissimo on macOS 14+ Apple silicon). |
| `src-tauri/engine-host/ort/` | Standalone Cargo workspace (own `Cargo.lock`): ONNX Runtime CPU host `sagascript-engine-host-ort`, shipped for Windows on ARM. While it loads a model, runs a `warm` canary or transcribes a window, `power_qos.rs` opts the process out of Windows EcoQoS (HighQoS) and restores the previous power-throttling state after the last overlapping scope. |
| `src-tauri/engine-host/test-vectors/` | Vectors shared by both hosts' unit tests: `protocol/` (the golden JSONL transcripts and the scripted `fake-engine.json` that define the wire contract, also decoded by `sagascript-engine-protocol`; [spec](engine-host-protocol.md#golden-transcripts)) and `context-biasing.json`. |
| `src-tauri/tauri.conf.json`, `src-tauri/capabilities/` | App config (`frontendDist: ../dist`) and plugin permissions. |
| Meeting modules | Core `meeting/` (`mod.rs` the transcript document and its exports, `media.rs`, `review.rs`, `pipeline/` the shared file pipeline, `reprocess/{mod, matching, plan, proposal, io}.rs`, and with the `diarization` feature `reprocess/{native, orchestrate}.rs`: native execution, planning, and the staged publication of a reprocessing behind the `WorkBackend` seam; `control.rs` the cancellation and phases of a job, `source.rs` the hash that binds a document to its recording, `assemble.rs` the document from the segments of a diarized run); CLI `meeting.rs`, `meeting_proposal.rs` (the `meeting proposal` command), `meeting_reprocessing_cli.rs` (the `meeting reprocess` adapter), and `transcribe/` (CLI arguments, batch/output adapters and meeting-input validation); app `meeting_jobs.rs`, `meeting_media*.rs`, `meeting_review_commands.rs`, `meeting_reprocessing_commands.rs`, which call core entry points. Docs: `docs/meeting-*.md`. |
| Run context (#346) | Which profile, language and dictionary a file, recording or reprocessing run uses: core `run_context.rs` (`RunSelection` = profile and language, `RunContext` = those plus the dictionary; pure, no I/O; also `file_beam_size`, the beam default of a file run) and CLI `run_request.rs` (`RunRequest`: `--profile`, `--language`, `--prompt`, `--prompt-file` as typed; parses the language, reads the prompt file). `transcribe`, `record`, `meeting reprocess` and the app's file transcription (`commands/files.rs` `file_transcription_context`, which has no language override) all use it. The model is not resolved there: each caller chooses its own from the resolved language, which also fixes its order of errors (`tests/run_context_cli.rs`). |
| Settings operations (#373) | One implementation per settings operation that both `sagascript config` and the app's setters perform. Core `settings/ops.rs` holds them as `Settings` methods (`apply_language_selection`, `set_whisper_model`, `set_auto_select_model`, `set_pianissimo_dictation`, `apply_profiles_change`, `set_auto_paste`, `set_vad_enabled`; the machine-aware siblings of the `_gated` ones are in `machine.rs`). The CLI applies them from a key table (`config/keys.rs`, section 2.2), the app from `commands/settings.rs`; side effects stay with the surface. The CLI/app parity table is `core::test_support::settings_ops_table`. |
| Transcribe command (#343) | The shared file pipeline is core `meeting/pipeline/`: it owns the plan, source, inference, language detection, diarization steps, services, progress and result types. CLI `transcribe/` owns command arguments and input expansion (`args.rs`, `inputs.rs`), CLI resolution and adapters (`plan.rs`, `resolve.rs`, `vocab_correction.rs`, `plain.rs`), the Pianissimo batch, and `output.rs`/`BatchSink` for batch results, clipboard and output modes; `meeting.rs` validates the single-input meeting scope. Core's `Narrator` seam lets CLI `output::Out` provide captured stderr and a decode bar, while app meeting jobs use `StderrNarrator`. Tests: the sibling `transcribe_tests.rs`; `transcribe_file_tests.rs`, which drives a Whisper run in-process with a scripted `InferenceBackend` and, nested, the diarized path (`transcribe_diarized_tests.rs`: scripted `DiarizationAnalyzer`, cache hit and miss under both policies, failures and cancels that must keep the previous cache) and the Pianissimo batch (`transcribe_pianissimo_tests.rs`: scripted host and engine); and the whole command's observable contract (streams, exit status, error `code`, cache hits, cancellation, and a successful Pianissimo run against the fake engine host on macOS) in `tests/transcribe_contract.rs`. |
| `scripts/` | Build/release/CI helpers (`*.sh`, `*.mjs`, `*.ps1`), Node tests `test-*.mjs`, Playwright suites `qa-*.mjs`, browser IPC mock `fixtures/transcription-browser-mock.js`, Python tooling `dictation_eval/` and `diarization_sv/`, Core ML conversion `pianissimo-coreml/`. |
| `tests/` | Code-health contract tests (`tests/scripts/`) and fixtures (`tests/fixtures/code-health/`). |
| `contracts/` | The Rust–TypeScript transport contract: shared payload fixtures in `transport/` that Rust writes and Vitest parses ([README](../contracts/README.md), #347). |
| `tooling/code-health/` | Pinned `knip`/TypeScript used by `.github/workflows/code-health.yml`. |
| `site/` | Separate marketing site (React, vinext, Cloudflare `wrangler`); no workflow builds or lints it. |
| `test-audio/` | Small audio fixtures for smoke tests and benchmarks. |

App crate modules (`src-tauri/src/`):

| Module | Role |
|---|---|
| `main.rs` | Wiring only (#369): `main()` (CLI dispatch, logging), `build_app` (plugins, `.setup`, window events, the `generate_handler!` command table), `dispatch_to_main` and `SAFE_FALLBACK_HOTKEY`. |
| `launch/` | How the app starts and is started again: `GuiLaunchMode` and the second-instance checks (`mode.rs`), the `setup` hook in startup order (`startup.rs`), second-instance and run-event handlers (`lifecycle.rs`), the main window (`window.rs`; the tray's "Record…" opens it on the `record` tab), the recovery of interrupted recordings after setup (`startup.rs`), the legacy-settings migration and the permission-gated settings load (`settings.rs`). |
| `tray/` | Tray icon and menu: `create_tray` and the build identity (`mod.rs`), profile entries and `menu_action`, the table of item ids including "Record…" (`menu.rs`), status line, `tray_label` and `update_tray_status` (`status.rs`), macOS position and identity (`position.rs`). **A running audio recording is always shown**: `tray_label(state, hotkey_failed, recorder_active)` draws "Recording audio..." with the title `●` whenever `SharedRecorder::is_active()`, and that wins over idle, dictation states and the "Hotkey unavailable" warning (whose text is composed into it). `update_tray_status` is the one function that draws the status and reads the recorder itself, so a dictation's `update_tray_status(_, "idle")` or `update_tray_last_result` cannot erase the indicator. The recorder's start, stop and its own end redraw through `refresh_tray_status`, on the main thread (`dispatch_to_main`, ADR 0003). The dictation overlay does not show recorder state (it renders dictation states only; the tray and the Record tab are the indicators). |
| `recording_session.rs`, `trash.rs`, `commands/recording.rs` | The recorder in the app (SAGA-564): `SharedRecorder` (the one session, the last result, recovery notes), the pure decisions (`session_info`, `folder_info`, `recovery_notes`, `ensure_recorder_idle`, `state_is_live`, `recover_at_startup`), the Trash/Recycle Bin seam (`trash.rs`) and the commands. **Dictation and the recorder exclude each other**: the recorder refuses to start while dictating, and the dictation hotkey, `start_recording` and `start_training_recording` refuse while `is_active()` (`Busy`; the hotkey logs and does nothing, as when dictation is busy). **Recovery at start**: after `setup`, `recover_pending` runs on the blocking pool for the configured folder (a missing folder is not created), keeps the notes for `recover_recordings` and emits `recordings-recovered`. `transcribe_recording` hands a finished recording to the plain file transcription: `PlainInput::Recording` in `plain_file_jobs.rs` decodes the `mic` track through core's `decode_tracks` (chunks placed by `start_sample`) and the run then is a file run (`transcribe_plain_input`, shared with `transcribe_file`). |
| `updater/` | The update flow: tray entries, menu state and the check (`mod.rs`), the update orchestrator behind the `MenuSink` / `CheckSource` / `UpdateProvider` / `Recovery` seams (`orchestrator.rs`), the macOS signed download and install (`signed.rs`), the manifest check (`updates.rs`), work/exclusivity accounting (`activity.rs`) and recovery drafts (`recovery.rs`). `main.rs` re-exports the last two as `crate::update_activity` and `crate::update_recovery`. |
| `dictation/` | Live dictation: hotkey press and release (`trigger.rs`), engine warm-up and load-state events (`engine.rs`), and the recording-to-paste pipeline `stop_recording_and_transcribe` (`pipeline.rs`). |
| `settings_watcher.rs` | Hot reload of settings and dictionaries edited outside the app. |
| `commands/` | Most `#[tauri::command]`s, one file per domain (`settings`, `hotkey`, `state`, `transcribe`, `transcribe_file`, `files`, `models`, `dictionary`, `update_recovery`, `permissions`, `system`), re-exported by `mod.rs` so `generate_handler!` names `commands::name`. `mod.rs` also holds `SharedController` / `SharedWhisper` / `lock_controller`; `persist.rs` holds `persist_and_sync`, the only way a command writes settings (file and controller copy together); `main_thread.rs` waits for the main thread without blocking a worker. |
| `app_controller.rs` | `AppController`: dictation state (`AppState`), audio capture, in-memory `Settings` copy, session logging. |
| `events.rs` | Event catalogue: every event's name, payload type, producer and consumer (`events::event::*`); emit with `EmitEvent::emit_event`, since a raw `tauri::Emitter::emit` is a clippy error. |
| `contract/` | Tests only: the shared fixture helper and the `CommandMap` generator (`command_map.rs`, parses `generate_handler!` and the command signatures with `syn`; a registered `commands::name` is looked up in `commands/mod.rs` and the files below it). |
| `hotkey/` | Shortcut registration, startup selection/cleanup (`startup.rs`), runtime replacement/rollback (`transition.rs`), `HotkeyHealth`, bare F-key monitor `macos_bare.rs`. |
| `paste/` | `PasteService` (clipboard + simulated paste: enigo on macOS/Windows, `xdotool` on Linux). `paste/completion.rs` (completion wait) is mounted from `main.rs` via `#[path]` as `crate::paste_completion`. |
| `platform/`, `overlay.rs`, `focus_diag.rs`, `logging/` | Per-OS helpers (`platform::mic_permission()`: the macOS microphone permission and its `unsafe` AVFoundation calls; `platform/macos.rs`), recording indicator window, focus diagnostics, app log file. |
| `plain_file_jobs.rs`, `meeting_*.rs` | File-transcription and meeting job slots, cancel, deadlines. A plain job's input is a `PlainInput` (a file path or a recording folder). |

**Dependency direction:** `sagascript-engine-protocol` ← `sagascript-core` ← `sagascript-cli`
← app. Core owns the shared meeting pipeline (`sagascript_core::meeting::pipeline`) and, with the
`diarization` feature, the native reprocessing backend (`sagascript_core::meeting::reprocess::native`). The CLI crate owns
clap parsing, subcommand dispatch, batch/output adapters and launch markers; the app imports it
only for dispatch and launch integration (`sagascript_cli::try_parse`, `run`,
`effective_log_filter` and `open::*`). App meeting jobs call core's pipeline and reprocessing
entry points directly. The reprocessing domain (plans, results, orchestration, proposal reading
and the diarization cache) is core's as well (`sagascript_core::meeting::reprocess::{orchestrate, io}`).

`sagascript-testsupport` is only a dev-dependency (of core, the CLI and the app) and depends
on none of them; fixtures made of core types (`meeting_transcript()`) live in
`sagascript_core::test_support` behind `cfg(test)` or core's `test-support` feature, which
the CLI and the app enable as a dev-dependency.

**Binaries:** the app crate and the CLI crate both build `sagascript`; a bare app invocation
starts the GUI, a subcommand runs the CLI and exits. The combined app/CLI binary intentionally
retains the CLI's clap dependency transitively for this dispatch path; separate binaries are a
later design decision. The headless CLI prints help and exits 2 without a subcommand.
`target/<profile>/sagascript` is whichever was built last. Core also
builds `sagascript-fake-engine-host` (`crates/sagascript-core/tests/support/fake_engine_host.rs`)
for tests.

**CLI output and exit:** both binaries call `sagascript_cli::run(cli) -> ExitCode` and return
it from `main`. `run_with(cli, &Out)` dispatches the subcommand and returns an `exit::Exit`
without exiting the process, so unit tests call it with `Out::capture()`. Every command writes
through `output::Out` (`outln!`/`errln!`, `Out::json`/`jsonl`; the crate denies
`println!`/`eprintln!`): a closed stdout pipe ends the run quietly with exit 0, and
`exit::conclude` maps the result to the exit status and, for a `--json`/`--jsonl` run that
failed before writing anything, writes one `{"status":"error","code","error"}` object on
stdout. `transcribe`'s three output modes live in one `BatchSink` (`transcribe/output.rs`). The statuses are listed in
[add-cli-subcommand.md](recipes/add-cli-subcommand.md#4-exit-codes).

**Build facts that bite:**

- Bare `cargo build/test/clippy` in `src-tauri/` covers only the app (`default-members = ["."]`);
  use `--workspace` or `-p`.
- `tauri::generate_context!()` needs `../dist`. Run `npm run build` before any cargo command
  that compiles the app crate (check, test, clippy), or it fails at compile time;
  `npm run verify` reports a missing `dist/` before running those checks.
- `swift test` needs `Sources/EngineHostCore/BuildInfo.swift`, which is gitignored and written
  by `scripts/build-engine-host.sh` (CI runs `scripts/stage-engine-host.sh` first;
  `npm run verify -- --only swift` runs it before `swift test`).
- `rust-toolchain.toml` pins the development compiler; `rust-version` in `src-tauri/Cargo.toml`
  is the minimum supported version (MSRV), checked by CI's `msrv-linux` job.
- Build identity comes from `src-tauri/build.rs` (`GIT_HASH`, `BUILD_DATE`, overridable with
  `SAGASCRIPT_GIT_HASH` / `SAGASCRIPT_BUILD_DATE`) and feeds the tray `BUILD_IDENTITY`, the
  `get_build_info` command and the engine-host handshake. Both build scripts also emit
  `SAGASCRIPT_BUILD_PROFILE` (`release` or `debug`, from Cargo's `PROFILE`): it is shown in the
  tray, Settings and `get_build_info`, appended to CLI `--version` only for a debug build (the
  release shape is parsed by the Windows identity gates), and logged as `build_profile` in the
  session event and `buildProfile` in `dictation_phase_timings`.

### 1.1 Layers inside `sagascript-core`

The layers below are *textual*: the imports of `models/`, `glossary.rs` and `settings/` point
downward, and `crates/sagascript-core/tests/module_layering.rs` checks that from the source
text (every path the code names, `use` groups and renames expanded) for the rules marked
"tested". The rest is convention.

| Layer | Modules | Rule |
|---|---|---|
| Leaves | `models/`, `glossary.rs` | `models/` is the model catalog: `WhisperModel` (21 models, ids via `id()` / `from_id()` / `FromStr`, `ALL`), its download URLs and SHA-256 in `sources.rs` (pinned revisions; `scripts/generate-third-party-notices.mjs` only asserts that six reviewed URL prefixes still appear in the model sources, `sources.rs` among them), `FileModel` (a Whisper model or Pianissimo) and `Language`, and `listing.rs`: the one `ModelInfo` per model (ids, names, download and installed size, languages, recommended, hidden in the app) behind `sagascript list-models` (`catalog`) and the app's pickers (`app_picker`), with what is downloaded and whether Pianissimo runs arriving as `ModelEnv` (#373). Imports neither `settings` nor `transcription` (tested) and returns no `whisper_rs` type: `transcription::whisper` (`whisper/words.rs`) maps a model to its DTW preset. `glossary.rs` (personal dictionary parser) imports nothing from the crate (tested). |
| Settings | `settings/` | Reads the catalog. Imports nothing from `transcription` (tested): what is downloaded and whether Pianissimo can run arrive as arguments, as `LineupEnv` / `MachineProbe` into the store and as the `pianissimo_supported` and readiness arguments of the `*_gated` methods of `Settings`. `ops.rs` is the settings operations of section 2.2; they take the Pianissimo gate and the Accessibility answer (`Accessibility`) the same way. |
| Runtime | `transcription/` (Whisper, Pianissimo, engine host, model downloads), `audio/`, `download.rs`, `meeting/`, `diarization/`, `recording/` | `transcription` reads `models` and the `Settings` type, and never loads the settings file: `pianissimo_backend::{engine_config, shared_client}` take the `Settings` their callers load with `machine::load` (only `settings/`, `machine.rs` and the `testing` seam name the store; tested). `transcription::model` and `pianissimo_model` answer whether a model is on disk; `pianissimo_backend::runtime_supported_on_this_os` answers whether Pianissimo runs. |
| Machine | `machine.rs` | The only place that feeds the runtime's answers to settings: `ThisMachine` (a `MachineProbe` and the `ModelEnv` of the model lists: `catalog`, `app_picker`, `model_info`), `load` / `update` / `try_update`, and the `Settings` methods without a `_gated` suffix (`dictation_model_for_profile`, `effective_file_model_for`, `warm_model_plan`, `apply_language_selection`, ...), each its `_gated` sibling plus this machine's probe. |

Old paths. The #372 re-exports (the old top-level paths `meeting_review`, `speaker_hint`,
`diarization_report`, ... in `lib.rs`, and `settings::store::{load, update, try_update}`) were
deleted after the 1.4.9 release (SAGA-478). A compatibility re-export in `lib.rs` is marked
`// Shim (..)`, and `nothing_in_the_workspace_uses_a_compatibility_path` keeps the CLI and the
app off it. Outside core no code globs or renames the `sagascript_core` crate, and the
production code of the app and the CLI never names `sagascript_core::testing` (only `tests/`,
`tests.rs` and `*_tests.rs` files may; both tested). The re-exports of the model catalog (`settings::{WhisperModel, ...}`), of the
glossary (`transcription::{glossary, Glossary, ...}`) and `pianissimo_backend::UNSUPPORTED_MESSAGE`
went too (SAGA-478 part B); the test's `OLD_PATHS`, for old paths below the top level, is empty
until the next re-export.

**The subsystems.**

- `meeting/`: `mod.rs` is the validated transcript document and its exports
  (`MeetingTranscript`); `media.rs` the audio attached to a meeting; `review.rs` the replayable
  corrections (`MeetingReview`); `reprocess/` the migration of a review onto a new
  transcript (`mod.rs` the preview, `matching.rs` segment and speaker matching, `plan.rs` what
  work a reprocessing needs, `proposal.rs` the saved proposal, `io.rs` the bounded reading and the
  no-replace writing of those documents, `orchestrate.rs` the execution of a plan: planning from
  the files, the staged publication, and the `WorkBackend` seam that a test replaces) (#374).
  `control.rs`, `source.rs` and `assemble.rs` are what a meeting run is made of: the
  cancellation flag and phases a job reports (`MeetingControl`, `MeetingPhase`), the stable hash
  of the recording, and the meeting document from the segments of a diarized run. Everything is
  compiled in every build except `orchestrate.rs`, which clusters through `diarization::engine`
  and so needs the `diarization` feature.
- `diarization/`: compiled in every build, except `engine/`. `mod.rs` holds the types
  (`DiarizeConfig`, `DiarizationAnalysis`, the segment types), the constants and the
  validation of a cached analysis; `speaker_hint.rs` the speaker-count hint, which the meeting
  document records; `model.rs` the model registry; `merge.rs` the join of speakers and
  transcript segments; `cache.rs` the reusable cache of a diarized run (#374: what `--diarize-cache`
  and selective reprocessing read and write; its types are the cache file's format); `report/` the evidence types (`mod.rs`) and the projection of a cached
  analysis onto them (`projection.rs`, `DiarizationAnalysis::report`); `eval/` the offline scoring
  against a reference, which only the CLI's `diarization` commands use (`rttm.rs` parses the RTTM and
  UEM files they read). `engine/` is what needs
  an optional dependency of the `diarization` feature (ONNX Runtime and ndarray in
  `segmentation.rs` and `embedding.rs`, rustfft in `fbank.rs`, kodama in `clustering.rs`) and
  the pipeline functions `analyze`, `diarize` and `cluster` that run them. Only `engine/` may name `ort`, `kodama`, `ndarray` or `rustfft` (tested), so the rest builds without the feature; `diarization::
  {analyze, cluster, clustering, embedding, ...}` re-export it when the feature is on.
  `eval/` is not behind a feature of its own: the CLI's lean build uses it (a feature for it is
  an open decision on #372).

- `recording/`: the recorder's portable storage layer (SAGA-562, [ADR 0010](adr/0010-recording-storage.md),
  [recorder design](recorder-design.md) §4.4-§4.5), compiled in every build, with no audio-device
  dependency and no use of the `record` feature (that is capture only). A recording is a folder: one FLAC
  file per track, `recording.json`, an append-only `<track>.events.jsonl` journal per track and, while a
  process owns it, `recording.lock`. `manifest.rs` the manifest types, versioning and the migration
  rule (`schema_version`, `min_reader_version`, unknown fields kept); `journal.rs` the journal;
  `flac/` the streaming `FlacEncoder` over `flacenc` (`mod.rs`; `format.rs` the file header with its
  SEEKTABLE and PADDING region, the CRCs and frame headers; `scan.rs` the structural frame walker that
  recovery uses instead of decoding; `decode.rs` the MD5 recomputation through `symphonia`);
  `encoder.rs` the `TrackEncoder` seam and the float-to-integer rule; `naming.rs` folder names;
  `store.rs` creating a recording with its final name, the lock and the write and fsync order;
  `recover.rs` finishing what a dead process left; `error.rs` `RecordingError` with stable codes
  (ADR 0006). The writer types are driven by one thread through `&mut self` and hold no mutex.
  **Capture (SAGA-563, phase 1b)** sits on top, portable except for the microphone:
  `capture/` is `block.rs` (a pooled `Block` and `NativeFormat`), `spsc.rs` (the bounded lock-free
  queue, the one `unsafe` of the recorder), `sink.rs` (`BlockSink` for the audio callback,
  `TrackReceiver` for the writer: pool, queue, dropped-frame count, peak atomics, signals),
  `source.rs` (`CaptureSource`), `clock.rs` (the host clock and its named domain, the session clock,
  sleep detection from the growth of the offset between two clocks, armed before capture starts;
  `win.rs` is its Windows half), `fake.rs` (`FakeSource`, the hardware-free source every session test
  drives) and `mic.rs` (`MicSource` over `cpal`, feature `record` only; it also polls the default
  input device for a switch or a format change that `cpal` does not report). `session/` is `mod.rs`
  (`RecordingSession`: the state machine, `start`/`stop`, the writer thread), `core.rs` (`SessionCore`,
  the writer's policy as a steppable object: gaps, clock anchors, endings, disk, FAT limit), `resampler.rs`
  (the streaming 16 kHz resampler of the compact tier), `disk.rs` (free-space thresholds),
  `fsclass.rs` (folder warnings: FAT32, exFAT, network, cloud-synced; `win_volume.rs` is its Windows half) and `status.rs` (the snapshot). `recording.json` is sealed with a hash of its own bytes and an untouched `recording.start.json` is kept until the recording is finished, so recovery survives a manifest write that a crash cut short.
  **Surfaces (SAGA-564, phase 1c)**: `capture/synthetic.rs` (`SyntheticSource`, a real-time sine on its
  own thread with no `cpal`; `test_source_requested()` reads `SAGASCRIPT_TEST_SOURCE=synthetic[:hz]` only
  in a debug or `dev-overrides` build, for the CLI's integration tests); `library.rs` (`list_recordings`,
  `read_recording` by folder name or id prefix, `delete_recording_folder`, `audio_track_path`: a name is
  one plain component, a locked or manifest-less folder is never deleted); `decode.rs` (`decode_tracks`,
  a pull-based iterator of 16 kHz mono `TrackChunk`s of at most 2 s, one track after another, offsets as
  leading silence, a typed error for a track shorter than its manifest; `NativeTrackReader` is the FLAC
  reader it shares with the export; `tests/recording_decode_memory.rs` measures that memory is flat);
  `export.rs` (`export_recording`: FLAC or WAV as `tracks` (byte copy or streamed 24-bit decode),
  `stereo` or `mixdown` (derived: aligned by clock offset, resampled to the highest rate, reported in the
  `ExportReport`); never overwrites, never writes inside the recording folder). The test helper
  `test_recordings.rs` records through the real session over `FakeSource`. The CLI, commands, settings
  and UI build on these and are not here. Only `flacenc` (exact pin,
  no default features) was added as a dependency.
  A recording folder can come from anywhere, so recovery opens its files with `io::open_member`: no
  link is followed, only regular files are opened, and the track file it rewrites in place must have
  one name (Unix). **Not protected** (documented in `recording/io.rs`): the recording's folder being
  swapped for a link between recovery's one look at it and the opens (files are opened by path, not
  through a directory handle; it takes a local process with write access to the recordings folder
  and a race); on Windows a link swapped in after the look (no `FILE_FLAG_OPEN_REPARSE_POINT`,
  which would break cloud placeholders) and hard links to a track file (not detected).
  A gap that fails part-way (journal or silence) ends its track until recovery
  (`RecordingWriter::gap`), after the track has written out the audio it had accepted before the
  gap (the partial block still waiting included, nothing of what comes later). `finish` ends every
  other track even then, leaves the manifest at `recording` and returns `TracksIncomplete` naming
  the tracks recovery must finish.

**The top level of `src/`.** A subsystem is a directory; the files beside `lib.rs` are the
cross-cutting modules that belong to no one subsystem, and each has a row here.
`crates/sagascript-core/tests/top_level_modules.rs` compares this table, the files of `src/`,
the `mod` lines and the re-exports of `lib.rs`, so a new top-level file fails it until it gets a
row here and a line in the test: a deliberate decision (#372, owner decision of 2026-10-17).
`foo_tests.rs` files (test modules pulled in with `#[path]`, #363) do not count. A new subsystem
gets a directory of its own.

| Top-level module | Why it sits at the top level |
|---|---|
| `lib` | The crate root: the list of modules. |
| `error` | `DictationError`, the one error type with stable codes ([ADR 0006](adr/0006-typed-errors.md)) that every subsystem returns. |
| `download` | The hash-verified streaming download behind every model downloader (Whisper, VAD, Pianissimo, diarization); `models/` imports only its `DownloadIntegrity`. |
| `fsutil` | Publishing a new file without ever replacing one ([ADR 0008](adr/0008-publishing-new-files.md)), used by the downloads and by every export the CLI and the app write. |
| `glossary` | The personal dictionary parser, a leaf that `settings`, `transcription` and the CLI read and that imports nothing from the crate (tested). |
| `hash` | SHA-256 as 64 lowercase hex digits, in memory (`sha256_hex`) or in pieces (`StreamingSha256`): one spelling for the source hashes, revisions, context hashes, staging names and download integrity that `meeting`, `diarization`, `download`, `fsutil` and the CLI write (#373). |
| `machine` | The one place that feeds this machine's answers to `settings` (the Machine layer above). |
| `path_scrub` | Removes absolute paths from error text before it reaches a log or the UI ([ADR 0006](adr/0006-typed-errors.md)), for `error` and the engine-host client. |
| `run_context` | Which profile, language and dictionary a file, recording or reprocessing run uses (#346), shared by the CLI commands and the app. |
| `sync` | Poison-tolerant locking ([ADR 0005](adr/0005-mutex-poison-policy.md)), used by `audio`, `download`, `transcription`, the CLI and the app. |
| `test_support` | Fixtures made of core types for the tests of the crates above core, compiled only under `cfg(test)` or the `test-support` feature (#363). |
| `timestamp` | Wall-clock timestamps as RFC 3339 text (UTC with `Z`, local with offset, UTC date), the one place that uses `jiff` instead of `chrono` (RUSTSEC-2026-0543); used by the CLI recorder, the app's logging, update recovery and recording start. |
| `testing` | The test seams: the few functions that let a test reach what production code must not (the startup load of an explicit settings file, the engine-host test hook, one idle-supervision pass). `#[doc(hidden)]` and always compiled, because core's own integration tests build the library without the `test-support` feature; nothing else in core names it (tested). |

**No edge goes up.** `settings/` names neither `machine` nor `transcription` (tested). It
used to: `transcription::pianissimo_backend::engine_config` and `shared_client` called
`settings::store::load()`, a re-export of `machine::load()`, which calls transcription's
probes. They now receive the `Settings` they use (`shared_client` reads
`engine_idle_unload_minutes` only): the CLI and the app call `machine::load()` where the read
used to happen, and `LiveDictationBackend::new` and `warm_in_background`, which attach to the
engine later, take `machine::load` as a function and call it at that point, so no settings file
is read earlier than it was. The re-export itself went after the 1.4.9 release (SAGA-478).

Public items that no code outside core names are `pub(crate)` (#372): an item the CLI or the app
needs is `pub`, one only core's own tests need is reached through `testing`.

## 2. Data flows

### 2.1 Dictation: hotkey → record → transcribe → paste

```mermaid
sequenceDiagram
    autonumber
    participant OS as OS hotkey
    participant HK as Hotkey callback
    participant Main as Main thread
    participant Ctrl as AppController mutex
    participant Task as Async task
    participant Work as Blocking worker
    participant UI as Webviews and tray
    Note over OS,HK: callback thread depends on the platform, see below
    OS->>HK: key down (global-shortcut handler or macos_bare monitor)
    HK->>Ctrl: handle_hotkey_down_for_binding starts audio capture
    HK->>UI: emit state-changed recording, overlay::show, tray status
    OS->>HK: key up (push-to-talk) or second press (toggle)
    HK->>Task: stop_recording_and_transcribe spawns a task
    Task->>Ctrl: stop_recording_generation returns 16 kHz samples
    Task->>Main: dispatch_to_main updates tray to transcribing
    Task->>Work: spawn_blocking LiveDictationBackend::transcribe
    Note over Task,Work: 60 s timeout, then request_abort and a 5 s grace
    Work-->>Task: text or DictationError
    Task->>Task: apply_glossary
    opt auto_paste enabled
        Task->>Main: run_on_main_thread paste closure (macOS)
        Main->>Main: PasteService::paste_checked uses enigo
        Main-->>Task: result over a oneshot, paste_completion::wait
    end
    Task->>Ctrl: on_transcription_success or on_transcription_error
    Task->>UI: emit transcription-result and state-changed idle
    Task->>Main: dispatch_to_main hides overlay, updates tray
```

- Code: `handle_hotkey_event` and `handle_hotkey_release` in `src-tauri/src/dictation/trigger.rs`,
  `stop_recording_and_transcribe` and `restore_target_before_paste` in
  `src-tauri/src/dictation/pipeline.rs`; capture in `AppController`
  (`app_controller.rs`) over `sagascript_core::audio::AudioCaptureService`; engine choice in
  `crates/sagascript-core/src/transcription/live_dictation.rs` (Whisper via
  `transcription/whisper/` (still importable as `transcription::whisper_backend`), Pianissimo via
  `pianissimo_backend.rs` and the engine host, 2.4).
- `dictation/inference_wait.rs` owns only the asynchronous wait/abort/grace policy used by the
  live pipeline; model selection and inference remain one blocking transaction, and the caller
  retains timing, error, and logging behavior. This is the first small seam for #344; broader
  orchestration, generation, and whole-cycle boundaries remain in the existing pipeline.
- Callback thread: `tauri-plugin-global-shortcut` calls `handle_hotkey_event` inline from
  `global-hotkey`. On macOS that is the main thread (Carbon handler; the `macos_bare` NSEvent
  monitors too); on Windows key-down arrives on the main thread and key-up on a spawned
  `GetAsyncKeyState` polling thread; on Linux (X11) both arrive on the library's event thread,
  so the direct `overlay::show`, `select_profile_menu` and `update_tray_status` calls there
  break [ADR 0003](adr/0003-main-thread-native-apis.md) (known violation).
- Main-thread hops: the handler must not block (the 300 ms `MIN_RECORDING_MS` top-up is a
  `tokio::time::sleep` inside the task); tray and overlay updates from the task go through
  `dispatch_to_main`; on macOS `restore_target_before_paste` waits on the blocking pool and
  sends each AppKit call to the main thread with a 500 ms timeout, then the paste closure runs
  via `run_on_main_thread`. On Windows and Linux the paste closure runs on `spawn_blocking`.
- The Dictate tab's test recording (`commands::stop_and_transcribe`) repeats the
  timeout/abort transaction with its own `TRANSCRIPTION_TIMEOUT_SECS` / `ABORT_GRACE_SECS`.
  **Planned:** [#344](https://github.com/Magnus-Gille/sagascript/issues/344) makes the
  lifecycle testable outside Tauri.

### 2.2 Settings layers: disk ↔ store ↔ AppController ↔ watcher ↔ frontend

```mermaid
sequenceDiagram
    autonumber
    participant UI as Settings.svelte
    participant Cmd as Tauri setter command
    participant Store as settings store
    participant Disk as settings file
    participant Ctrl as AppController
    participant CLI as sagascript config
    participant W as Settings watcher thread
    UI->>Cmd: api.ts wrapper invokes set_x
    Cmd->>Store: persist_and_sync (one writer at a time) calls store::try_update
    Store->>Disk: lock json.lock, load and migrate, mutate, atomic save_to
    Store-->>Cmd: persisted Settings
    Cmd->>Ctrl: lock, the same change (or the written fields) on the controller's copy, demoted for this host; only the hotkey change replaces the whole copy
    Cmd-->>UI: Ok, then applySetting calls get_settings
    CLI->>Store: config set uses store::try_update
    Store->>Disk: same lock and atomic write
    Disk-->>W: file event (polled every 1 s on macOS)
    W->>Store: load_app_settings (reads only)
    W->>W: re-register hotkeys if bindings changed
    W->>Ctrl: update_settings replaces the whole copy
    W->>UI: emit state-changed settings_reloaded
    UI->>Cmd: get_settings
```

| Layer | Where | Notes |
|---|---|---|
| Disk | `${XDG_CONFIG_HOME:-~/.config}/sagascript/sagascript-settings.json`, `glossary.txt`, `glossaries/*.txt` | See [configuration.md](configuration.md). `SAGASCRIPT_SETTINGS_PATH` selects an exact file and disables legacy migration (tests, isolated CLI runs). |
| Model | `Settings` in `crates/sagascript-core/src/settings/manager.rs` | `#[serde(default)]` on the struct: missing keys take `Default` values. The model types it names (`WhisperModel`, `FileModel`, `Language`) live in `models/` (section 1.1). |
| Store | `crates/sagascript-core/src/settings/store.rs` | `load_with`, `load_from`, `save`, `update_with`, `try_update_with` take the machine state as a `MachineProbe`; `machine::{load, update, try_update}` are them with this machine's probes (`store::{load, update, try_update}` re-export those for one release); cross-process `fs2` lock on `<file>.json.lock`; read-merge-write keeps unknown keys; atomic rename. |
| AppController | `app_controller.rs` | In-memory copy: `settings()`, `update_settings()` (`settings_mut()` in tests only). Dictation reads it at use time. It can differ from the file on purpose: the watcher keeps the registered shortcuts after a failed reload, and a host that cannot run Pianissimo demotes a selection of it in this copy only. |
| Watcher | `start_settings_watcher` in `settings_watcher.rs` | `PollWatcher` on macOS, `RecommendedWatcher` elsewhere; filter `configuration_event_may_affect`; waits while a dictation records (`acquire_hotkey_configuration`). Fires for the app's own writes too (harmless reload). |
| Frontend | `getSettings()` / setters in `src/lib/api.ts`; `settingsTransactionController.ts`, `modelCatalogController.ts`, `SettingsSession` in `src/lib/settings/settingsSession.svelte.ts` (`read`, `save`, `apply`, `applyScalar`) and the `settings_reloaded` signal handled through `settingsWindow.svelte.ts` | Re-reads after a write. A rejected setter saved nothing; a saved change whose re-read fails is reported as saved, never repeated and never rolled back: the window shows a Reload settings notice, disables the controls that save a setting and sends no further change until a read succeeds. Reads are settled in the order they were issued, so a late answer, success or failure, cannot replace or hide a newer one ([#341](https://github.com/Magnus-Gille/sagascript/issues/341)). File and profile model catalog requests publish only the latest complete result and are invalidated on unmount. Clearing a blocking dictionary and retrying its language change remains a separate compare-and-swap recovery flow. |

**Adding a frontend setting.** `SettingsSession` (`src/lib/settings/settingsSession.svelte.ts`,
`win.session` in a panel) owns the settings copy, the settings-read ordering and the
unconfirmed state; the panels own their control values and the shell (`Settings.svelte`)
the visible notices. `settingsTransactionController.ts` owns
the write/read-back outcome: `saved: false` means no confirmed write; `saved: true`
with `confirmed: false` means the write completed but its read-back is uncertain.
Never retry the write just because that read-back failed. Add the typed API setter,
then use `session.applyScalar` for a value that does not affect model selection, or
`session.apply` when profile models need refreshing. For example, the beam size handler
in `AdvancedPanel.svelte` calls `await session.applyScalar(() => setBeamSize(value))` and
restores the native select's previous value only when that call reports an unsaved change.
Use `session.save` directly when the caller needs the typed result or an `afterSave`
callback (for example, ending hotkey capture in `hotkeyProfiles.svelte.ts`); that callback
runs before read-back.
Add a rendered control test for rejection and for a successful write whose read-back
fails, using the typed mock IPC helpers in `src/test/settings.ts`.

`modelCatalogController.ts` owns request generation, cancellation and disposal;
the component's injected `load`, `publish` and `reject` callbacks own query composition
and UI state. File and profile catalogs use separate controller instances. Refresh
the existing instance instead of issuing an independent query: only the latest
complete answer may publish, and cancelling an older effect cannot cancel a newer
manual refresh. Dispose both instances when the component unmounts. The explicit
dictionary-clear/language-retry recovery transaction remains separate because it
coordinates two writes with compare-and-swap and its own recovery state.

Rules: write through `store::update`/`try_update` (never `save()` a possibly stale clone);
release the file lock before taking the controller lock; the watcher replays only hotkey
registration, Pianissimo warm/unload and the profiles menu, so side effects that live in a
setter (for example `overlay::on_show_overlay_changed`, the VAD model download in
`set_vad_enabled`) do not run for CLI edits. A value that does not read resets only its field,
with a warning, and a save over such a file first preserves its bytes as `.bak`. Migrations are
the ordered steps in `settings/migrations.rs`, recorded as `schema_version` plus the legacy
markers, and the copy from legacy locations ([ADR 0007](adr/0007-settings-file-evolution.md)).

**One implementation per operation ([#373](https://github.com/Magnus-Gille/sagascript/issues/373)
part 1).** `sagascript config set` and the app's setters are two entry points to the same user
intentions, so they call the same `Settings` operation (`settings/ops.rs`) and persist the same
state. The CLI's keys are one `Key { name, help, get, set, reset, warning }` each in
`crates/sagascript-cli/src/config/keys.rs`; `VALID_KEYS`, `config list`, the key lists and the value
table of `config list|get|set --help` and the `[possible values]` of the key argument are generated
from that table. A language is parsed by `Language::from_str` and a model by `WhisperModel::from_id`
on every surface (`config set language english` and `transcribe --language english` take the same
spellings; each surface keeps its own error text). Each decision where the two used to differ:

| Operation | Decision |
|---|---|
| `language` (`config set\|reset language`, `set_language`) | One operation: the default profile takes the language (a model of its own that the language cannot use goes back to Auto, with a notice), and the legacy `whisper_model` becomes the recommended model of the language with `auto_select_model` on. The app always did this; the CLI now does too. Reason: releases before the profile models read those fields (ADR 0007, rule 3), nothing that reads settings now consults them while a profile has a model (`config get whisper_model` and `auto_select_model` read the profile), and the CLI had no reason of its own. `config reset language` is the same operation with the default language. |
| `whisper_model`, `auto_select_model`, `pianissimo_dictation` (the default profile's model under its legacy names) | One operation each (`set_whisper_model`, `set_auto_select_model`, `set_pianissimo_dictation`); the legacy field moves with the profile model, as the CLI always did and the app did not. In the app this holds for the three IPC commands of those names only, and the GUI never calls them: its default-profile model pick goes through `set_profile_model`, which, like `config profiles update --model`, leaves the legacy fields as they were (part 2). Besides the rollback reason, the app's `set_auto_select_model(false)` pins the model `whisper_model` names, which the app's own `set_whisper_model` used to leave stale. A profile other than the default has no legacy field, so `set_profile_model` and `apply_profiles_change` do not touch them. |
| `auto_paste` | One operation, `set_auto_paste(requested, Accessibility)`. **Kept difference:** with the permission missing the app stores `false` and refuses; the CLI stores the request and warns. The permission belongs to the installed app's bundle identity, so a CLI process would probe the wrong program (and Linux and Windows have no such permission); the app applies it when it pastes: the paste service checks Accessibility before every paste and leaves the text on the clipboard without it, and the stored preference is never changed for it (SAGA-518). The parity table marks this as the one case where the surfaces differ (`Case::differs_in`). |
| `recording_quality`, `recording_directory`, `recording_channel_pair` (`config set\|reset`; `set_recording_quality`, `set_recording_directory`, `set_recording_channel_pair`) | Quality is the stored value; the directory and the channel pair are the `Settings` operations `set_recording_directory(dir, is_file)` (a path that is a file is refused; surrounding spaces dropped) and `set_recording_channel_pair(first, second)` (a channel 0 is refused). No kept difference for an absolute folder. The CLI makes a relative folder absolute against its working directory and expands `~/`; the app expands `~/` and refuses a relative path (`invalid_input`), because a GUI process has no directory worth resolving against. The first-use markers `recording_folder_confirmed` and `recording_consent_acknowledged` are internal: `confirm_recording_folder` and `acknowledge_recording_consent` have a `persist_tests.rs` row and no CLI key. |
| `vad_enabled` | One operation (`set_vad_enabled`), the stored value only. The app also fetches the Silero model when it turns the setting on (a side effect, so it stays there); the CLI fetches it on first use (`transcribe --vad`), and the settings watcher does not replay the download for CLI edits. |
| `hotkey` | The default profile is the one called `default`, else the first (`HotkeyProfile::default_index`), as the app's `set_hotkey` and `config reset hotkey` always chose it. `config set hotkey` used to write `hotkey` alone when no profile was called `default`, which no binding reads. Registering the shortcut with the OS stays in the app. |
| profile list and profile model (`config profiles create\|update\|remove`, `set_hotkey_profiles`, `set_profile_model`) | One operation, `apply_profiles_change(profiles, model)`. An existing profile's language is locked at creation (SAGA-295); changing it is refused with `SettingsError::ProfileLanguageLocked` (`profile_language_locked`). Legacy `set_language` / `config set language` go through `apply_language_selection` and keep the #260 reset-to-Auto safety net via `replace_hotkey_profiles`. The CLI applies the list and a model given in the same command in one step and refuses all of it if the model does not fit; the app sends the list and the model as two commands. The parity table therefore holds only edits whose model fits. |
| `file_transcription_model`, `show_overlay`, `beam_size`, `temperature_fallback`, `engine_prewarm`, `engine_idle_unload_minutes`, `hotkey_mode` | A field (or `replace_hotkey_mode`) on both sides; no operation of their own. The parity table pins that neither surface adds anything. |
| a profile's dictionary (`glossary add`, `glossary suggest --apply`, `config set initial_prompt`; `set_profile_glossary`, `set_initial_prompt`, the training review) | The rules are one implementation, `settings/glossary_ops.rs` (#373 part 2): the profile has to exist (`Settings::dictation_profile`), a profile that detects its language (`Auto`) keeps hints but no aliases (`ensure_alias_profile`, `check_dictionary_source`), a term holds none of `\n \r , = \|` (`glossary::contains_delimiter`), and a reviewed suggestion is applied the same way (`apply_glossary_candidates`). Each surface words its own refusal (`DictionaryRefusal`), so its codes and texts did not change: "Glossary learning requires...", "Deterministic dictionary training requires...", "Auto-detect profiles support dictionary hints...". Stays in the surface: the app's compare-and-set against what the editor read, the CLI's listing and clearing of a dictionary whose profile was removed. **Kept difference:** `config set initial_prompt` merges into the default profile's dictionary (`merge_default_dictionary`), never erases an alias and does not apply the `Auto` rule; the app's `set_initial_prompt` replaces the dictionary and refuses aliases for `Auto`. Named in the parity table (`differs_in`) and in `config set --help`. |
| `config reset KEY` | The setter with the default value, on both surfaces, for the keys that are one (`language`, `hotkey_mode`, `show_overlay`, `auto_paste`, `vad_enabled`, `beam_size`, `temperature_fallback`, `engine_prewarm`, `engine_idle_unload_minutes`, `file_transcription_model`, `hotkey`); the app has no reset, so its side of a row is the setter. Not a row: `whisper_model`, `auto_select_model` and `pianissimo_dictation`, whose reset puts the profile's model back to Auto and moves one legacy field, which no setter does (part 2 of the legacy triple, below). **Not decided:** `config reset hotkey` on a profile with explicit push-to-talk or toggle bindings leaves them, and so the shortcut, where it was; the setter moves them. The row names it. |
| a settings file with steps pending (an older release's file) | Both surfaces migrate it when they write (`store::try_update_with`) and end where the operation on the migrated settings ends: rows start from a file with no `schema_version` and no profile models, a file at schema 3, and a newer release's file. The Swedish lineup step needs machine state, so the rows' files record it and what is pending is the same on every machine. |

Side effects stay in each surface and arrive as arguments (`Accessibility`, `pianissimo_supported`):
registering shortcuts with the OS, the VAD download, the Accessibility probe, the profiles menu and
the overlay. How the app's controller follows the file (`persist_and_sync`, `try_persist_and_mirror`
or, for the hotkey change only, `try_persist_and_replace`, above) is each setter's own; none but the
hotkey change adopts shortcuts the OS never registered, and every write demotes an unsupported
Pianissimo selection in the controller's copy as `store::load` does ([#458](https://github.com/Magnus-Gille/sagascript/issues/458)).

The parity table (`core::test_support::settings_ops_table`) is the check: each row is an operation
from a starting `Settings`, and `expected` computes with core alone what a surface must have
persisted (and nothing at all for an operation core refuses). The CLI runs every row through the real
`sagascript config` (`crates/sagascript-cli/tests/settings_parity.rs`), the app through its real
setters on Tauri's mock runtime in a child process on a fake settings file
(`commands/persist_parity_tests.rs`); both compare against the table (96 rows, 16 of them refusals,
8 starting from a file of an older release), so they are equal through core
and the app needs nothing from the CLI crate. A new operation that both surfaces perform gets a
`Settings` method, a row, and a call from each surface (docs/recipes/add-setting.md).

### 2.3 Updater phases

```mermaid
sequenceDiagram
    autonumber
    actor User
    participant Tray as Tray menu
    participant Upd as Update task
    participant Act as UpdateActivity
    participant Set as Settings window
    User->>Tray: Check for Updates, Install and Restart, or sagascript update
    Tray->>Upd: check_for_updates_with_intent
    alt macOS build with SAGASCRIPT_UPDATER_PUBKEY
        Upd->>Upd: updates::check_signed_update (signed latest.json)
    else other builds
        Upd->>Upd: updates::check_for_update (GitHub releases API)
        Upd->>Tray: show result, release page opens on click
    end
    opt install requested and update available (macOS signed path)
        Upd->>Upd: update.download verifies the signature
        loop every 250 ms for at most 600 s
            Upd->>Act: try_exclusive waits for active work
        end
        Upd->>Set: emit_to settings update-preparing with nonce
        Set->>Upd: save_update_recovery, then complete_update_preparation
        Note over Upd,Set: without a Settings window the pending dictation goes to update-recovery.json
        Upd->>Upd: update.install
        Upd->>Tray: dispatch_to_main runs app.restart
    end
```

- Code: `check_for_updates_with_intent` in `updater/mod.rs`; the state machine behind the
  `MenuSink` / `CheckSource` / `UpdateProvider` / `Recovery` seams in `updater/orchestrator.rs`;
  `SignedCheck`, `SignedUpdate`, `DraftRecovery`, `install_signed_update` and
  `prepare_update_recovery` in `updater/signed.rs`; `updater/updates.rs`; `UpdateActivity` /
  `UpdatePreparation` in `updater/activity.rs`; `updater/recovery.rs`. Checks are never implicit
  (test `normal_gui_launches_never_check_for_updates_implicitly` in `launch/mode_tests.rs`).
  `sagascript update` (macOS) opens the app with `GUI_UPDATE_ARG` (`--install-update`), handled by
  `second_instance_requests_update` / `should_install_update_at_launch` in `launch/mode.rs`.
- A failure in any phase resets the menu to "Try Again…"; failures during preparation or
  install also emit `update-aborted` to Settings. The `updater-smoke-test` feature points the
  manifest at a loopback URL (section 4). [#376](https://github.com/Magnus-Gille/sagascript/issues/376)
  landed the orchestration behind those traits; the issue stays open for the remaining scope.

### 2.4 Engine-host process lifecycle

```mermaid
sequenceDiagram
    autonumber
    participant Caller as Dictation, file job or CLI
    participant PB as pianissimo_backend
    participant Client as EngineHostClient
    participant Host as Engine host process
    Caller->>PB: shared_client()
    PB->>PB: precheck platform, host path and model, verify the model once
    PB-->>Caller: process-global client, host not spawned yet
    Caller->>Client: warm or submit_window
    Client->>Host: spawn with --protocol 1, then hello (10 s)
    Host-->>Client: protocol, build identity, capabilities
    Client->>Host: load model_dir (180 s)
    Host-->>Client: LoadResult with effective window
    Client->>Host: transcribe_window, priority interactive or batch
    Host-->>Client: tokens, merged in window order
    Note over Client,Host: supervisor thread unloads after idle_unload, shuts down after idle_shutdown
    Host--xClient: crash or EOF
    Client->>Host: respawn with backoff, more than max_restarts in restart_window marks Failed for failed_cooldown
    Caller->>PB: shutdown_shared_client at app exit or CLI end
    PB->>Host: shutdown, 2 s grace, then kill
```

- Code: `crates/sagascript-core/src/transcription/engine_host/` (`process.rs` transport,
  `client.rs` handshake/lifecycle/restart budget, `pipeline.rs` long-audio windows) and
  `pianissimo_backend.rs` (`resolve_host`, `runtime_supported_on_this_os`, `config_for_host`,
  `shared_client`, `warm_in_background`, `shutdown_shared_client`). The client API is
  blocking; each host has a stdout reader and a stderr drain thread, and a client gets a
  supervisor thread only when an idle policy is set.
- Settings: `engine_idle_unload_minutes` → `idle_policy` (unload after N minutes, exit after
  2N, 0 = never); `engine_prewarm` (`off`, `on_app_start`, `on_key_down`). Hosts are
  resolved from the bundle (`Resources/EngineHost/sagascript-engine-host`,
  `engine-host\sagascript-engine-host-ort.exe`); `SAGASCRIPT_ENGINE_HOST` only in development
  builds (`dev-overrides`).
- Recovery ([#366](https://github.com/Magnus-Gille/sagascript/issues/366)): `Failed` lasts
  `failed_cooldown` (60 s), then one fresh start (half-open); a file-job window that times out
  returns at once, and a detached `engine-host-wedge-watch` thread kills the host if it sends no
  terminal response within `wedge_grace` (30 s) after `cancel`; a dictation (interactive) window
  has `Timeouts::interactive` (by default the batch max(15 s, 3 × window), above a Neural Engine
  recompile of 11.5-16.7 s, #397) and its timeout kills the host at once (`WindowTicket::wait`), after which the job resubmits its windows like after a crash (the
  client is shared by dictation and file jobs of a model, so a file job's windows in flight on that
  host fail as crashed and take their own crash-resubmit path); stdin writes are bounded
  (`Timeouts::write`); the restart backoff is slept unlocked and is cancel-aware.
  `EngineHostClient::reset()` clears `Failed` at once but has no production caller: settings that
  change the engine (host, model, compute units, idle policy) already replace the shared client
  (`shared_client`), model deletion shuts it down, and the CLI `engine doctor` uses its own client.
- Neural Engine eviction ([#397](https://github.com/Magnus-Gille/sagascript/issues/397)): macOS can
  evict a loaded model's Neural Engine program, and the next prediction then recompiles it. The
  `warm` op runs one canary prediction outside the window queue (Swift `WarmCoordinator`, ONNX
  `Server::handle_warm`). The app sends it on push-to-talk key-down and wake when the model is
  loaded (`pianissimo_backend::warm_or_touch`, from the `pianissimo-warm` thread of
  `warm_in_background`), so a recompile overlaps the user's speech. The Core ML host adds its own
  canaries after memory pressure and wake (`WarmTriggers.swift`, wired in `main.swift`) and an
  opt-in keep-alive (`SAGASCRIPT_ENGINE_KEEPALIVE_S`). Host stderr lines prefixed `info: ` are
  logged at INFO (`process.rs`), all others at debug. Measurements:
  `docs/benchmarks/pianissimo-ane-eviction.md`.
- PCM temp dirs hold a locked `owner.lock`; `pipeline::sweep_stale_pcm_dirs` (app startup and
  shared-client creation, background, once per process; `engine doctor` on demand) removes the
  dirs of dead owners, and dirs whose owner cannot be proven dead (pre-#366, or on a file system
  that cannot lock) once untouched for 24 h.
- **Planned:** [#367](https://github.com/Magnus-Gille/sagascript/issues/367) (machine-checked
  protocol).

## 3. Threads and locks

| Thread | What runs there |
|---|---|
| Main (UI) thread | Tauri setup, tray/window/overlay APIs, global-shortcut callbacks on macOS (and key-down on Windows), `macos_bare` callbacks, `run_on_main_thread` closures (macOS paste, AppKit focus calls), sync (non-`async`) Tauri commands. |
| Tokio runtime | `async` Tauri commands, tasks from `tauri::async_runtime::spawn` (dictation stop pipeline, update flow). |
| Blocking pool | `spawn_blocking`: inference, paste on Windows/Linux, focus-restore wait, recovery file I/O, and the file work of model downloads (`download::run_blocking`: directory preparation, hashing existing artifacts, fsync, rename and directory sync on install, Pianissimo staging and promotion). |
| Recording threads | The `cpal` audio callback of `MicSource` (`recording/capture/mic.rs`; realtime, touches only atomics and the lock-free queues, never a lock or an allocation), the thread that owns the `!Send` input stream (`recording-mic`), and one `recording-writer` thread per `RecordingSession` that drains the queues into the store and does the policy of `session/core.rs`. |
| Dedicated threads | Settings watcher, startup model warm-up, engine-host reader/stderr/stdin-writer/supervisor/wedge-watch threads and the PCM temp dir sweep, audio capture worker and cpal callback, `global-hotkey` event thread (Linux) and key-up polling thread (Windows). |
| CLI | `sagascript_cli::run` builds its own Tokio runtime; inference commands run on a worker thread (16 MiB stack on Windows, `run_inference_command`). |

| Lock | Where | Notes |
|---|---|---|
| `SharedController = Mutex<AppController>` | `commands/mod.rs`, managed in `launch/startup.rs` (`manage_app_state`) | Taken from commands, the hotkey handler, the watcher, the updater and meeting jobs, always via `lock_controller`. Audio start/stop and log writes happen under it. Never hold it across `.await` or inference; `SharedWhisper` lives outside it for that reason. |
| `recording.lock` (one per recording folder) | `recording/store.rs` (`lock_folder`), `recording/recover.rs` | Advisory exclusive file lock (`fs2::FileExt::try_lock_exclusive`, never blocking; `File::try_lock` needs Rust 1.89 and the MSRV is 1.88) held by a `RecordingWriter` from the creation of the folder until it finishes or is dropped. Recovery takes it first and reads the manifest again under it, so it never touches a recording another process or handle owns; a killed process releases it with its file descriptors. The writer types have no in-process mutex. |
| `recording.session` (`RecordingSession::inner`), with `recording.session.sources` (held while the sources stop, so a second stopper waits for the first) and the leaves `recording.session.track_ended`, `recording.session.terminal` and `recording.fake_source` | `recording/session/mod.rs`, `status.rs`, `capture/fake.rs` | `inner` serialises `start` and `stop` and holds the sources and the writer's `JoinHandle`; the other two are leaves taken inside it, never the reverse, and nothing else of the program is taken while holding any of them. The status snapshot takes only the leaves, so it never waits for `start`/`stop`. `stop` elects one owner under `inner`, which stops the sources and joins the writer **after releasing it**; other callers only wait on the terminal result. The writer thread stops the sources itself before it publishes a terminal state. A `Condvar` on `terminal` lets concurrent `stop` calls wait for one result. `lock_or_recover` everywhere (ADR 0005): every critical section is a few assignments. The audio callback shares no lock with anyone. |
| `app.recorder` (`SharedRecorder::state`) | `src-tauri/src/recording_session.rs`, managed in `launch/startup.rs` (`manage_app_state`) | The app's one `Arc<RecordingSession>`, the last session's result and the recovery notes the window has not seen. A **leaf**: a few assignments, never held across an `.await`, and `RecordingSession::start`/`stop`, `summarize_folder` and recovery run outside it (on the blocking pool). Nothing takes `SharedController` while holding it, so it may be taken **inside** the controller lock (order: `SharedController`, then `app.recorder`), and that is how the microphone has one owner: `reserve_for_recording` decides "dictation idle, slot free" and reserves the slot (`Phase::Starting`) under the controller lock, *before* the command awaits the microphone permission, and every dictation start (hotkey, `start_recording`, `start_training_recording`) takes the controller through `lock_controller_for_dictation`, which refuses while the slot is reserved or live. The `Reservation` frees the slot on every error path and when the command is dropped before the blocking start is spawned; from then on the blocking start task is its own supervisor (it holds a handle on the slot, not the command's borrow): a command cancelled meanwhile leaves the start running, and the worker never installs a session itself: it *offers* it through a handoff and the command takes and installs it in its last, synchronous step, so a session exists in the slot exactly when a caller received ownership. A session nobody took (the command dropped before the worker decided, or between the offer and the delivery) is stopped before the slot is given back, on every path including a panic. The `recording-events` thread of a session reads `RecordingSession::status()` (the session's own leaves) and emits `recording-session-changed` every 250 ms and on a change; it takes no app lock, and the audio callback sends nothing. `lock_or_recover` (ADR 0005). |
| `<settings>.json.lock` | `with_settings_lock` in `settings/store.rs` | Exclusive file lock shared by app and CLI processes, held for read-merge-write only. |
| `HotkeyHealth { state, transition }` | `hotkey/health.rs` | `transition` serializes OS (un)registration between commands and the watcher; kept out of the controller on purpose (see its doc comment). |
| `UpdateActivity`, `UpdatePreparation` | `updater/activity.rs` | Work leases and the exclusive update permit. |
| Tray state (`SharedUpdateMenuState`, `SharedStatusItem`, `SharedProfileMenuState`) | `updater/mod.rs`, `tray/mod.rs` | Short critical sections. |
| Job slots (`MeetingJobs`, `SharedMeetingAudio`, `PlainFileJobs` fields) | `meeting_jobs.rs`, `meeting_media.rs`, `plain_file_jobs.rs` | One active job each. |
| `LoggingService` (`log_file`, `dictation_session_id`) | `logging/service.rs` | Taken inside controller methods. |
| `WhisperBackend` (`load_lock`, `state`, `loaded_runtime`, `cached_runtime`) | `transcription/whisper/` (struct, lock order and poison policy in `mod.rs`, locks and abort protocol in `runtime.rs`) | `load_lock` and `state` are taken with a bounded wait (`lock_load_bounded`, `lock_state_slot_bounded`, `WARM_STATE_GRACE`), returning `ModelBusy` instead of blocking. `loaded_runtime` holds the active model identity and its native context as one value (`Option<Loaded>`), so one cannot exist without the other. The runtime swaps take `state`, `loaded_runtime`, then `cached_runtime` (`publish_runtime`, `activate_cached_slots`); `with_state_slot` takes only `state`; building a warm state (the `create_state` closure of `with_warm_state_grace`, and the secondary states of a parallel run) takes `loaded_runtime` just long enough to clone out the context handle (`active_context`), inside the state lock. |
| Engine host (`lifecycle`, `state`, `boost`; process `routing`, `stdin`, `child`) | `engine_host/client.rs`, `process.rs` | `lifecycle` serializes start/load/unload/shutdown; it is released while a restart backoff is slept. `stdin` only guards the writer thread's queue, never a write. |
| Pianissimo `shared_slot` and load-state statics | `pianissimo_backend.rs` | Process-global client. |
| Others | `AudioCaptureService` buffers (`audio/capture.rs`), `GLOBAL_DICTATION` (`logging/service.rs`), the download `verification_cache` and `download.http_clients` client cache (`download.rs`), `LiveDictationBackend.active_job`, `PianissimoBackend.active`, `HostProcess` `stderr_tail`/`reader`, the CLI `Canceller` (`cancel.rs`) | Leaf locks. The capture buffers are taken under `SharedController` by start/stop and without it by the capture worker and cpal callback. |

Observed acquisition order (outer → inner). Nothing enforces it; keep new code consistent:

Shortcut replacement order and rollback outcomes live in `hotkey/transition.rs` behind the
`Registrar` seam. `NativeRegistrar` delegates to the existing Tauri registration functions;
the command and settings watcher retain their own locks, health messages, settings handling,
and events. Startup uses `hotkey/startup.rs`: `prepare` validates the whole saved
profile configuration and selects its shortcuts or the safe fallback; `apply`
registers that set and cleans up the entire attempted set if registration fails.
Its result distinguishes registered, inactive after successful cleanup, and unknown
after failed cleanup. The launch caller releases the controller lock before
registration and retains diagnostic logging, health recording and event emission.
Startup runs synchronously before the settings watcher starts; it does not acquire
the runtime transition guard. The native registrar and its thread placement are
unchanged. Startup tests inject the same `Registrar` seam as the transition tests;
they exercise production selection and cleanup without Tauri or real OS shortcuts.

1. `HotkeyHealth.transition` is held for a whole hotkey transaction (`apply_hotkey_change`,
   settings watcher). Inside it the controller lock and the settings file lock are each taken
   and released in turn, never nested. The configuration lease (`acquire_hotkey_configuration`)
   is a flag, not a lock: `apply_hotkey_change` takes `transition` then the lease, the watcher
   the lease then `transition`. No deadlock (the lease is try-acquire), but a GUI hotkey change
   that races a watcher reload fails with "Finish or cancel the active dictation…" while idle.
2. Setters take the settings file lock first, release it, then take the controller lock.
3. `MeetingJobs` slot → `SharedController` (`begin_meeting_file`).
4. `SharedController` → `UpdateActivity` state (work leases dropped in controller methods)
   and → `LoggingService` locks.
   - (4b) `SharedController` → `HotkeyHealth.state`: `handle_hotkey_event` reads
     `health.operational_hotkey()` under the controller guard; no reverse order exists.
   - (4c) Live dictation's queued UI callback keeps `SharedController` through its
     generation/state check and synchronous main-thread UI commit. Tray updates
     briefly take `HotkeyHealth.state` and `SharedStatusItem`; neither has a reverse
     path to the controller. The UI adapters must not reacquire the controller or
     wait for a worker. This prevents a new recording from starting between an old
     callback's validation and its overlay/tray/window changes.
5. `PlainFileJobs.active` → `pending_cancels`.
6. Engine host `lifecycle` → `state`.
7. Whisper `load_lock` → `state` → `loaded_runtime` → `cached_runtime` (comment above the lock
   names in `transcription/whisper/mod.rs`). Both outer locks are try-locks with a grace period,
   so an inversion surfaces as `ModelBusy`, not as a deadlock.

**Poison policy ([ADR 0005](adr/0005-mutex-poison-policy.md)):** `[profile.release]` deliberately
does not set `panic = "abort"`, so a panic while a lock is held poisons it. Locks recover instead
of propagating: `sagascript_core::sync::lock_or_recover` (and `commands::lock_controller` for
`SharedController`) take the data, clear the poison flag and log `error!` with the lock name and
the last panic message (`install_panic_recorder`). Where a panic can leave state stale, recovery
restores a safe state first (`lock_or_recover_with`): the engine-host client forgets `loaded` so
the next request re-validates the host, and the whisper warm state is discarded. The whisper
`load_lock` deliberately still fails closed with its restart message; Whisper dictation holds it
across inference, so a panic mid-inference leaves that backend unavailable until restart. Every
`SharedController` lock, including those in `meeting_jobs.rs`,
`meeting_reprocessing_commands.rs` and the pre-warm `try_lock`, goes through `lock_controller`
(or recovers `TryLockError::Poisoned`). `Drop` impls always use the tolerant helpers. The
settings watcher runs each event under `catch_unwind`; its health is
`HotkeyStatus.settings_watcher`. The meeting-job slot and the meeting audio attachment
(`meeting_media.rs`) are separate mutexes that still fail closed with an error message.

## 4. Feature flags

| Crate | Feature | Default | Gates |
|---|---|---|---|
| app `sagascript` | `custom-protocol` | on | `tauri/custom-protocol` (serve the bundled frontend). |
| app | `diarization` | on | Forwards to core and CLI; without it the meeting import commands return "This build has no speaker diarization support." |
| app | `updater-smoke-test` | off | `SIGNED_UPDATE_MANIFEST_URL` → `http://127.0.0.1:34827/latest.json`; enabled only by `.github/workflows/test-build.yml`. |
| app, core, CLI | `dev-overrides` | off | Release builds honor `SAGASCRIPT_ENGINE_HOST` / `SAGASCRIPT_PIANISSIMO_MODEL_DIR` (`transcription/dev_overrides.rs`; debug builds always do). |
| core | `record` | off | `audio::capture` / `AudioCaptureService` (cpal; ALSA on Linux). The app always enables it. |
| core | `diarization` | off | `ort`, `rustfft`, `kodama`, `ndarray`; `meeting/reprocess/orchestrate.rs` (it clusters through the engine); `diarization/engine/` (and the re-exports of its old paths from `diarization`); the `diarize_eval` example. |
| CLI | `record` | on | The `record` subcommand. |
| CLI | `diarization` | on | `--diarize`, `meeting_reprocessing*` (the `meeting reprocess` command and the native backend), `speaker_args`. |
| ORT host | `dev-overrides` | off | Release builds honor `ORT_DYLIB_PATH`. |

`recording/` (the recorder's storage layer) has no feature: it is portable code that needs neither
`record` nor `diarization`, so a headless build and the lean CLI compile it.

Feature unification: `cargo test --workspace` builds core with `record` and `diarization`
(enabled by the app and CLI). CI therefore also runs core and CLI per package to keep the
no-feature builds honest, and asserts that `cargo tree -p sagascript-cli --no-default-features`
contains no cpal/ALSA.

DTW word timestamps (`transcription/whisper/words.rs`, `ContextProfile::TokenAlignment`) have no
feature (#371). DTW is a whisper.cpp context option and whisper.cpp is linked into every build;
`words.rs` uses only `whisper-rs` and core types, none of the `diarization` feature's dependencies.
So the lean CLI and a core built without features load a token-alignment context and run the word
tests; the `diarization` feature gates the ONNX speaker pipeline that asks for it, not the timestamps.
Do not put a `cfg(feature = "diarization")` on code in `transcription/whisper/` unless it names `ort`,
`ndarray`, `rustfft` or `kodama`.

## 5. Where tests live and how CI runs them

Shared fixtures: `sagascript_testsupport` (`TempDir`, `fake_settings`, `sha256_hex`, `isolated_cli_env`) and
`sagascript_core::test_support::meeting_transcript()`; use them instead of hand-written
`std::env::temp_dir()` paths, cleanup guards or env-scrub loops.

| Layer | Location | Local command | CI |
|---|---|---|---|
| Rust unit, app | sibling `foo_tests.rs` files, declared last in `foo.rs` as `#[cfg(test)] #[path = "foo_tests.rs"] mod tests;` (`commands/settings_tests.rs` and the other `commands/*_tests.rs`, `launch/mode_tests.rs`, `tray/status_tests.rs`, `meeting_jobs_tests.rs`, `paste/windows_clipboard_tests.rs`); inline `#[cfg(test)]` modules in smaller files | `cargo test` (app only), `cargo test --workspace` (everything) | every OS lane (`cargo test --workspace`) |
| Rust unit, core/CLI/protocol | inline, or sibling `foo_tests.rs` as in the app: core `download_tests.rs`, `recording/*_tests.rs` and `recording/flac/*_tests.rs` (decoded with `symphonia`, the independent decoder; fixtures are synthetic and the golden manifest is `tests/fixtures/recording/manifest-v1.json`), `settings/manager_tests.rs`, `settings/store_tests.rs`, `transcription/whisper/*_tests.rs` (one per module, declared with `#[path]`); CLI `transcribe_tests.rs`, `transcribe_file_tests.rs` (with the nested `transcribe_diarized_tests.rs` and `transcribe_pianissimo_tests.rs`), `meeting_reprocessing_tests.rs`; `sagascript-engine-protocol/src/tests.rs` | `cargo test -p <crate>`; release-only guard: `cargo test --release -p sagascript-core --lib dev_overrides` | `cargo test --workspace` and the per-crate feature-subset gates on every OS; the release guard in test-linux |
| Rust integration | `sagascript-core/tests/*.rs` (engine host against the fake host, chunk-merge golden, Pianissimo adapter; the recorder: `recording_kill.rs` re-executes the test binary and SIGKILLs the child mid-write (Unix only) and checks recovery against an independent encode, `recording_memory.rs` measures peak heap with a counting allocator, `recording_manual_files.rs` is ignored and writes files for `flac -t` / `afconvert` / ffmpeg checks); `sagascript-cli/tests/*.rs` (spawn `CARGO_BIN_EXE_sagascript`) | `cargo test -p sagascript-core`, `-p sagascript-cli` | macOS, Linux, Windows |
| ORT host | `src-tauri/engine-host/ort/src/**` | `cargo test` and `cargo clippy --all-targets -- -D warnings` in `engine-host/ort/` | test-linux (fmt, test, clippy); test-windows (test, clippy) |
| Engine-host protocol | golden transcripts `src-tauri/engine-host/test-vectors/protocol/*.jsonl` with the scripted `fake-engine.json` ([contract](engine-host-protocol.md#golden-transcripts)); replayed by `sagascript-engine-protocol/src/vector_tests.rs`, `engine-host/ort/src/server/golden_tests.rs` and `ProtocolServerTests.swift` | `cargo test -p sagascript-engine-protocol`; `cargo test --locked` in `engine-host/ort/`; `swift test` | `cargo test --workspace` in every OS lane (protocol crate); test-linux, test-windows (ORT host); test-macos (Swift) |
| CLI/app parity (#373) | `core::test_support::settings_ops_table` (the rows and what each must persist) with its own consistency tests; the CLI side `sagascript-cli/tests/settings_parity.rs` (the real `sagascript config` on a fake settings file per row), the app side `commands/persist_parity_tests.rs` (the real setters, child process, fake settings file) | `cargo test -p sagascript-cli --test settings_parity`; `cargo test -p sagascript parity` | every OS lane (`cargo test --workspace`) |
| MSRV | whole workspace, lean CLI, ORT host | `RUSTUP_TOOLCHAIN=1.88 cargo check --workspace --locked` (see CONTRIBUTING.md) | msrv-linux |
| Swift | `src-tauri/engine-host/coreml/Tests/EngineHostCoreTests/` | `scripts/build-engine-host.sh`, then `swift test` (`npm run verify -- --only swift`) | test-macos |
| Frontend unit and component (Vitest) | `src/**/*.test.ts` next to the module or component, in happy-dom; typed IPC mock, setup and component backends in `src/test/` ([docs/testing/frontend.md](testing/frontend.md)) | `npm run test:unit` (`test:unit:coverage` for a report) | frontend-linux; release-quality-gate, windows-package |
| Node | `test-*.mjs` and `test_*.mjs` anywhere under `scripts/` except `fixtures/` (`node:test`), each in one group of `scripts/node-test-groups.mjs`: `ui` (component source-text tests until #361 replaces them), `ci` (workflows, tooling), `release`, `codeHealth` | `npm run test:frontend` (all), `npm run test:ui` / `test:ci` / `test:release` | frontend-linux, test-windows |
| Code health | `scripts/test-code-health-*.mjs`, `tests/scripts/*.mjs` | `npm run test:code-health` | `code-health.yml`; the `scripts/` part also in frontend-linux, test-windows |
| Browser | `scripts/qa-*.mjs` with the mocked IPC in `scripts/fixtures/transcription-browser-mock.js` | `npx playwright install chromium && npm run test:browser` | frontend-linux |
| Python | `scripts/dictation_eval/test_*.py`, `scripts/diarization_sv/test_*.py` | `python -m unittest discover -s scripts/dictation_eval -p 'test_*.py'` | all OS (dictation_eval); Linux and macOS (diarization_sv) |
| Types | Svelte/TS, including the Vitest files | `npx svelte-check --tsconfig ./tsconfig.json` | frontend-linux |
| Transport contract | Rust: `transport_contract*` tests in `events_tests.rs`, `commands/settings_tests.rs`, `meeting_jobs_tests.rs` and `contract/` write or compare `contracts/transport/*.json` and `src/lib/ipc-contract.generated.ts`; TS: `src/test/transport.test.ts`, `src/lib/api.test.ts` ([contracts/README.md](../contracts/README.md)) | `cargo test contract` in `src-tauri/` (`SAGASCRIPT_BLESS_CONTRACTS=1` regenerates), `npm run test:unit`, svelte-check | with the app tests and the frontend suites |
| Formatting | Prettier over `src/`, `scripts/`, `tests/` (not `.svelte` yet; `.prettierignore`) | `npm run format:check` (`npm run format` fixes) | frontend-linux |
| Lint | ESLint over `src/` (TypeScript, Svelte), `scripts/`, `tests/` (`eslint.config.js`, baseline in `eslint-suppressions.json`) | `npm run lint` | frontend-linux |
| CLI smoke | release binary in `ci.yml` build jobs, `scripts/ci/smoke-cli.mjs` (one script for every OS; `basic` tier without a model: help, `config`, `list-models`, `formats`, completions of every shell; `model` tier: download + transcribe, `--json`, `--jsonl`, a closed pipe and the error object through `scripts/verify-json-cli-streams.py`) | `node scripts/ci/smoke-cli.mjs basic --binary <path>` | build-macos, build-windows (Windows tolerates the `model` tier, #357) |
| Conformance | `scripts/engine-host-conformance.py <host> --no-model` against a real host process; with `--model-dir <dir>` the full run | model-free: `npm run verify -- --only engine-host-conformance` (macOS); full run by hand with a downloaded model | model-free subset: the staged Core ML host in test-macos and the signed host in `release-build-macos.yml`; full run (release gate, each time right after a Pianissimo smoke): `release-build-macos.yml` against the host in the installed signed app (prebuild and fallback paths), `scripts/verify-release-draft.sh` against the host in the downloaded draft (promote path in CI, fallback path by hand) and the manual `test-build.yml` ([spec](engine-host-protocol.md#conformance)) |

CI (`.github/workflows/ci.yml`) has a test lane per OS (test-macos, test-linux, test-windows), a native
build lane with the CLI smoke tests on macOS and Windows, an MSRV lane and a frontend lane
(frontend-linux) on Linux, and the `check-*` aggregators that branch protection reads (`check-macos`,
`check-linux` and `check-windows` are required; [ADR 0009](adr/0009-merge-without-up-to-date.md)). The parts
every lane shares live once, outside the workflow (#358): `.github/actions/setup` (Python, the pinned
Rust toolchain, Node.js, the Rust cache, `npm ci`), `scripts/ci/cargo-gates.mjs` (the one list of cargo
commands, run by every lane with `--os`; the MSRV lane runs its `msrv` profile), `scripts/ci/smoke-cli.mjs`
and `scripts/ci/assert-lanes.mjs` (what an aggregator asserts about the lanes it needs). The same cargo
commands run on every OS except the gates marked `os:` in the list, each with its reason: formatting,
`cargo deny`, the core feature subsets (`diarization`, `record`), the lean-CLI build for the Python
suites, the ALSA tree check and the release-profile guard run on Linux only, the ORT host gates on
Linux and Windows. Everything else is `cargo clippy` and `cargo test` over the workspace, over core
and over the lean CLI (`--no-default-features`). Besides the cargo gates test-linux runs the clippy policy
counts (`scripts/clippy-policy.mjs`, which must not rise) and the offline diarization evaluation;
msrv-linux runs `cargo check --workspace --locked`, the lean CLI and the ORT host on the `rust-version`
toolchain (1.88), and check-linux requires it; frontend-linux runs `npm audit --audit-level=high`, the
frontend suites (Prettier, ESLint, Vitest, Node), Svelte types and the browser tests, without a Rust
toolchain or a Python setup (the few Node tests that call `python3` use the runner's), and check-linux
requires it too (SAGA-546 moved these out of test-macos, the critical path);
test-macos runs the Swift tests and the engine-host conformance subset; test-windows runs the frontend
suites except ESLint, Svelte types and the browser tests, and the Windows build identity gates. test-windows owns the Windows tests of every pull request:
`windows-package.yml` (on PRs touching `src/`, `src-tauri/`, `scripts/`, package files,
`.gitattributes` or the workflow itself) repeats `cargo test --workspace` and clippy only for
releases (`prebuild-release.yml`) and manual runs, on both architectures;
`release-quality-gate.yml` runs them for a release. A PR that only touches
`README.md`, `docs/release-readiness.md` or `docs/research/**/*.md` skips the native lanes
(`scripts/ci-docs-scope.mjs`). Locally, `npm run verify` runs the test and lint suites above
(`scripts/verify.mjs`, documented in [CONTRIBUTING.md](../CONTRIBUTING.md#running-tests));
`scripts/test-verify-ci-parity.mjs` keeps its check list in step with the commands the test lanes run,
gate list and setup action included. The `scripts/test-ci-*.mjs` tests read the workflows as parsed
YAML (`scripts/lib/ci-workflow.mjs`), not as text.
**Planned:** [#361](https://github.com/Magnus-Gille/sagascript/issues/361) phase B
replaces the remaining source-text tests in the `ui` group with component tests.

The repository's Actions cache holds 10 GB, and GitHub evicts the least recently used entries first
(SAGA-546). Every cache step saves only on main, except setup-node's npm cache, which saves on any ref
whose lockfile main has no entry for. Only the Rust lanes that use the setup action keep a Rust cache;
the release, Windows package and test builds compile cold. The setup action restores the native lanes'
models, and those lanes save them last, on main. Every cache that saves has a measured size and matrix
row count in `scripts/test-pipeline-cache.mjs`. The CI entries are read on every run and survive; the
LLVM, Windows package model and release model caches are read only by release and package runs, so they
are best-effort and usually the least recently used. The regular CI entries (about 7.0 GB) must stay under
90% of the limit, and all of them together (about 8.8 GB) must fit the limit. That is a steady-state
budget: GitHub evicts by last access, so a new Rust generation can still push a CI entry out.
Cargo.toml builds dependencies at `opt-level = 3` in the dev profile for local `cargo tauri build --debug`
(SAGA-399); that doubled the gate lanes' caches, so `scripts/ci/cargo-gates.mjs` passes
`--config 'profile.dev.package."*".opt-level=0'` to every compiling gate in CI only, with `opt-level=2`
exceptions for four pure-Rust audio codec crates (`flacenc`, `symphonia-bundle-flac`,
`symphonia-core`, `rubato`) in main-profile `src-tauri` gates so the recording soak/memory tests stay
fast (SAGA-546). The gate lanes' budget sizes are main's first saves under the original wildcard-only
override (2026-11-15), before those four codec exceptions were added.

## 6. Known drift and planned changes

- Event and payload exceptions are named in the catalogue rather than removed
  ([#347](https://github.com/Magnus-Gille/sagascript/issues/347), [contracts/README.md](../contracts/README.md)):
  `state-changed` also carries `settings_reloaded`; `navigate_tab` is snake_case;
  `transcription-progress` and `transcription-phase` have no GUI listener; the
  `model-download-progress` `model` field is a Debug name for Whisper. Twenty registered
  commands have no frontend caller (`COMMANDS_WITHOUT_A_CALLER` in `src/lib/api.test.ts`);
  removing them is undecided.
- Every command returns `Result<T, CommandError>` (`{ code, message, retryable }`, ADR 0006)
  and the frontend matches on `code` only. Still strings, **planned** for part 2b of
  [#360](https://github.com/Magnus-Gille/sagascript/issues/360): the payload of the `error`
  event, the file-transcription view treating a backend `cancelled` as cancelled, the hotkey path
  showing a cancellation as an error, and the "Try again" / "Download the model again" buttons.
- Only some CLI subcommands offer `--json` (`list-models`, `config list`, `glossary list`,
  `formats` and `config profiles list` do not), `--progress-json` events share stderr with prose
  and `tracing`, and a second Ctrl-C still force-quits from the signal thread
  (`cancel.rs`). Follow-ups of [#364](https://github.com/Magnus-Gille/sagascript/issues/364).
- Whisper and Pianissimo are selected by hand (`LiveDictationBackend::new(whisper, pianissimo)`);
  there is no engine trait. **Planned:** [#378](https://github.com/Magnus-Gille/sagascript/issues/378).
- `main.rs` was split in [#369](https://github.com/Magnus-Gille/sagascript/issues/369) and
  `commands.rs` in [#370](https://github.com/Magnus-Gille/sagascript/issues/370); update this map
  when files move.
- Left over from [#373](https://github.com/Magnus-Gille/sagascript/issues/373) (parts 1 and 2 are
  section 2.2). Each of these changes what a surface persists or prints, so each is a decision of
  its own: the GUI's model pick keeping the legacy fields in step (`set_profile_model` leaves
  `whisper_model`, `auto_select_model` and `pianissimo_dictation` as they were; today only the three
  commands the GUI never calls, `config set` and a language change move them); the legacy triple
  consistent in itself (`pianissimo_dictation` false when `config set whisper_model` or a change to
  Auto chooses a Whisper model, and true only while Pianissimo is chosen: a downgrade case of ADR 0007,
  rule 3; `config reset` of the three keys belongs here, as it moves one legacy field only); the
  `whisper_model` list of `config set --help` generated from `WhisperModel::ALL` (it lists 11 of the 21
  models; generating it changes help text); `config set initial_prompt` merging where
  `set_initial_prompt` replaces, and accepting aliases for a profile that detects its language where
  the app refuses; `config reset hotkey` leaving explicit bindings; the model lists, which are one
  `models::catalog` / `app_picker` but keep two sizes for Pianissimo (`list-models` the size on disk,
  the picker the download, the same in MB today) and `list-models` has no `--json`, as the ticket
  assumed; `list-models` marks the models the app hides without regard to the platform (where
  Pianissimo runs the picker also leaves out KB-Whisper Medium, which the list does not mark);
  `Settings::set_legacy_language` and `warm_model_plan_gated` still spell the choice of the default
  profile out (`HotkeyProfile::default_index` is it everywhere else); `app_controller.rs` still turns a
  model into its id through serde; the summary in `config --help` (`lib.rs`) lists 6 of the 15 keys.
- Most `async` Tauri commands in `commands/` have no `.await` and call synchronous helpers
  that write the settings file (`persist_and_sync` → `store::update`, under the settings file
  lock) on a Tokio worker. Model downloads and Pianissimo installs already do their file work
  on the blocking pool ([#368](https://github.com/Magnus-Gille/sagascript/issues/368)). **Not
  done in #370:** the setters stay `async fn`s that write on the worker. They cannot become
  plain `fn`s (a sync command runs on the main thread, ADR 0003), and `spawn_blocking` needs an
  owned handle on the controller, which Tauri manages by reference, so moving the write off the
  worker is a separate change.
