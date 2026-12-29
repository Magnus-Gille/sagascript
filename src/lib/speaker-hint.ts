import type { SpeakerCountHint } from "./meeting-reprocessing-types";

export interface ParsedSpeakerHint {
  hint: SpeakerCountHint | null;
  error: string | null;
}

/** Matches update-recovery payload bounds (`src/lib/update-recovery.ts`). */
export const MAX_SPEAKER_COUNT = 1000;

const POSITIVE_INT = /^[1-9]\d*$/;
const MIN_ONLY = /^(?:>=|≥)\s*(\d+)$|^(\d+)\s*\+$/;
const MAX_ONLY = /^(?:<=|≤|[-–])\s*(\d+)$/;
const RANGE_PATTERN = /^(\d+)\s*[-–]\s*(\d+)$/;

function parseBoundedCount(raw: string): { value: number | null; error: string | null } {
  const n = Number.parseInt(raw, 10);
  if (!Number.isSafeInteger(n) || n < 1) {
    return { value: null, error: "Speaker counts must be at least 1." };
  }
  if (n > MAX_SPEAKER_COUNT) {
    return { value: null, error: `Speaker count cannot exceed ${MAX_SPEAKER_COUNT}.` };
  }
  return { value: n, error: null };
}

/**
 * Parse a compact user-entered speaker-count hint with full CLI parity:
 * - blank -> `null` (automatic)
 * - `"3"` -> `{ exact: 3 }` (plus `force: true` when requested)
 * - `"2-4"` or `"2–4"` -> `{ min: 2, max: 4 }`
 * - `"2+"` or `">=2"` -> `{ min: 2 }`
 * - `"-4"` or `"<=4"` -> `{ max: 4 }`
 */
export function parseSpeakerCountInput(raw: string, forceExact = false): ParsedSpeakerHint {
  const trimmed = raw.trim();
  if (!trimmed) return { hint: null, error: null };

  if (POSITIVE_INT.test(trimmed)) {
    const parsed = parseBoundedCount(trimmed);
    if (parsed.error || parsed.value === null) return { hint: null, error: parsed.error };
    return {
      hint: forceExact ? { exact: parsed.value, force: true } : { exact: parsed.value },
      error: null,
    };
  }

  const minMatch = MIN_ONLY.exec(trimmed);
  if (minMatch) {
    const parsed = parseBoundedCount(minMatch[1] ?? minMatch[2]);
    if (parsed.error || parsed.value === null) return { hint: null, error: parsed.error };
    return { hint: { min: parsed.value }, error: null };
  }

  const maxMatch = MAX_ONLY.exec(trimmed);
  if (maxMatch) {
    const parsed = parseBoundedCount(maxMatch[1]);
    if (parsed.error || parsed.value === null) return { hint: null, error: parsed.error };
    return { hint: { max: parsed.value }, error: null };
  }

  const rangeMatch = RANGE_PATTERN.exec(trimmed);
  if (rangeMatch) {
    const min = parseBoundedCount(rangeMatch[1]);
    if (min.error || min.value === null) return { hint: null, error: min.error };
    const max = parseBoundedCount(rangeMatch[2]);
    if (max.error || max.value === null) return { hint: null, error: max.error };
    if (min.value > max.value) {
      return { hint: null, error: `Minimum speakers (${min.value}) cannot exceed maximum (${max.value}).` };
    }
    if (min.value === max.value) {
      return {
        hint: forceExact ? { exact: min.value, force: true } : { exact: min.value },
        error: null,
      };
    }
    return { hint: { min: min.value, max: max.value }, error: null };
  }

  return {
    hint: null,
    error: "Enter a number (e.g. 2), range (2-4), minimum (2+), or maximum (-4), or leave blank for auto.",
  };
}

/** Human-readable summary of a speaker-count hint. */
export function formatSpeakerHint(hint: SpeakerCountHint | null | undefined): string {
  if (!hint) return "Auto";
  if (hint.exact != null) {
    const base = hint.exact === 1 ? "1 speaker" : `${hint.exact} speakers`;
    return hint.force ? `${base} (forced)` : base;
  }
  if (hint.min != null && hint.max != null) {
    return `${hint.min}–${hint.max} speakers`;
  }
  if (hint.min != null) return `≥${hint.min} speakers`;
  if (hint.max != null) return `≤${hint.max} speakers`;
  return "Auto";
}

export function speakerHintsEqual(a: SpeakerCountHint | null | undefined, b: SpeakerCountHint | null | undefined): boolean {
  const norm = (h: SpeakerCountHint | null | undefined) =>
    !h || (h.exact == null && h.min == null && h.max == null)
      ? null
      : { exact: h.exact ?? null, min: h.min ?? null, max: h.max ?? null, force: Boolean(h.force) };
  const na = norm(a);
  const nb = norm(b);
  if (na === null && nb === null) return true;
  if (na === null || nb === null) return false;
  return na.exact === nb.exact && na.min === nb.min && na.max === nb.max && na.force === nb.force;
}
