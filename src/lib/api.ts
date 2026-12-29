import { invoke } from "@tauri-apps/api/core";
import type { RecordingQuality, RecordSource } from "./record-types";
import type { UpdateRecoveryPayload } from "./update-recovery";
import type { PreflightReport } from "./acceptance";
import type { SpeakerCountHint } from "./meeting-reprocessing-types";
import type {
  CorrectionFile,
  MeetingAudioAttachment,
  MeetingExportFormat,
  MeetingReview,
  MeetingReviewState,
  MeetingTranscript,
} from "./meeting-types";

export type Language = "en" | "sv" | "no" | "fi" | "da" | "auto";
export type HotkeyMode = "push" | "toggle";

export interface HotkeyProfile {
  id: string;
  name: string;
  shortcut: string;
  language: Language;
  push_to_talk_shortcut?: string | null;
  toggle_shortcut?: string | null;
}

export interface WhisperModel {
  id: string;
  display_name: string;
  description: string;
  size_mb: number;
  downloaded: boolean;
  active: boolean;
}

export type EnginePrewarm = "off" | "on_app_start" | "on_key_down";

export interface Settings {
  language: Language;
  whisper_model: string;
  file_transcription_model: string;
  pianissimo_dictation: boolean;
  hotkey_mode: HotkeyMode;
  show_overlay: boolean;
  auto_paste: boolean;
  auto_select_model: boolean;
  hotkey: string;
  hotkey_profiles: HotkeyProfile[];
  profile_models: Record<string, string>;
  initial_prompt: string;
  profile_glossaries: Record<string, string>;
  beam_size: number;
  temperature_fallback: boolean;
  vad_enabled: boolean;
  /** Opt-in: steer Pianissimo decoding with the active profile's personal dictionary (SAGA-298). */
  pianissimo_glossary_boost: boolean;
  /** Keep each dictation's audio and text on this computer for later personal fine-tuning (SAGA-616). */
  voice_samples_enabled: boolean;
  /** Cap of the voice-sample folder in megabytes (0 saves nothing). */
  voice_samples_max_mb: number;
  engine_prewarm: EnginePrewarm;
  engine_idle_unload_minutes: number;
  has_completed_onboarding: boolean;
  /** The tier new recordings are made in (SAGA-564). */
  recording_quality: RecordingQuality;
  recording_source: RecordSource;
  /** Empty = the default folder. */
  recording_directory: string;
  /** Microphone for live dictation by name (see `sagascript devices`); empty = system default. */
  input_device: string;
  /** 1-based input channels; `[n, n]` records channel n as mono. */
  recording_channel_pair: [number, number];
  /** First use: the user has confirmed the recordings folder. */
  recording_folder_confirmed: boolean;
  /** First use: the user has read the consent reminder. */
  recording_consent_acknowledged: boolean;
}

export interface BuildInfo {
  version: string;
  git_hash: string;
  build_date: string;
  /** `release`, or `debug` for an unoptimized build. */
  build_profile: string;
}

export interface LoadedModelInfo {
  effective_model: string;
  effective_model_id: string;
  loaded_model: string | null;
  is_loaded: boolean;
  is_downloaded: boolean;
}

export type AppState = "idle" | "recording" | "transcribing" | "error";

export interface HotkeyStatus {
  ok: boolean;
  error: string | null;
  shortcut: string;
  shortcuts: string[];
  /** Health of the settings hot-reload watcher (ADR 0005); not part of `ok`. */
  settings_watcher: SettingsWatcherStatus;
}

export interface SettingsWatcherStatus {
  running: boolean;
  recovered_panics: number;
}

export interface TrainingTranscript {
  raw_text: string;
  effective_text: string;
}

export interface GlossarySuggestion {
  observed: string;
  canonical: string;
  kind: "alias" | "hint_only";
  context: string;
}

export type MeetingJobStatus = "running" | "cancelling" | "completed" | "cancelled" | "failed";

export interface MeetingJobSnapshot {
  id: string;
  status: MeetingJobStatus;
  phase: string;
  /** Native monotonic durations; optional for older desktop transports. */
  elapsed_ms?: number;
  phase_elapsed_ms?: number;
  error: string | null;
  transcript: MeetingTranscript | null;
  reprocessing?: import("./meeting-reprocessing-types").ReprocessingResult | null;
}

/** Built by `pianissimo_backend::load_state_payload` (command and `engine-load-state` event). */
export interface EngineLoadState {
  state: "unknown" | "loading" | "ready" | "failed";
  /** `warm`: a background pre-load; its failure is not a dictation error. */
  source?: "warm" | "request";
  loadMs?: number;
  message?: string;
}

export async function getEngineLoadState(): Promise<EngineLoadState> {
  return invoke("get_engine_load_state");
}

export async function getState(): Promise<AppState> {
  return invoke("get_state");
}

export async function getLastError(): Promise<string | null> {
  return invoke("get_last_error");
}

export async function getLastTranscription(): Promise<string | null> {
  return invoke("get_last_transcription");
}

export async function getSettings(): Promise<Settings> {
  return invoke("get_settings");
}

/** Resolves with notices about profile models reset to Auto by the change. */
export async function setLanguage(language: Language): Promise<string[]> {
  return invoke("set_language", { language });
}

export async function setFileTranscriptionModel(modelId: string): Promise<void> {
  return invoke("set_file_transcription_model", { modelId });
}

/**
 * Models the app offers for `language` (Swedish: Pianissimo + KB-Whisper Large,
 * or Medium + Large where Pianissimo is unsupported). `include` keeps an
 * already-selected model that the app no longer offers listed.
 */
export async function getFileModelOptions(language: Language, include?: string): Promise<WhisperModel[]> {
  return invoke("get_file_model_options", { language, include: include ?? null });
}

/** `model` is a Pianissimo model id; the backend downloads the Swedish one without it. */
export async function downloadPianissimoModel(model?: string): Promise<void> {
  return invoke("download_pianissimo_model", model ? { model } : {});
}

/** Resolves with notices about profile models reset to Auto by a language change. */
export async function setHotkeyProfiles(profiles: HotkeyProfile[]): Promise<string[]> {
  return invoke("set_hotkey_profiles", { profiles });
}

export async function setProfileModel(profileId: string, modelId: string): Promise<void> {
  return invoke("set_profile_model", { profileId, modelId });
}

export async function getProfileModelInfo(profileId: string): Promise<WhisperModel> {
  return invoke("get_profile_model_info", { profileId });
}

export async function getActiveHotkeyProfile(): Promise<HotkeyProfile | null> {
  return invoke("get_active_hotkey_profile");
}

/** Whether the hotkey is actually registered right now (not just the saved
 * setting) — reads the backend's process-wide registration-health flag. */
export async function hotkeyStatus(): Promise<HotkeyStatus> {
  return invoke("hotkey_status");
}

/** Retry the shortcuts persisted by either the GUI or CLI. */
export async function retryHotkeyRegistration(): Promise<void> {
  return invoke("retry_hotkey_registration");
}

export async function setAutoPaste(enabled: boolean): Promise<void> {
  return invoke("set_auto_paste", { enabled });
}

export async function setProfileGlossary(profileId: string, source: string, expectedSource?: string): Promise<void> {
  return invoke("set_profile_glossary", { profileId, source, expectedSource });
}

export async function setShowOverlay(enabled: boolean): Promise<void> {
  return invoke("set_show_overlay", { enabled });
}

export async function setBeamSize(beamSize: number): Promise<void> {
  return invoke("set_beam_size", { beamSize });
}

export async function setTemperatureFallback(enabled: boolean): Promise<void> {
  return invoke("set_temperature_fallback", { enabled });
}

export async function setPianissimoGlossaryBoost(enabled: boolean): Promise<void> {
  return invoke("set_pianissimo_glossary_boost", { enabled });
}

/** Names of the microphones the system offers, the system default first. */
export async function listInputDevices(): Promise<string[]> {
  return invoke("list_input_devices");
}

export async function setInputDevice(name: string): Promise<void> {
  return invoke("set_input_device", { name });
}

export async function setEnginePrewarm(mode: EnginePrewarm): Promise<void> {
  return invoke("set_engine_prewarm", { mode });
}

export async function setEngineIdleUnloadMinutes(minutes: number): Promise<void> {
  return invoke("set_engine_idle_unload_minutes", { minutes });
}

export async function setVoiceSamplesEnabled(enabled: boolean): Promise<void> {
  return invoke("set_voice_samples_enabled", { enabled });
}

export async function setVoiceSamplesMaxMb(megabytes: number): Promise<void> {
  return invoke("set_voice_samples_max_mb", { megabytes });
}

/** Totals of the voice samples saved on this computer (SAGA-616). */
export interface VoiceSamplesStatus {
  count: number;
  corrected: number;
  total_seconds: number;
  total_bytes: number;
  folder: string;
}

export async function getVoiceSamplesStatus(): Promise<VoiceSamplesStatus> {
  return invoke("get_voice_samples_status");
}

export async function revealVoiceSamples(): Promise<void> {
  return invoke("reveal_voice_samples");
}

export async function deleteVoiceSamples(): Promise<void> {
  return invoke("delete_voice_samples");
}

export interface EngineStatus {
  installed: boolean;
  supported: boolean;
  host_path: string | null;
  host_version: string | null;
  host_git_sha: string | null;
  warm: boolean;
}

export async function getEngineStatus(): Promise<EngineStatus> {
  return invoke("engine_status");
}

export async function setVadEnabled(enabled: boolean): Promise<void> {
  return invoke("set_vad_enabled", { enabled });
}

export async function getEffectiveModelInfo(language: Language): Promise<WhisperModel> {
  return invoke("get_effective_model_info", { language });
}

/** The model an Auto file-transcription preference resolves to right now. */
export async function getAutoFileModelInfo(language: Language): Promise<WhisperModel> {
  return invoke("get_auto_file_model_info", { language });
}

export async function downloadModel(whisperModel: string): Promise<void> {
  return invoke("download_model", { whisperModel });
}

export async function getBuildInfo(): Promise<BuildInfo> {
  return invoke("get_build_info");
}

export async function acceptancePreflight(expectRevision: string): Promise<PreflightReport> {
  return invoke("acceptance_preflight", { expectRevision });
}

export async function transcribeFile(
  filePath: string,
  options?: { prompt?: string; diarize?: boolean; profileId?: string; runId?: string; language?: Language },
): Promise<string> {
  return invoke("transcribe_file", {
    filePath,
    prompt: options?.prompt ?? null,
    diarize: options?.diarize ?? false,
    profileId: options?.profileId ?? null,
    runId: options?.runId ?? null,
    // File imports have explicit Copy/Save actions. A queued completion must
    // not paste into another file's review draft or another application.
    autoPaste: false,
    ...(options?.language != null ? { language: options.language } : {}),
  });
}

export async function cancelFileTranscription(runId: string): Promise<boolean> {
  return invoke("cancel_file_transcription", { runId });
}

export async function saveTranscriptionText(text: string, fileName: string, directory: string | null): Promise<boolean> {
  return invoke("save_transcription_text", { text, fileName, directory });
}

export async function copyTranscriptionText(text: string): Promise<void> {
  return invoke("copy_transcription_text", { text });
}

export async function setUpdateResultPending(resultId: string, pending: boolean): Promise<void> {
  return invoke("set_update_result_pending", { resultId, pending });
}

export async function getUpdateResultPending(resultId: string): Promise<boolean> {
  return invoke("get_update_result_pending", { resultId });
}

export async function acknowledgeUpdateResult(expectedText: string): Promise<boolean> {
  return invoke("acknowledge_update_result", { expectedText });
}

export async function saveUpdateRecovery(payload: UpdateRecoveryPayload): Promise<void> {
  return invoke("save_update_recovery", { payload });
}

export async function loadUpdateRecovery(): Promise<UpdateRecoveryPayload | null> {
  return invoke("load_update_recovery");
}

export async function clearUpdateRecovery(): Promise<void> {
  return invoke("clear_update_recovery");
}

export async function completeUpdatePreparation(nonce: string, error: string | null): Promise<void> {
  return invoke("complete_update_preparation", { nonce, error });
}

export async function beginMeetingFile(
  filePath: string,
  prompt: string | null,
  profileId: string | null,
  speakerHint?: SpeakerCountHint | null,
): Promise<string> {
  return invoke("begin_meeting_file", speakerHint ? { filePath, prompt, profileId, speakerHint } : { filePath, prompt, profileId });
}

export async function getMeetingJob(jobId: string): Promise<MeetingJobSnapshot> {
  return invoke("get_meeting_job", { jobId });
}

export async function cancelMeetingJob(jobId: string): Promise<boolean> {
  return invoke("cancel_meeting_job", { jobId });
}

export async function createMeetingReview(transcript: MeetingTranscript): Promise<MeetingReviewState> {
  return invoke("create_meeting_review", { transcript });
}

export async function applyMeetingCorrections(review: MeetingReview, corrections: CorrectionFile): Promise<MeetingReviewState> {
  return invoke("apply_meeting_corrections", { review, corrections });
}

export async function undoMeetingReview(review: MeetingReview, expectedRevision: string): Promise<MeetingReviewState> {
  return invoke("undo_meeting_review", { review, expectedRevision });
}

export async function resetMeetingReview(review: MeetingReview, expectedRevision: string): Promise<MeetingReviewState> {
  return invoke("reset_meeting_review", { review, expectedRevision });
}

export async function openMeetingReview(): Promise<MeetingReviewState | null> {
  return invoke("open_meeting_review");
}

export async function saveMeetingReview(review: MeetingReview, format: MeetingExportFormat): Promise<boolean> {
  return invoke("save_meeting_review", { review, format });
}

export async function attachMeetingAudio(sourceSha256: string): Promise<MeetingAudioAttachment | null> {
  return invoke("attach_meeting_audio", { sourceSha256 });
}

export async function detachMeetingAudio(token: string): Promise<void> {
  return invoke("detach_meeting_audio", { token });
}

export async function getSupportedFormats(): Promise<string[]> {
  return invoke("get_supported_formats");
}

export async function startRecording(): Promise<void> {
  return invoke("start_recording");
}

export async function stopAndTranscribe(): Promise<string> {
  return invoke("stop_and_transcribe");
}

// -- Permission / platform queries (for onboarding) --

export async function checkAccessibilityPermission(): Promise<boolean> {
  return invoke("check_accessibility_permission");
}

export async function requestAccessibilityPermission(): Promise<void> {
  return invoke("request_accessibility_permission");
}

export async function openAccessibilitySettings(): Promise<void> {
  return invoke("open_accessibility_settings");
}

export async function microphoneStatus(): Promise<string> {
  return invoke("microphone_status");
}

export async function requestMicrophoneAccess(): Promise<string> {
  return invoke("request_microphone_access");
}

export async function openMicrophoneSettings(): Promise<void> {
  return invoke("open_microphone_settings");
}

export async function getPlatform(): Promise<string> {
  return invoke("get_platform");
}

export async function setOnboardingCompleted(): Promise<void> {
  return invoke("set_onboarding_completed");
}
