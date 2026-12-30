/**
 * Parses a plain-text recording transcript into speaker turns for display in
 * the Record tab so multi-speaker output (e.g. "System audio 1: …",
 * "Microphone 2: …", "Me: …", "Others: …") can be colour-coded and spaced for
 * readability while keeping ordinary unlabelled text untouched.
 */

export interface TranscriptLine {
  speaker: string | null;
  colorIndex: number | null;
  text: string;
}

const SPEAKER_COLOR_COUNT = 6;
// Only match speaker prefixes actually produced by the recording pipeline
// (Microphone / System audio / Me / Others / Speaker, with optional 1-based index)
// so ordinary prose like "Note: …" or "Okay: …" is never mislabelled as a speaker.
const SPEAKER_LINE_RE = /^((?:Microphone|System audio|Me|Others|Speaker)(?: \d+)?):\s+(.*)$/;

export function parseTranscriptLines(raw: string): TranscriptLine[] {
  const lines = raw.split(/\r?\n/);
  const hasSpeakerLabels = lines.some((line) => SPEAKER_LINE_RE.test(line));
  if (!hasSpeakerLabels) {
    return raw.trim().length > 0 ? [{ speaker: null, colorIndex: null, text: raw }] : [];
  }

  const speakerColors = new Map<string, number>();
  const result: TranscriptLine[] = [];

  for (const line of lines) {
    if (line.trim().length === 0) continue;
    const match = SPEAKER_LINE_RE.exec(line);
    if (match) {
      const speaker = match[1].trim();
      const text = match[2];
      let colorIndex = speakerColors.get(speaker);
      if (colorIndex === undefined) {
        colorIndex = speakerColors.size % SPEAKER_COLOR_COUNT;
        speakerColors.set(speaker, colorIndex);
      }
      result.push({ speaker, colorIndex, text });
    } else if (result.length > 0 && result[result.length - 1].speaker !== null) {
      // Continuation line of a multi-line speaker turn.
      result[result.length - 1].text += `\n${line}`;
    } else {
      result.push({ speaker: null, colorIndex: null, text: line });
    }
  }

  return result;
}

/**
 * Estimates remaining time from overall completion percent and elapsed seconds.
 * Returns null until enough progress has accumulated to give a stable estimate.
 */
export function formatRemainingEstimate(percent: number | null, elapsedSeconds: number): string | null {
  if (percent === null || !Number.isFinite(percent) || percent < 5 || percent >= 100) return null;
  if (!Number.isFinite(elapsedSeconds) || elapsedSeconds < 2) return null;
  const remaining = Math.max(1, Math.round((elapsedSeconds * (100 - percent)) / percent));
  if (remaining < 60) return `~${remaining}s left`;
  const minutes = Math.floor(remaining / 60);
  const seconds = remaining % 60;
  return `~${minutes}m ${seconds.toString().padStart(2, "0")}s left`;
}
