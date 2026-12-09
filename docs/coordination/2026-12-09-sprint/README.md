# Sagascript 1.5.0 sprint coordination

Working snapshot for the December 9–18 sprint. Use the draft pull request for
discussion, review comments, and merge decisions. Keep changes and verification
evidence in Git commits so the next agent can reproduce the state under review.

## Current branches

- Snapshot branch: `codex/saga-167-meeting-integration`.
- Starting point: v1.4.10 (`d18d281aa07cddd2407ed69112d8c1c836c3a9b1`).
- At snapshot time, `main` was at `9553c60c670692aaf0f48b2832cc4f40dc0272b4`.
  [PR #618](https://github.com/Magnus-Gille/sagascript/pull/618) landed the Record
  source picker. [PR #653](https://github.com/Magnus-Gille/sagascript/pull/653)
  landed the first per-source transcription path. Their merged changes overlap
  this branch in the UI, IPC, browser mocks, CLI and per-source assembly.
  Reconcile the merged implementations before considering an integration PR ready.
- For agent handoffs, write the branch, head SHA, ticket, paths you own and exact
  verification evidence in the PR. Share aggregate results and public fixture
  identifiers only.

## Work and open verification

| Ticket | Work in this snapshot | Still needed |
| --- | --- | --- |
| [SAGA-289](https://tickets.gille.ai/gille/browse/SAGA-289/) | Native macOS process taps and Windows loopback, separate local/system timelines, speaker attribution and stereo drift correction. Synthetic test distinguishes one local and two remote speakers. | Four 30-minute staged tests, one GUI and one CLI on each OS, including permissions, gaps, device changes, and stereo drift. Use signed macOS builds and the internally verified Windows candidate for this staged recording. D3 documents Apple Silicon and macOS 14.4+ for capture, with microphone fallback on earlier macOS. |
| [SAGA-167](https://tickets.gille.ai/gille/browse/SAGA-167/) | Recording-to-review workflow with source-aware speaker edits/export. AMI ES2003a and ICSI Bmr013 fixtures, annotations and checksums are frozen in [the public suite](../../benchmarks/data/meeting-evaluation/). | Native signed Voice Memos import and full live workflow acceptance. The fixed public many-speaker fixtures have native candidate scores below. A Mandarin AISHELL-4 reference window is pinned. Audio verification and paired benchmark results are pending. |
| [SAGA-329](https://tickets.gille.ai/gille/browse/SAGA-329/) | Native comparison retains both scoring collars and checks fixture, reference and output identity. | SAGA-322's 19 human-reviewed windows are required for held-out adoption. Public comparisons and the recorded adoption decision remain open. |
| [SAGA-602](https://tickets.gille.ai/gille/browse/SAGA-602/) | The macOS build selects and verifies the measured static ONNX Runtime 1.28.0 archive. In the 59-second fixture two optimized builds produced identical results at 1.30 and 0.76 GB physical peak. The new build completed SoU40 at 2.82 GB. | Explicit macOS 13 runtime evidence, and a full older-library long run on a suitable runner if available. The old run hit the 4 GiB guard. M5's isolated Linux builder can run suitable checks; the requested acceptance runner in INFER-571 is pending. |

The signed-device checklist is in [recorder-hardware-checklist.md](../../recorder-hardware-checklist.md)
and [meeting-workflow.md](../../meeting-workflow.md). Run workspace tests/clippy,
the lean CLI, frontend tests and native CI against the reconciled head.
This branch is a working snapshot. Production release and signing have their own acceptance steps.

## Measurement receipts

- [Build identities](matched-builds.json) pins both optimized CLI binaries at
  the same source revision, with only the ONNX Runtime library changed.
- [59-second SimSAMU release fixture](matched-release-gate.json) records the
  memory, time and identical native diarization output, with DER measured at
  collars of 0 and 0.25 seconds.
- [74-minute SoU40](SoU40-ab-receipt.json) preserves the older build's guard cutoff
  and the completed new build's aggregates. Quality on the older library is
  unavailable for that full recording.
- [AMI and ICSI full-meeting runs](public-meeting-ab-receipt.json) record
  the two optimized links with Whisper tiny and threshold 0.75. The native
  scorer used each frozen full-duration UEM, with collars of 0 and 0.25 seconds.

| Fixture | ONNX 1.24.2 cutoff (physical peak) | ONNX 1.28.0 (physical peak, time) | Reference / found speakers | DER / confusion at 0.25 s |
| --- | ---: | ---: | ---: | ---: |
| AMI ES2003a, 19:00 | 3.25 GB | 1.14 GB, 20.02 s | 4 / 5 | 10.32% / 2.62% |
| ICSI Bmr013, 48:27 | 3.27 GB | 2.00 GB, 72.91 s | 7 / 7 | 19.21% / 9.02% |

The older runtime hit the 3 GiB guard in both tests. A full before/after
quality comparison on these two recordings still needs a suitable runner.
The ICSI score includes substantial missed speech during overlap. The seven
labels alone do not establish that turns went to the correct speaker.
Both results use public references and are separate from the human-reviewed holdout.
The M5 Linux builder independently checked the receipt's audio manifest hashes,
scoring collars, memory guard status and error-rate arithmetic.
