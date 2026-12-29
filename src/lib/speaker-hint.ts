import type { SpeakerCountHint } from "./meeting-reprocessing-types";

export interface ParsedSpeakerHint {
  hint: SpeakerCountHint | null;
  error: string | null;
}

const POSITIVE_INT = /^[1-9]\d*$/;
const RANGE_PATTERN = /^(\d+)\s*[-–]\s*(\d+)$/;

/**
 * Parse a compact user-entered speaker-count hint:
 * - blank -> `null` (automatic)
 * - `"3"` -> `{ exact: 3 }`
 * - `"2-4"` or `"2–4"` -> `{ min: 2, max: 4 }`
 */
export function parseSpeakerCountInput(raw: string): ParsedSpeakerHint {
  const trimmed = raw.trim();
  if (!trimmed) return { hint: null, error: null };

  if (POSITIVE_INT.test(trimmed)) {
    const exact = Number.parseInt(trimmed, 10);
    if (!Number.isSafeInteger(exact) || exact < 1) {
      return { hint: null, error: "Enter a whole number of at least 1, or a range like 2-4." };
    }
    return { hint: { exact }, error: null };
  }

  const rangeMatch = RANGE_PATTERN.exec(trimmed);
  if (rangeMatch) {
    const min = Number.parseInt(rangeMatch[1], 10);
    const max = Number.parseInt(rangeMatch[2], 10);
    if (min < 1 || max < 1) {
      return { hint: null, error: "Speaker counts must be at least 1." };
    }
    if (min > max) {
      return { hint: null, error: `Minimum speakers (${min}) cannot exceed maximum (${max}).` };
    }
    return { hint: min === max ? { exact: min } : { min, max }, error: null };
  }

  return { hint: null, error: "Enter a whole number (e.g. 2) or range (e.g. 2-4), or leave blank for auto." };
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
