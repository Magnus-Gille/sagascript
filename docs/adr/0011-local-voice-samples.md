# 0011. Voice samples: opt-in, local only, user-deletable

- Status: Accepted (requested by the owner 2026-12-12)
- Date: 2026-12-12
- Related: SAGA-616, [ADR 0001](0001-cli-first.md), [ADR 0002](0002-privacy-first.md)

## Context

The owner wants to adapt Pianissimo to their own voice later (a LoRA fine-tune needs roughly 30
minutes to a few hours of their audio with correct text). The audio and text of ordinary dictation
are the natural source, but [ADR 0002](0002-privacy-first.md) says transcripts reach disk only on
explicit request, and "audio and transcripts stay on your Mac". Saving every dictation by default would
break that promise; saving it never would make the training impossible.

## Decision

1. Saving is **off by default**. `voice_samples_enabled` (CLI: `config set voice_samples_enabled true`,
   Settings > Advanced > "Save voice samples") is the explicit request ADR 0002 asks for.
2. Samples are **local only**. No code path uploads, syncs or exports them on its own. `voice-samples
   export` copies to a folder the user names; the training run that reads them is a separate, local step.
3. Storage: `<app data>/Sagascript/VoiceSamples/` (override: `SAGASCRIPT_VOICE_SAMPLES_DIR`), per sample one
   `<id>.wav` (16 kHz mono) and one `<id>.json` (language code, model, duration, `raw_text`, `text`,
   optional `corrected_text`). The WAV is published first and the JSON last, so the JSON is the commit
   marker and an interrupted save leaves nothing a reader trusts. Ids have one generated shape (UTC time + 6 hex digits) and only such files are ever deleted, so an
   unrelated file in the folder is never touched. Unix permissions are `0700`/`0600`.
   One file per operation means the app and the CLI need no lock.
4. Ordinary dictation is saved, from the app and from `sagascript record` (not the Teach tab, which
   reads terms aloud), only after a
   successful non-empty result, and only clips of 1 to 30 seconds. The app saves on its own short-lived
   thread, off the latency path (the CLI saves before it exits); a failure logs a code, never text, audio or a path.
5. The folder is capped by `voice_samples_max_mb` (default 2048). When over the cap, orphan WAVs go
   first, then the oldest samples without a correction, then the oldest corrected ones.
6. Turning the setting off **stops saving and keeps what exists**. Deletion is explicit: `voice-samples
   delete <id>`, `delete --all --yes`, or "Delete all voice samples" in Settings (two presses).
7. The right text of a sample is set with `voice-samples correct <id> <text>`; training prefers
   `corrected_text` over `text`. A GUI list/correct view is a follow-up.

## Consequences

- The privacy promise gains one opt-in exception, stated in the README. Time Machine and iCloud may
  back up the folder like any other file in the app data directory; the folder is not excluded.
- Sagascript does not detect secure input (password fields), so a dictated password would be saved
  while the setting is on. The setting is off by default and the user can delete any sample.
- Disk use is bounded by the cap; 2 GB is roughly 17 hours of 16-bit 16 kHz audio.
