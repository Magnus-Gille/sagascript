import { describe, expect, test } from "vitest";
import { formatSpeakerHint, parseSpeakerCountInput, speakerHintsEqual } from "./speaker-hint";

describe("parseSpeakerCountInput", () => {
  test("blank means automatic (no hint)", () => {
    expect(parseSpeakerCountInput("")).toEqual({ hint: null, error: null });
    expect(parseSpeakerCountInput("   ")).toEqual({ hint: null, error: null });
  });

  test("positive integer produces exact hint", () => {
    expect(parseSpeakerCountInput("3")).toEqual({ hint: { exact: 3 }, error: null });
    expect(parseSpeakerCountInput(" 1 ")).toEqual({ hint: { exact: 1 }, error: null });
  });

  test("range produces min/max hint and collapses equal bounds to exact", () => {
    expect(parseSpeakerCountInput("2-4")).toEqual({ hint: { min: 2, max: 4 }, error: null });
    expect(parseSpeakerCountInput("2 – 5")).toEqual({ hint: { min: 2, max: 5 }, error: null });
    expect(parseSpeakerCountInput("3-3")).toEqual({ hint: { exact: 3 }, error: null });
  });

  test("rejects zero, inverted range, decimals, and text", () => {
    expect(parseSpeakerCountInput("0").error).toBeTruthy();
    expect(parseSpeakerCountInput("0-3").error).toBeTruthy();
    expect(parseSpeakerCountInput("4-2").error).toMatch(/cannot exceed/i);
    expect(parseSpeakerCountInput("2.5").error).toBeTruthy();
    expect(parseSpeakerCountInput("two").error).toBeTruthy();
  });
});

describe("formatSpeakerHint and speakerHintsEqual", () => {
  test("formats auto, exact, forced, and ranges", () => {
    expect(formatSpeakerHint(null)).toBe("Auto");
    expect(formatSpeakerHint({ exact: 1 })).toBe("1 speaker");
    expect(formatSpeakerHint({ exact: 3 })).toBe("3 speakers");
    expect(formatSpeakerHint({ exact: 2, force: true })).toBe("2 speakers (forced)");
    expect(formatSpeakerHint({ min: 2, max: 4 })).toBe("2–4 speakers");
    expect(formatSpeakerHint({ min: 2 })).toBe("≥2 speakers");
    expect(formatSpeakerHint({ max: 4 })).toBe("≤4 speakers");
  });

  test("compares normalized hints", () => {
    expect(speakerHintsEqual(null, undefined)).toBe(true);
    expect(speakerHintsEqual(null, {})).toBe(true);
    expect(speakerHintsEqual({ exact: 3 }, { exact: 3, force: false })).toBe(true);
    expect(speakerHintsEqual({ exact: 3 }, { exact: 4 })).toBe(false);
    expect(speakerHintsEqual({ min: 2, max: 4 }, { min: 2, max: 4 })).toBe(true);
  });
});
