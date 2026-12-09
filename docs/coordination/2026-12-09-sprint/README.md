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
| [SAGA-289](https://tickets.gille.ai/gille/browse/SAGA-289/) | Native macOS process taps and Windows loopback, separate local/system timelines, speaker attribution and stereo drift correction. Synthetic test distinguishes one local and two remote speakers. | Four signed 30-minute staged tests, one GUI and one CLI on each OS, including permissions, gaps, device changes, and stereo drift. D3 documents Apple Silicon and macOS 14.4+ for capture, with microphone fallback on earlier macOS. |
| [SAGA-167](https://tickets.gille.ai/gille/browse/SAGA-167/) | Recording-to-review workflow with source-aware speaker edits/export. AMI ES2003a and ICSI Bmr013 fixtures, annotations and checksums are frozen in [the public suite](../../benchmarks/data/meeting-evaluation/). | Native signed Voice Memos import and full live workflow acceptance. Run the fixed public many-speaker fixtures with the native acoustic scorer. |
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
