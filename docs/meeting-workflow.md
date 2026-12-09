# Local meeting import and review

In **Transcribe**, select an explicit language profile when its personal
dictionary should apply, enable **Speaker diarization**, and open or drop one
recording. A file-only prompt adds temporary decoder context. Language, model,
and dictionary are frozen together when the import starts; editing settings
afterward does not reinterpret that job.

The review shows speaker groups and timestamps. Rename a speaker or merge one
speaker into another, then explicitly export plain text, Markdown, JSON, SRT,
or WebVTT. Speaker operations use the same validated core implementation as the
CLI. Export opens a native Save dialog and requires a **new filename**: existing
recordings and documents are never overwritten. A cancelled Save dialog writes
nothing. Export errors leave the review available for retry.

## Local data and cancellation

- Opening a recording does not capture the microphone, paste text, submit a
  message, or upload audio. Required models must already be available; missing
  models produce an actionable download instruction rather than a silent
  download during import.
- This MVP retains one current job and the current review in app memory. It
  does not create a recording library or automatically persist transcripts,
  speaker names, dictionaries, or a diarization cache. Restarting the app loses
  an unexported review. Preserve wanted results with an explicit export.
- Failed or cancelled imports leave the previous valid review visible. The
  original recording is read-only. A source SHA-256 binds the document to its
  bytes; the file is checked again before a result is accepted.
- Each import owns a separate backend and a generated job ID. Only the matching
  ID can cancel it; the live-capture lease remains held until its native worker
  and scoped children have actually stopped. **Cancelling** is not reported as
  completed cancellation while an ONNX/codec/resampler call is still running.
- Decode and processing boundaries check cancellation. Native Whisper receives
  abort requests on the job's own backend. Native operations without an abort
  interface must finish their current call. After 30 minutes the app requests
  cancellation but still waits for actual worker termination; it never detaches
  a busy worker and claims success.
- Progress is stage-based, not a fabricated percentage. If status retrieval
  fails, use **Retry status check**; this resumes observation of the same job
  and does not start another transcription.

## CLI equivalent

Discover current arguments with `sagascript --help` and
`sagascript transcribe --help`. The meeting producer requires the `diarization`
build feature and exactly one regular input file; directories, recursive mode,
and multiple inputs are rejected before inference. Hashing is streaming and
limited to 2 GiB; decoded audio and transcript duration retain the four-hour
ceiling. Legacy `--json` and `--jsonl` contracts are unchanged.
The controlled meeting decoder rejects 64 consecutive corrupt packets instead
of retrying indefinitely. Finite final timestamps extending into Whisper's
padded window are clipped to the decoded duration in the meeting document;
invalid starts and non-finite timestamps remain errors.

```sh
sagascript transcribe meeting.m4a --diarize --meeting-json --language en --model base.en
sagascript meeting inspect meeting.json
sagascript meeting rename meeting.json --speaker SPEAKER_0 --label Chair
sagascript meeting merge meeting.json --from SPEAKER_1 --into SPEAKER_0
sagascript meeting export meeting.json --format vtt
```

The CLI commands read their input and write the new document/export to stdout;
they never modify the input file. If redirecting stdout, use a different,
previously nonexistent destination. The GUI exporter enforces this itself;
shell redirection is controlled by the caller. Existing CLI `--diarize-cache`
remains the explicit cache-reuse path; this GUI MVP does not silently enable it.

## Review recordings made in Sagascript

In **Record**, select **Review meeting** on a finished recording to identify
speakers and open the review. Transcription runs on each saved track independently.
The status shows when the app reads audio, separates speakers, or transcribes speech.
**Cancel review** remains pending until the run stops. If the review finishes first,
the app displays the result and explains what happened.
The resulting timeline keeps both the speaker and the microphone or system-audio
source for each segment. Speaker corrections change the label or assignment,
while the source stays tied to the segment. Save the editable review or export
the reviewed transcript using the same formats as for an audio import. The
source accompanies the edited speaker name in text and subtitle exports.

```sh
sagascript recordings transcribe ID --diarize --meeting-json > meeting.json
sagascript meeting inspect meeting.json
sagascript meeting export meeting.json --format vtt
```

These documents use schema version `3`. The source digest identifies the bundle
of aligned microphone and system-audio tracks. The `recording` field includes
the recording ID, the source of each segment, and the number of skipped echoes.
Use **Reveal** in Record to find the original audio, or export the tracks with
`sagascript recordings export ID --layout tracks --format wav --output DIRECTORY`.
The review's single-file audio attachment and reprocessing apply to ordinary
file imports.

## Document contract

Schema version `1` carries source SHA-256, language/model identifiers, duration,
stable segment IDs, text/time bounds, speaker IDs, and display labels. The
language field uses the frozen selection; `auto` is not a detected language
assertion. Validation
rejects unsupported versions, duplicate IDs, unknown speakers, non-finite or
out-of-range times, invalid labels, and excessive counts/text. New segments are
ordered by start/end and receive stable ordinal IDs. Rename/merge returns a new
validated document without changing segment IDs, text, timing, or source hash.

Transcript JSON can be reopened with `meeting inspect` and the other CLI
document commands. The app saves the editable document as **Review JSON**.
Reopen it from **Transcribe** with **Open saved meeting…** to continue editing.

## Acceptance checklist

Automated contract, cancellation, export/no-overwrite, CLI and frontend tests
are necessary but do not prove installed-app behavior. Test a signed candidate
on each target platform with a real 15–30-minute meeting: import with the chosen
profile, inspect timestamps/speaker boundaries, rename, merge, export all five
formats, cancel during different stages, and retry a failed import. Verify that
the previous review and the recording survive failure/cancellation, then check
normal dictation still works.
Also test a large-model import for memory pressure: the live dictation backend
can retain its warm model while the separately owned meeting model is loaded.
Record the candidate's displayed version and build ID. The [frozen AMI ES2003a
fixture](benchmarks/data/meeting-evaluation/ami-ES2003a.json) is a four-speaker
English meeting from the corpus training split. Its source WAV, decoded PCM and
annotation hashes match the [historical baseline inputs](research/meeting-evaluation-2026-09-06/README.md).
The [frozen ICSI Bmr013 fixture](benchmarks/data/meeting-evaluation/icsi-Bmr013.json)
adds an unscripted 48-minute meeting with seven active speakers and overlapping
turns from the ICSI evaluation split. Each manifest pins the official mono headset
mix, the annotation policy and the adjacent RTTM and full-recording UEM. Use both
reference files with the acoustic scorer in
[the diarization evaluation guide](benchmarks/diarization-cli-evaluation.md).
Run the signed native Voice Memos check and the platform-specific
[staged recording checks](recorder-hardware-checklist.md#system-audio-and-meeting-acceptance)
separately. For the Mandarin stress test, the
[AISHELL-4 reference window](benchmarks/data/meeting-evaluation/aishell4-S_R004S01C01-prefix-1200.json)
pins 20 minutes from the test split and records the verified speaker-time
reference. Source audio decoding and candidate DER/CER for that window are pending.
Swedish, Finnish and Norwegian meeting acceptance still need separately reviewed
recordings.
