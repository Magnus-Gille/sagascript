// Playback of a finished recording's primary track (SAGA-564, SAGA-599).
import { convertFileSrc } from "@tauri-apps/api/core";

/**
 * Playback seam. When `false`, Record.svelte renders an `<audio>` element
 * backed by the backend's range-capable `recording-audio:` protocol.
 * Signed-app hardware verification on macOS WKWebView and Windows WebView2 is
 * tracked in docs/recorder-hardware-checklist.md.
 */
export const RECORDING_PLAYBACK_FALLBACK = false;

/** The custom URI scheme served by `src-tauri/src/recording_media.rs`. */
export const RECORDING_AUDIO_SCHEME = "recording-audio";

/**
 * The `<audio src>` for a recording's primary track (`mic` when present,
 * otherwise the first track): the folder name, resolved by the backend under
 * the configured recordings folder (never a filesystem path).
 */
export function recordingAudioUrl(folderName: string): string {
  return convertFileSrc(folderName, RECORDING_AUDIO_SCHEME);
}
