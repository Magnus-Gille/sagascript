import { mockConvertFileSrc } from "@tauri-apps/api/mocks";
import { describe, expect, test } from "vitest";
import { RECORDING_AUDIO_SCHEME, RECORDING_PLAYBACK_FALLBACK, recordingAudioUrl } from "./record-playback";

describe("record-playback", () => {
  test("built-in playback is enabled by default using the recording-audio scheme", () => {
    expect(RECORDING_PLAYBACK_FALLBACK).toBe(false);
    expect(RECORDING_AUDIO_SCHEME).toBe("recording-audio");
  });

  test("encodes folder names without exposing filesystem paths on macOS and Windows", () => {
    mockConvertFileSrc("macos");
    const macUrl = recordingAudioUrl("2026-12-29 Möte [0d2c1f]");
    expect(macUrl).toContain("recording-audio");
    expect(macUrl).toContain("M%C3%B6te");
    expect(macUrl).not.toContain("/Users/");

    mockConvertFileSrc("windows");
    const winUrl = recordingAudioUrl("2026-12-29 Möte [0d2c1f]");
    expect(winUrl).toContain("recording-audio.localhost");
    expect(winUrl).toContain("M%C3%B6te");
  });
});
