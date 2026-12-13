# Local iPhone transcription and text handoff pilot

[SAGA-587](https://tickets.gille.ai/gille/browse/SAGA-587/) covers the phone-only pilot for Marginal.
The recorder comes from [SAGA-536](https://tickets.gille.ai/gille/browse/SAGA-536/). The pilot results
inform [MARGIN-4](https://tickets.gille.ai/gille/browse/MARGIN-4/).

## Current evidence

At Sagascript revision `92eb20be35ae248e7314a2c0f650c64614a12ac7`, the repository has a macOS
Core ML engine host and desktop recording code. There is no iPhone app target or SAGA-536 iPhone
recorder on that revision. The prior handoff identified a design document in a local iPhone planning
worktree. The cloud continuation found no SAGA-536 implementation in its checkouts or in the visible
Sagascript branches. The signed build, physical-device observations, transcription measurements and
network trace are still pending.

The cloud continuation fixed the benchmark formatting at `814ecd24` after the initial
`frontend-linux` failure. Independent review confirmed the change was formatting only.
`frontend-linux` subsequently passed on that revision. See the
[GitHub Actions run](https://github.com/Magnus-Gille/sagascript/actions/runs/46303390838).

| Cloud check at `814ecd24` | Result |
| --- | --- |
| Format, lint and Svelte diagnostics | Passed |
| Vitest | 1,008 passed |
| Node frontend suite with CMake available | 485 passed, 10 skipped |
| Browser regression suite with system Chromium and mocked native IPC | Passed |
| Focused benchmark and command-line smoke test | Five tests passed and a synthetic 36-row replay matrix was accepted |

The synthetic replay verified report generation. Model quality, latency and the audio and text
boundaries still need measurements from the signed iPhone build.

## Resume on the Mac

1. Fetch the latest `saga-587/iphone-pilot` branch from
   [PR #624](https://github.com/Magnus-Gille/sagascript/pull/624) and use a separate worktree for
   changes. Check `git worktree list` and the local branches on the Mac for the SAGA-536 planning
   checkout. Identify the recorder implementation and record its repository and commit or PR. If
   the checkout contains only the design, finish the recorder under SAGA-536 before running the pilot.
2. Open the recorder's iOS project or workspace in Xcode. Confirm its app scheme and signing team,
   select the paired pilot iPhone and install the signed build. Record the installed build's source
   revision, iPhone model and iOS version. The Codex Linux environment had no Xcode or access to
   the pilot device.
3. Run the recording, offline engine comparison and Marginal handoff below. Keep live stop-to-text
   times separate from replay times. Use the connected capture with synthetic inputs to verify the
   network boundary and keep the original audio on the iPhone.
4. Attach the device evidence to SAGA-587 when Plane is reachable. The cloud proxy denied requests
   to `tickets.gille.ai` during the continuation. Rerun the affected checks and get an independent
   review of the resulting revision. Keep PR #624 in draft and SAGA-587 open until the recorder and
   device evidence are available.

## Action Button and recording

Use the recorder’s start/stop operation in one Sagascript App Shortcut. Assign that shortcut to the
Action Button. Apple documents the button as a shortcut launcher and describes the use of a Live
Activity with `AudioRecordingIntent`. The gesture and any unlock prompt must be observed on the phone.
[Action Button](https://developer.apple.com/design/human-interface-guidelines/action-button) ·
[AudioRecordingIntent](https://developer.apple.com/documentation/appintents/audiorecordingintent)

Record the iPhone model, iOS version, signed build revision, shortcut setup and observed gesture.
For each case record whether capture started, how it stopped, whether the file played locally, and
what the user saw on lock, reopen or recovery.

| Case | Record on the device |
| --- | --- |
| Unlocked start and stop | Gesture, start feedback, stop feedback and saved duration. |
| Locked start and stop | Whether either operation asks for unlock and whether sound is captured before unlock. |
| Start unlocked, then lock | Continued capture and ability to stop while locked. |
| Audio interruption or route change | Actual state, visible interruption, playable saved audio and the next recording. |
| Relaunch after normal stop and after termination during capture | Completed file survives and recoverable partial audio is labeled; the next recording succeeds. |
| Fresh launch offline with no model | Capture, local playback and explicit model availability feedback. |

## Compare transcription engines offline

Stage the model assets on the device before the test. Note the exact app, runtime and model
revisions, compute configuration and any unavailable model or locale. Use the same device and
signed build for all candidates.

- **Pianissimo** is the Swedish candidate. Record the exact iOS-compatible conversion and license
  attribution if used. Sagascript’s desktop host does not establish iOS support.
  [Klang model card](https://huggingface.co/KlangAI/pianissimo-sv)
- **Parakeet TDT 0.6B v3** includes Swedish and English. Measure code-switching on the mixed clips.
  [NVIDIA model card](https://huggingface.co/nvidia/parakeet-tdt-0.6b-v3)
- **Apple SpeechTranscriber**, or **DictationTranscriber** where appropriate, is a candidate for
  locales confirmed available on this device with the assets installed. Record the module, locale
  and iOS build. For any legacy `SFSpeechRecognizer` comparison require on-device recognition on the
  request and check that the recognizer supports it.
  [SpeechTranscriber](https://developer.apple.com/documentation/speech/speechtranscriber) ·
  [AssetInventory](https://developer.apple.com/documentation/speech/assetinventory) ·
  [On-device recognition request](https://developer.apple.com/documentation/speech/sfspeechrecognitionrequest/requiresondevicerecognition)

1. Record each [fictional script](../../test-audio/saga-587-iphone-references.json) once. Keep the
   files in app-local storage on the phone. Hash the bytes of each benchmark input before decoding
   or resampling and reuse those bytes for every model and trial.
2. Enable airplane mode and confirm both Wi-Fi and cellular data are disabled. Run candidates
   against all six inputs. Collect three cold and three warm trials per clip and candidate. For each
   cold trial, relaunch the process with the staged assets and no loaded model. For warm trials,
   prime the model in the same process and reuse its loaded state. Note that a process relaunch
   does not guarantee the OS disk cache is cold. Record order, thermal state changes and failures.
3. Measure the real flow on the phone from stop to selectable final text with a monotonic clock.
   For the repeated matrix use the app's same processing and result publication path, starting the
   clock when an already saved fixture is submitted. Keep the stop-to-text measurements separate
   from fixture replay. Include a cold and a warm live recording for each viable candidate.
4. Score the text with model labels hidden. Mark the name, number and negation individually and
   whether the original meaning survived. Accept harmless spelling or numeric formatting differences
   only if the fact remains identifiable and equivalent. Record availability and these quality
   counts before comparing latency. Keep failed runs visible.

Enter one object per replay in a JSON array. Keep audio, transcripts and Marginal reply context out
of the results file. An available candidate that fails a trial has `result: "failed"` and omits
`elapsedMs` and `quality`. Record the category of failure separately. A candidate unavailable on
this device belongs in the observations with its reason.

```json
[
  {
    "model": "parakeet-v3@example-revision",
    "clip": "mixed-01",
    "audioSha256": "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
    "cache": "cold",
    "trial": 1,
    "result": "ready",
    "elapsedMs": 1234,
    "quality": { "name": true, "number": true, "negation": true, "meaning": true }
  }
]
```

The example is a single illustrative row. Run `node scripts/iphone-pilot-benchmark.mjs RUNS.json`.
The report shows completed, failed and missing trials, quality counts and median replay latency by
language and cache state. A missing trial exits with status `2` after printing the partial report.
An invalid file exits with status `1`. `complete` describes the matrix for the models in the input.
Compare that set against the candidate inventory on the device before accepting the report.

## Prove the local boundary

Start with a Sagascript App Intent that returns the selected text and a separate explicit Marginal
App Intent that opens that text as a draft. Configure both app-specific actions in Shortcuts for the
test. After selecting text, the user explicitly runs the named handoff shortcut. Verify the
available return and input types on the phone. Sagascript's export must also work without Marginal.
Marginal retains the report, workspace, agent address and reply token. Imported
text is draft content and cannot select a destination, change an open reply's context or submit a
reply. Confirm the content and destination in Marginal before sending.
[Returning a value from an App Intent](https://developer.apple.com/documentation/appintents/returnsvalue)

- Verify the two app-specific actions work offline with only selected UTF-8 text. Use a fictional
  canary in the selected text and different canaries in the rest of the transcript and Marginal
  context. Capture, transcribe, select text and dismiss the selection without running the shortcut.
  Confirm Marginal stays untouched. Repeat the selection and deliberately run the shortcut. Confirm
  only the selected canary crosses into the draft and the original audio stays in Sagascript.
  Exercise a different configured action, missing input, and input outside an active reply. Confirm
  they do not replace an active draft, route to a different report or submit a reply.
- Inspect the signed build, effective entitlements, linked dependencies and capture, transcribe,
  persistence and handoff paths. Check for network clients, analytics and automatic sync, and
  verify the recording storage is excluded from backup. Record the build and dependency revisions
  that were inspected.
- Repeat those operations on a controlled connected network with synthetic data and a device traffic
  capture. Include a known test request from a separate app as a positive control and use local
  app-side network instrumentation where available. Record interfaces and capture limits. Check for
  app-attributable traffic on capture, transcription, export and subsequent idle/relaunch. Airplane
  mode is evidence for offline usability. Use the connected run and source/build inspection to
  assess the network boundary within the limits of the instrumentation.

Attach the device observations, comparative report, separate live latencies and network evidence to
[SAGA-587](https://tickets.gille.ai/gille/browse/SAGA-587/). If iOS prevents a step, retain the exact
device state and observed OS behavior alongside the result.
