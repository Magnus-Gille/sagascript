# Configuration files

Sagascript keeps its user-managed configuration in the XDG configuration
directory on every Unix desktop, including macOS:

```text
${XDG_CONFIG_HOME:-$HOME/.config}/sagascript/
├── sagascript-settings.json
├── glossary.txt
└── glossaries/
    ├── default.txt
    └── swedish.txt
```

`XDG_CONFIG_HOME` must be an absolute path. An unset, empty, or relative value
falls back to `$HOME/.config`, as required by the XDG Base Directory
Specification. Windows keeps the same file layout below its normal per-user
configuration base when no XDG path is supplied.

On macOS, `XDG_CONFIG_HOME` must be present in the app process environment.
Finder, Dock, Spotlight, and login-item launches do not normally inherit values
set only in shell startup files. Use the standard `$HOME/.config` location, or
configure the variable for GUI processes as well, to keep GUI and CLI paths
identical.

The JSON file contains application settings and dictation profiles. Each
profile owns its language, model (`auto`, a compatible Whisper ID, or the
language's Pianissimo model `pianissimo-sv`, `pianissimo-da` or `pianissimo-no`), shortcuts and
dictionary. The plain-text files under
`glossaries/` contain one entry per line. On upgrade, the old `glossary.txt`
hint source is copied into the profiles while the original file is retained
for rollback; it no longer participates in dictation. Auto-detect profiles
use their dictionary as hints only, without deterministic alias replacement.

**Model rule.** Each dictation profile's **language is locked at creation** —
it is the profile's identity and cannot be changed in place in Settings,
`sagascript config profiles update`, or `Settings::apply_profiles_change`. To
dictate in another language, create a new profile for that language (you can
create multiple profiles per language, each with its own shortcut, model and
dictionary). The **model belongs to the profile**, not to a global setting, and
stays freely selectable among models that support the profile's language.
`auto` (the default) resolves to the recommended model for the profile's
language; each Pianissimo model serves only its own language (`pianissimo-sv`
Swedish, `pianissimo-da` Danish, `pianissimo-no` Norwegian). The **dictionary
belongs to the profile** and therefore always matches its language. File
transcription keeps its own separate model choice (`file_transcription_model`).

The legacy `config set language` / `set_language` commands still update the
default profile and retain the #260 reset-to-`auto` safety net (resetting only
that profile's incompatible model to `auto` with a notice) for older settings
files and imports.

Decision records: 2026-10-02 (#260) - the model is per profile and file
transcription is separate; 2026-10-02 (SAGA-295) - the profile language is
locked at creation while the model stays selectable within that language.

The file still carries the older global `whisper_model`, `auto_select_model`
and `pianissimo_dictation` so that a downgrade finds something sensible; they
decide nothing while a profile has a model. Changing the default profile's
language (`config set language`, `config reset language` or Settings) sets
`whisper_model` to the language's recommended model and `auto_select_model` on.
`config set whisper_model|auto_select_model|pianissimo_dictation` moves its
field together with the profile's model, and so do the app commands of the same
names, which the Settings window does not call: its model pick sets the
profile's model alone and leaves these fields as they were (#373). A language
is written as its code or its English name (`sv`, `swedish`) by `config set
language`, `config profiles ... --language` and `--language` of the other
commands alike.

Supported languages are English (`en`), Swedish (`sv`), Norwegian (`no`),
Finnish (`fi`), Danish (`da`) and auto-detect (`auto`). Danish uses Klang AI's
Danish Pianissimo model (`pianissimo-da`) where Pianissimo runs (macOS 14+ on
Apple Silicon, Windows on ARM) and the multilingual Whisper models elsewhere
(Medium is the recommended one there). Each Pianissimo model serves only its own
language: `pianissimo-sv` Swedish, `pianissimo-da` Danish, `pianissimo-no`
Norwegian. Norwegian Pianissimo covers Bokmål only (Nynorsk is not supported yet)
and is opt-in: Auto stays on NB-Whisper Base, and you pick `pianissimo-no` in the
profile or with `--model pianissimo-no`.

Use the CLI to discover the effective paths rather than duplicating the
resolution rules in scripts:

```console
sagascript config path
sagascript glossary path
sagascript glossary path --profile swedish
```

Without `--profile ID`, CLI commands use the default profile (or the first
existing profile when no `default` ID exists). Pass `--profile ID` for another
profile's language, model and dictionary. A non-empty one-run `--hint`/`--prompt`
adds decoder context for that run without changing the saved profile dictionary.
Existing profile dictionaries and legacy source files are preserved on upgrade.

The GUI and CLI watch and update the same files. Atomic writes preserve
user-managed symlinks, so the files can be checked into a dotfiles repository.

## Push-to-talk and toggle together

Each language profile can have a push-to-talk shortcut, a toggle shortcut, or
both. Hold the push-to-talk shortcut while speaking; release it to transcribe.
Press and release the toggle shortcut to start, then press it again to finish.
Only the shortcut that started the recording can finish it.

For example, on macOS use Command+S and Command+E for Swedish and English
push-to-talk, with Shift+Command+S and Shift+Command+E for toggle. A programmable
button can send the appropriate toggle combination; configuring that device
is separate from configuring Sagascript.

Set these in Settings, or use `sagascript config profiles --help` and the
`add`/`set` commands' `--push-to-talk-shortcut` and `--toggle-shortcut` options.
Use `sagascript config profiles list` to find the profile IDs first.
The CLI's `--clear-push-to-talk-shortcut` and `--clear-toggle-shortcut` options
remove explicit bindings. Clearing both restores legacy shortcut behavior;
it does not disable the profile.

Existing profiles without explicit per-mode shortcuts retain their saved
shortcut and legacy push/toggle behavior. Opening Settings does not migrate
or save them. Once either per-mode shortcut is configured, those explicit
bindings determine the behavior, independently of the legacy global mode.

## Extended function-key shortcuts

Bare F13–F24 shortcuts are supported on macOS and Windows. Ordinary keys and
F1–F12 still require a modifier. Linux keeps accepting previously valid
modified F13–F24 configurations, but bare extended function keys remain
unsupported by the current backend.

On macOS, bare F13–F24 use an AppKit event monitor and therefore require the
installed Sagascript app to have Accessibility permission. This is an explicit
product/privacy tradeoff: macOS delivers every system KeyDown/KeyUp event to
the monitor callback, but Sagascript immediately discards any event that is not
one unmodified F13–F24 scalar. Non-matching events are not logged, stored, or
sent anywhere. The monitor exists only for the lifetime of the app process.
Users who do not want this access can continue using a modified shortcut.

The native path covers the whole range rather than only F21–F24 because a
runtime probe of the locked `global-hotkey` 0.7.0 Carbon path on macOS 26.6.2
(build 25G83) found that bare F13–F20 all reached `RegisterEventHotKey` but were
rejected there; F21–F24 failed earlier as unknown scancodes. The source mapping
for F13–F20 therefore did not provide a working permission-free registration
path. This probe was run on 2026-09-04 before adopting the AppKit monitor.

## The ISO section key (Command+§)

Apple ISO keyboards (Swedish, Norwegian, Danish, Finnish, UK and others) have an
extra key left of `1` that is labelled `§` on most of them.
It is a physical key of its own (macOS virtual key `0x0A`, DOM code `IntlBackslash`), separate from the `` ` `` key.
Sagascript names it `IntlBackslash`, so `Command+§` is written `Command+IntlBackslash`:

```bash
sagascript config set hotkey 'Command+IntlBackslash'
```

On macOS and Windows, pressing the key while recording a shortcut in Settings captures it automatically, and macOS shows it as `§`.
`IntlBackslash` is not supported on Linux: the current backend can register a different physical key on some layouts. Choose another shortcut on Linux.
Like every other modified shortcut it is registered through the platform hotkey API and needs no Accessibility permission.
The crates.io release of `global-hotkey` cannot register this key yet, so `src-tauri/Cargo.toml` pins the upstream commit that added it (tauri-apps/global-hotkey#216).

## Choosing the microphone

In the app it is the Microphone menu on the Dictate tab. `sagascript devices` lists the input devices and marks the system default and the one
dictation will use. `sagascript config set input_device "MacBook Microphone"` makes live
live dictation (the app's shortcut and plain `sagascript record`) record from that device, by name;
`sagascript config reset input_device` (or an empty value) goes back to the system default.
A configured name that is not connected falls back to the system default for that recording.
Recorder mode (`record --quality`, the app's Record tab) still uses the system default input.
With Bluetooth headphones, a wired or built-in microphone keeps playback in the
high-quality profile, because opening the headset's own microphone switches it to the
low-quality call profile. This does not change the system default input or output.

## Dictation latency diagnostics

The macOS app writes local JSONL events to
`~/Library/Logs/Sagascript/sagascript.log`. Match events by `dictationSession`
when comparing a Bluetooth headset microphone with the Mac microphone.
The new performance events contain timings, sample counts, sample rate, and
decoder settings, but no audio, transcript text, or device names.

Engine events (category `Engine`): `engine_unloaded` with `reason`
(`memory_pressure` or `unused`) and the unloaded `models`, and `memory_pressure`
with the `level` and what was `unloaded`. An unload by the idle timer happens
inside the engine host and is not logged. Use these to explain a cold load.

Hotkey events (category `Hotkey`): `hotkey_event` with the `shortcut` and a `state`
(`pressed` or `released`), one per key event the app receives. A press that is
missing here never reached the app, which tells a lost keystroke from a dictation
that started and failed.

Focus and paste-target diagnostics (hotkey, overlay, activation steps, allowed
paste checks, startup events) are logged at debug level. They appear in
`~/Library/Logs/Sagascript/sagascript.log` only when `RUST_LOG` contains
`debug`, for example `RUST_LOG=debug`. Any `RUST_LOG` value containing `debug`
(or `trace`) enables all debug entries in the app log. Paste rejections, focus
restore attempts, copy fallbacks, and withdrawn launch activations stay at info.

- `capture_stopped` reports `captureRequestToStreamPlayReturnMs` and
  `captureRequestToFirstAudioCallbackMs`. These start at the capture request,
  not the shortcut event; they separate stream setup from first-buffer delivery.
- `dictation_phase_timings` also carries `buildProfile` (`release` or `debug`; a debug
  build is not representative for latency) and separates model readiness, Whisper duration, and
  paste completion. `keyUpToCaptureStoppedMs` includes any minimum-recording
  top-up delay (up to 300 ms); it is not a pure device-stop measurement. In
  toggle mode, the origin is the second shortcut press instead of key-up.
- Missing stages are `null`. Paste completion is measured only when its
  main-thread callback reports a result. The app waits at most two seconds
  for that result before returning to idle; a callback already dispatched may
  still run later. `pasteOutcome` distinguishes success, failure, and timeout.

Quiet cancellation and no-speech-marked Whisper output do not replace the last
useful dictation or paste text. Capture failures are errors, not silence. If
the input stream fails partway through a recording, the partial recording is
not automatically transcribed or pasted. These measurements help diagnose
startup latency; they do not establish that Bluetooth caused a delay or that
the first spoken word was captured.

Before live dictation decoding (GUI and CLI `record`), a local near-silence guard
examines 20 ms frames of 16 kHz audio. If every frame's RMS level is below 0.0015,
the capture returns empty text without running Whisper. A frame above this
conservative floor keeps the entire recording, including its beginning; no
minimum word duration is imposed. This is separate from optional Silero VAD and
does not download a model or send audio anywhere. Explicit `[BLANK_AUDIO]`
artifacts are also removed from display text; ordinary words such as “tack” and
“thank you” are never blacklisted. File/diagnostic APIs and model warmup are
unchanged. Louder microphone noise can still reach Whisper, so acceptance testing
should include silent taps and short spoken words on each microphone in use.

The tray menu and the top of Settings show the release version, build revision,
and build date. The CLI exposes the same identity with `sagascript --version`.

## Overrides and migration

`SAGASCRIPT_SETTINGS_PATH=/absolute/path/to/settings.json` selects one exact
settings file for an isolated CLI session or test. A relative value is resolved
from the process working directory and still disables normal-settings migration.
Its sibling `glossary.txt` and `glossaries/` directory are used for that session.
While this override is active, Sagascript does not inspect or migrate normal user
settings.

On the first launch after upgrading, Sagascript copies the existing macOS
settings from `~/Library/Application Support/ai.gille.sagascript/` into the XDG
directory. The old file remains available for rollback. Any embedded global or
profile dictionaries are written to their new text files and removed from the
JSON copy. Existing Accessibility authorization remains valid because the app's
signed bundle identity does not change.

The settings file records a `schema_version`. A newer Sagascript migrates an
older file once, at startup. It keeps writing the version markers that earlier
releases read (`model_lineup_version`, `engine_defaults_version`,
`profile_glossary_migrated`), so going back to an earlier release does not
migrate the file again. If a value cannot be read, for example a model that only
a newer release knows, that setting uses its default and a warning names it; every
other setting is kept. The file stays as it is until the next save, which first
copies its exact contents to `sagascript-settings.json.bak` (then `.bak.1`, ...).
See [ADR 0007](adr/0007-settings-file-evolution.md).

## Engine warm-up (Pianissimo)

Decision (#277): the Pianissimo engine now loads in the background by default so
the first dictation does not wait on a cold model.

- `engine_prewarm` defaults to `on_app_start` (it was `on_key_down`): the model
  loads at app start, after system wake and when a profile switches to
  Pianissimo. Key-down still warms after an idle unload. `off` loads lazily.
- `engine_idle_unload_minutes` defaults to 60 (was 10).
- Migration (`engine_defaults_version` 1): settings still on the old defaults
  move to the new ones once; an explicit non-default choice is kept.
- The model is unloaded when the system reports `critical` memory pressure (a
  `warning` only logs; idle engine only;
  a wake then does not reload it for 5 minutes) and when no profile uses
  Pianissimo any more. A busy engine is left to the idle timer. Key-down is not
  held back: the dictation that follows loads the model anyway, so loading at
  key-down only moves that load in front of the user's speech (#397).
- Key-down (and wake) on a model that is already loaded sends one canary
  prediction (`warm`, see `docs/engine-host-protocol.md`), unless `engine_prewarm`
  is `off`. macOS can evict a loaded model's Neural Engine program; the canary
  then recompiles it while the user is still speaking instead of after key-up
  (#397). It takes no window slot and is skipped while a window is queued or
  running. The engine host also runs
  a canary after memory pressure eases and after wake. `SAGASCRIPT_ENGINE_KEEPALIVE_S`
  (host environment, at least 60) adds a periodic canary; off by default, see
  `docs/benchmarks/pianissimo-ane-eviction.md`.
- The overlay shows "Loading model..." only for loads that keep the user
  waiting, with an indeterminate progress bar under the label (the engine host reports
  no load percentage, SAGA-577); background warm-up failures are logged, not shown as dictation errors.
- Warm-up reports where its time went, phase by phase (SAGA-543). The log line
  of a background warm-up carries `verify_ms`, `host_start_ms`, `load_ms` and
  `canary_ms` (`-` for a phase that did not run: a cached client is not verified
  again, a running host is not started again, a loaded model is not loaded
  again). `sagascript engine warm` prints `model_verified`, `host_start` and
  `model_load` on their own lines (`skipped` when the phase did not run), named
  like the `engine doctor` steps, before the existing "Engine warm in ..." and
  canary lines.

## Voice samples (SAGA-616)

Off by default. With `voice_samples_enabled` on (Settings > Advanced > "Save voice samples", or
`sagascript config set voice_samples_enabled true`), each successful dictation of 1 to 30 seconds
is kept as a 16 kHz mono WAV plus a JSON file with its text in
`~/Library/Application Support/Sagascript/VoiceSamples/` (Windows: `%APPDATA%`). The folder
is local only and capped by `voice_samples_max_mb` (default 2048); oldest uncorrected samples go first.
Turning the setting off stops saving but keeps the samples. Manage them with
`sagascript voice-samples status|list|correct|export|delete`; see
[ADR 0011](adr/0011-local-voice-samples.md).
