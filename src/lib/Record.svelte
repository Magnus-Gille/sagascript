<script lang="ts">
  import { onMount, tick, untrack } from "svelte";
  import { open } from "@tauri-apps/plugin-dialog";
  import { loadPlatform } from "./platform";
  import { cancelFileTranscription } from "./api";
  import type { PlainTranscriptionPhase } from "./events";
  import { subscribeTauriEvent, type Subscription } from "./tauri-events.svelte";
  import type { MeetingReviewState } from "./meeting-types";
  import RecordedMeetingReview from "./RecordedMeetingReview.svelte";
  import { useRecorderEvent } from "./record-events";
  import {
    acknowledgeRecordingConsent,
    confirmRecordingFolder,
    deleteRecording,
    getRecordingFolderInfo,
    getRecordingSession,
    getSystemAudioUnavailable,
    listRecordings,
    readRecorderSettings,
    recoverRecordings,
    revealRecording,
    setRecordingDirectory,
    setRecordingQuality,
    setRecordingSource,
    startRecordingSession,
    stopRecordingSession,
    transcribeRecording,
    transcribeRecordingMeeting,
  } from "./record-api";
  import RecordSourcePicker from "./RecordSourcePicker.svelte";
  import { RECORDING_PLAYBACK_FALLBACK, recordingAudioUrl } from "./record-playback";
  import { formatRemainingEstimate, parseTranscriptLines } from "./record-transcript";
  import {
    canStart,
    canStop,
    describeRecordingError,
    endedEarlyText,
    fileManagerName,
    firstUseStep,
    formatBytes,
    formatDuration,
    formatElapsed,
    formatLevelDb,
    formatSizePerHour,
    formatStartedAt,
    gapText,
    initialRecorderState,
    isSessionActive,
    levelToPercent,
    noteworthyRecoveries,
    recoveryHeading,
    reduceRecorder,
    sessionNotices,
    toRecorderError,
    trashName,
    warningText,
    type RecorderAction,
    type RecorderError,
  } from "./record-state";
  import type {
    RecordingFolderInfo,
    RecordingQuality,
    RecordSource,
    RecordingSessionInfo,
    RecordingSummary,
    RecoveryNote,
  } from "./record-types";

  interface Props {
    /** See RECORDING_PLAYBACK_FALLBACK; a prop so a test can exercise both. */
    playbackFallback?: boolean;
    updatePreparing?: boolean;
    visible?: boolean;
  }
  let { playbackFallback = RECORDING_PLAYBACK_FALLBACK, updatePreparing = false, visible = true }: Props = $props();

  const QUALITIES: { id: RecordingQuality; label: string }[] = [
    { id: "lossless", label: "Lossless" },
    { id: "compact", label: "Compact" },
  ];

  let recorder = $state(initialRecorderState);
  let quality = $state<RecordingQuality>("lossless");
  let source = $state<RecordSource>("mic");
  /** Why system audio is off here; null when on, undefined until checked (then it cannot be chosen). */
  let systemUnavailable = $state<string | null | undefined>(undefined);
  let sourceSave = 0;
  // Saves of the source still in flight: Start waits for them, so a recording
  // always sees the source the picker shows.
  let sourceSaving = $state(0);
  /** The saved source is known; until then the picker is off, so a choice cannot be overwritten by the late answer. */
  let sourceLoaded = $state(false);
  // Saves run one after another, and a failed one goes back to the source the
  // settings really hold (the last that was written), not to another pending choice.
  let sourceQueue: Promise<unknown> = Promise.resolve();
  let savedSource: RecordSource = "mic";
  /** Saved as `system` where nothing can be recorded from it: starting would fail, so it is blocked. */
  const sourceBlocked = $derived((source === "system" && systemUnavailable !== null) || sourceSaving > 0);
  let folder = $state<RecordingFolderInfo | null>(null);
  let recordings = $state<RecordingSummary[]>([]);
  let recovery = $state<RecoveryNote[]>([]);
  let platform = $state("unknown");
  /** A failure of something other than the recording itself (settings, list, reveal, trash, …). */
  let actionError = $state<RecorderError | null>(null);
  let statusMessage = $state("");
  /** The action running per recording folder. */
  let busy = $state<Record<string, string>>({});
  /** Transcribed text per recording folder; "" when the backend returned none. */
  let transcripts = $state<Record<string, string>>({});
  let transcribeLanguage = $state<"" | "auto">("");
  let separateRemoteSpeakers = $state(false);
  const transcribePhaseLabels: Record<PlainTranscriptionPhase, string> = {
    decoding: "Reading audio",
    resampling: "Reading audio",
    loading: "Loading speech model",
    preparing: "Separating speakers",
    encoding: "Preparing speech analysis",
    transcribing: "Transcribing speech",
    finalizing: "Finishing transcription",
  };
  const reviewPhaseLabels: Record<PlainTranscriptionPhase, string> = {
    decoding: "Reading audio",
    resampling: "Reading audio",
    loading: "Loading speech model",
    preparing: "Separating speakers",
    encoding: "Preparing speech analysis",
    transcribing: "Transcribing speech",
    finalizing: "Finishing meeting review",
  };
  type ActiveRun = {
    id: string;
    folderName: string;
    name: string;
    phase: PlainTranscriptionPhase | null;
    percent: number | null;
    startedAt: number;
    elapsedSeconds: number;
    submitted: boolean;
  };
  let transcribeRun = $state<ActiveRun | null>(null);
  let transcribeProgress: Subscription | undefined;
  let transcribeCancelling = $state(false);
  let reviewRun = $state<ActiveRun | null>(null);
  let reviewProgress: Subscription | undefined;
  let reviewCancelling = $state(false);
  let progressTimer: ReturnType<typeof setInterval> | undefined;
  let meetingReview = $state.raw<{ id: string; name: string; state: MeetingReviewState; launcher: HTMLButtonElement } | null>(null);
  let reviewPanel = $state<{ checkUpdatePreparation(): void }>();
  let playing = $state<string | null>(null);
  let playbackFailed = $state<Record<string, boolean>>({});

  const phase = $derived(recorder.phase);
  const active = $derived(isSessionActive(phase));
  const step = $derived(firstUseStep(recorder.firstUse));
  const session = $derived(recorder.session);
  const live = $derived(active ? session : null);
  const percent = $derived(live ? levelToPercent(live.level) : 0);
  const notices = $derived(live ? sessionNotices(live) : []);
  const finished = $derived(recorder.finished);
  const shownRecordings = $derived(
    recordings.filter((recording) => recording.folder_name !== (phase === "finished" ? finished?.summary.folder_name : null)),
  );
  const startError = $derived(recorder.error ? describeRecordingError(recorder.error, source) : null);
  const actionErrorText = $derived(actionError ? describeRecordingError(actionError) : null);
  const recoveryNotes = $derived(noteworthyRecoveries(recovery));
  const recoveryTitle = $derived(recoveryHeading(recovery));
  const needsRecovery = $derived(recordings.some((recording) => recording.needs_recovery));
  const reveal = $derived(`Reveal in ${fileManagerName(platform)}`);
  const trash = $derived(`Move to ${trashName(platform)}`);

  function dispatch(action: RecorderAction) {
    recorder = reduceRecorder(recorder, action);
  }

  function fail(error: unknown) {
    actionError = toRecorderError(error);
  }

  let disposed = false;
  let refreshInFlight: Promise<void> | null = null;
  let refreshQueued = false;
  let listVersion = 0;

  function canRefreshForFocus(): boolean {
    if (disposed || !visible || isSessionActive(recorder.phase)) return false;
    return !Object.values(busy).includes("trash");
  }

  function refreshRecordings(): Promise<void> {
    if (disposed) return Promise.resolve();
    if (refreshInFlight) {
      refreshQueued = true;
      return refreshInFlight;
    }
    const run = async () => {
      try {
        do {
          refreshQueued = false;
          const version = ++listVersion;
          try {
            const listed = await listRecordings();
            if (!disposed && version === listVersion) recordings = listed;
          } catch (error) {
            if (!disposed && version === listVersion) fail(error);
          }
        } while (refreshQueued && !disposed);
      } finally {
        refreshInFlight = null;
      }
    };
    refreshInFlight = run();
    return refreshInFlight;
  }

  function refreshRecordingsOnFocus(): void {
    if (!canRefreshForFocus() || refreshInFlight) return;
    void refreshRecordings();
  }

  let wasVisible: boolean | undefined;
  $effect(() => {
    const nowVisible = visible;
    if (nowVisible && wasVisible === false) untrack(() => refreshRecordingsOnFocus());
    wasVisible = nowVisible;
  });

  async function refreshFolder() {
    try {
      folder = await getRecordingFolderInfo();
    } catch (error) {
      fail(error);
    }
  }

  let revision = 0;
  const sessionEvents = useRecorderEvent("recording-session-changed", (info: RecordingSessionInfo) => {
    revision++;
    const wasActive = isSessionActive(recorder.phase);
    dispatch({ type: "session", info });
    // A session that ended (here or elsewhere) has a new folder to list.
    if (wasActive && (info.state === "done" || info.state === "idle")) void refreshRecordings();
  });
  const recoveredEvents = useRecorderEvent("recordings-recovered", (notes: RecoveryNote[]) => {
    recovery = notes;
    void refreshRecordings();
  });

  onMount(() => {
    disposed = false;
    const initial = async () => {
      await Promise.all([recoveredEvents.ready, sessionEvents.ready]).catch(() => undefined);
      if (disposed) return;
      const initialRevision = revision;
      loadPlatform().then(
        (name) => (platform = name),
        () => undefined,
      );
      await Promise.all([
        readRecorderSettings().then(
          (settings) => {
            quality = settings.recording_quality;
            source = settings.recording_source;
            savedSource = settings.recording_source;
            sourceLoaded = true;
            dispatch({
              type: "first-use-loaded",
              folderConfirmed: settings.recording_folder_confirmed,
              consentAcknowledged: settings.recording_consent_acknowledged,
            });
          },
          (error) => fail(error),
        ),
        getSystemAudioUnavailable().then(
          (reason) => (systemUnavailable = reason),
          () => (systemUnavailable = "this computer could not be checked"),
        ),
        refreshFolder(),
        refreshRecordings(),
        getRecordingSession().then(
          (info) => {
            // Only a running session matters at open; the last finished one is in the list.
            const running = info.state === "starting" || info.state === "recording" || info.state === "finalizing";
            if (!disposed && revision === initialRevision && running) dispatch({ type: "session", info });
          },
          (error) => fail(error),
        ),
        recoverRecordings().then(
          (notes) => {
            if (!disposed && notes.length > 0) recovery = notes;
          },
          (error) => fail(error),
        ),
      ]);
    };
    void initial();
    // The window is only hidden when closed, and a recording can change under it
    // (restored from the Recycle Bin, removed in Explorer): list again on focus
    // or when the document becomes visible again.
    const onFocus = () => refreshRecordingsOnFocus();
    const onVisibilityChange = () => {
      if (document.visibilityState === "visible") refreshRecordingsOnFocus();
    };
    window.addEventListener("focus", onFocus);
    document.addEventListener("visibilitychange", onVisibilityChange);
    return () => {
      disposed = true;
      transcribeProgress?.dispose();
      transcribeProgress = undefined;
      reviewProgress?.dispose();
      reviewProgress = undefined;
      if (progressTimer !== undefined) {
        clearInterval(progressTimer);
        progressTimer = undefined;
      }
      window.removeEventListener("focus", onFocus);
      document.removeEventListener("visibilitychange", onVisibilityChange);
    };
  });

  async function start() {
    if (!canStart(recorder) || sourceBlocked) return;
    actionError = null;
    statusMessage = "";
    transcripts = {};
    dispatch({ type: "start-requested" });
    try {
      dispatch({ type: "start-succeeded", info: await startRecordingSession(null) });
    } catch (error) {
      dispatch({ type: "start-failed", error: toRecorderError(error) });
    }
  }

  async function stop() {
    if (!canStop(recorder)) return;
    dispatch({ type: "stop-requested" });
    try {
      dispatch({ type: "stop-succeeded", finished: await stopRecordingSession() });
      await refreshRecordings();
    } catch (error) {
      dispatch({ type: "stop-failed", error: toRecorderError(error) });
    }
  }

  async function retry() {
    dispatch({ type: "dismiss" });
    await start();
  }

  async function chooseQuality(next: RecordingQuality) {
    if (active || next === quality) return;
    const previous = quality;
    quality = next;
    actionError = null;
    try {
      await setRecordingQuality(next);
    } catch (error) {
      quality = previous;
      fail(error);
    }
  }

  async function chooseSource(next: RecordSource) {
    if (active || !sourceLoaded || next === source) return;
    const save = ++sourceSave;
    source = next;
    actionError = null;
    sourceSaving += 1;
    const write = sourceQueue.catch(() => undefined).then(() => setRecordingSource(next));
    sourceQueue = write;
    try {
      await write;
      savedSource = next;
    } catch (error) {
      // A newer choice already replaced this one: its outcome decides.
      if (save === sourceSave) source = savedSource;
      fail(error);
    } finally {
      sourceSaving -= 1;
    }
  }

  async function confirmFolder() {
    actionError = null;
    try {
      await confirmRecordingFolder();
      dispatch({ type: "folder-confirmed" });
    } catch (error) {
      fail(error);
    }
  }

  async function acknowledgeConsent() {
    actionError = null;
    try {
      await acknowledgeRecordingConsent();
      dispatch({ type: "consent-acknowledged" });
    } catch (error) {
      fail(error);
    }
  }

  async function changeFolder() {
    if (active) return;
    actionError = null;
    try {
      const picked = await open({ directory: true, multiple: false, title: "Choose the recordings folder" });
      if (typeof picked !== "string") return;
      await setRecordingDirectory(picked);
      // Choosing the folder is the confirmation.
      await confirmRecordingFolder();
      dispatch({ type: "folder-confirmed" });
      await Promise.all([refreshFolder(), refreshRecordings()]);
    } catch (error) {
      fail(error);
    }
  }

  function nameOf(recording: RecordingSummary): string {
    return recording.title.trim() || recording.folder_name;
  }

  function metaOf(recording: RecordingSummary): string {
    const gaps = gapText(recording.gap_count, recording.gap_seconds);
    return [formatStartedAt(recording.started_at), formatDuration(recording.duration_seconds), formatBytes(recording.bytes), gaps]
      .filter(Boolean)
      .join(" · ");
  }

  async function run(recording: RecordingSummary, action: string, work: () => Promise<void>) {
    if (busy[recording.folder_name]) return;
    actionError = null;
    busy[recording.folder_name] = action;
    try {
      await work();
    } catch (error) {
      fail(error);
    } finally {
      delete busy[recording.folder_name];
    }
  }

  const revealIt = (recording: RecordingSummary) => run(recording, "reveal", () => revealRecording(recording.folder_name));

  function startProgressTimer() {
    if (progressTimer !== undefined) return;
    progressTimer = setInterval(() => {
      const now = Date.now();
      if (transcribeRun) transcribeRun.elapsedSeconds = Math.max(0, Math.floor((now - transcribeRun.startedAt) / 1000));
      if (reviewRun) reviewRun.elapsedSeconds = Math.max(0, Math.floor((now - reviewRun.startedAt) / 1000));
    }, 1000);
  }

  function stopProgressTimerIfIdle() {
    if (!transcribeRun && !reviewRun && progressTimer !== undefined) {
      clearInterval(progressTimer);
      progressTimer = undefined;
    }
  }

  const transcribeIt = (recording: RecordingSummary) => {
    if (transcribeRun || reviewRun) return;
    return run(recording, "transcribe", async () => {
      statusMessage = "";
      const id = crypto.randomUUID();
      const name = nameOf(recording);
      transcribeRun = {
        id,
        folderName: recording.folder_name,
        name,
        phase: null,
        percent: null,
        startedAt: Date.now(),
        elapsedSeconds: 0,
        submitted: false,
      };
      startProgressTimer();
      const progress = subscribeTauriEvent("plain-transcription-progress", (event) => {
        if (event.runId === id && transcribeRun?.id === id) {
          transcribeRun.phase = event.phase;
          transcribeRun.percent = typeof event.percent === "number" ? Math.max(0, Math.min(100, Math.round(event.percent))) : null;
        }
      });
      transcribeProgress = progress;
      try {
        await progress.ready.catch(() => undefined);
        if (transcribeProgress !== progress || transcribeRun?.id !== id || transcribeCancelling || updatePreparing) return;
        transcribeRun.submitted = true;
        const text = await transcribeRecording(
          recording.folder_name,
          transcribeLanguage === "auto" ? "auto" : undefined,
          id,
          separateRemoteSpeakers || undefined,
        );
        if (transcribeProgress !== progress) return;
        transcripts[recording.folder_name] = typeof text === "string" ? text : "";
        if (transcribeCancelling) statusMessage = "Transcription finished before cancellation took effect.";
      } catch (error) {
        if (toRecorderError(error).code !== "cancelled") throw error;
      } finally {
        progress.dispose();
        transcribeProgress = undefined;
        transcribeRun = null;
        transcribeCancelling = false;
        stopProgressTimerIfIdle();
      }
    });
  };

  async function cancelTranscribe() {
    if (!transcribeRun || transcribeCancelling) return;
    const { id, submitted } = transcribeRun;
    transcribeCancelling = true;
    if (!submitted) return;
    try {
      await cancelFileTranscription(id);
    } catch (error) {
      if (transcribeRun?.id === id) {
        transcribeCancelling = false;
        fail(error);
      }
    }
  }

  export function prepareUpdateRecovery(): void {
    if (reviewRun || (meetingReview && !reviewPanel)) {
      throw new Error("A recorded meeting review is still opening. Retry the update once it finishes.");
    }
    reviewPanel?.checkUpdatePreparation();
  }

  function reviewIt(recording: RecordingSummary, launcher: HTMLButtonElement) {
    if (updatePreparing || transcribeRun || reviewRun || meetingReview) return;
    return run(recording, "review", async () => {
      statusMessage = "";
      const id = crypto.randomUUID();
      const name = nameOf(recording);
      reviewRun = {
        id,
        folderName: recording.folder_name,
        name,
        phase: null,
        percent: null,
        startedAt: Date.now(),
        elapsedSeconds: 0,
        submitted: false,
      };
      startProgressTimer();
      const progress = subscribeTauriEvent("plain-transcription-progress", (event) => {
        if (event.runId === id && reviewRun?.id === id) {
          reviewRun.phase = event.phase;
          reviewRun.percent = typeof event.percent === "number" ? Math.max(0, Math.min(100, Math.round(event.percent))) : null;
        }
      });
      reviewProgress = progress;
      try {
        await progress.ready.catch(() => undefined);
        if (reviewProgress !== progress || reviewRun?.id !== id || reviewCancelling || updatePreparing) return;
        reviewRun.submitted = true;
        const state = await transcribeRecordingMeeting(recording.folder_name, id, separateRemoteSpeakers || undefined);
        if (reviewProgress !== progress) return;
        meetingReview = { id, name, state, launcher };
        if (reviewCancelling) statusMessage = "The review finished before cancellation took effect.";
      } catch (error) {
        if (toRecorderError(error).code !== "cancelled") throw error;
      } finally {
        progress.dispose();
        reviewProgress = undefined;
        reviewRun = null;
        reviewCancelling = false;
        stopProgressTimerIfIdle();
      }
    });
  }

  async function cancelReview() {
    if (!reviewRun || reviewCancelling) return;
    const { id, submitted } = reviewRun;
    reviewCancelling = true;
    if (!submitted) return;
    try {
      // A stop can be queued before the backend registers the run.
      await cancelFileTranscription(id);
    } catch (error) {
      if (reviewRun?.id === id) {
        reviewCancelling = false;
        fail(error);
      }
    }
  }

  async function closeReview() {
    const launcher = meetingReview?.launcher;
    meetingReview = null;
    await tick();
    launcher?.focus();
  }

  const trashIt = (recording: RecordingSummary) =>
    run(recording, "trash", async () => {
      // Unmount `<audio>` before deleting so in-flight range requests stop
      // before Windows tries to move the recording folder to the Recycle Bin.
      if (playing === recording.folder_name) {
        playing = null;
        delete playbackFailed[recording.folder_name];
        await tick();
      }
      await deleteRecording(recording.folder_name);
      listVersion++;
      if (refreshInFlight) refreshQueued = true;
      recordings = recordings.filter((other) => other.folder_name !== recording.folder_name);
      delete playbackFailed[recording.folder_name];
      if (finished?.summary.folder_name === recording.folder_name) dispatch({ type: "dismiss" });
      statusMessage = `Moved “${nameOf(recording)}” to the ${trashName(platform)}.`;
    });

  async function recoverAll() {
    actionError = null;
    if (phase === "error") dispatch({ type: "dismiss" });
    try {
      recovery = await recoverRecordings();
      await refreshRecordings();
    } catch (error) {
      fail(error);
    }
  }

  function togglePlayback(recording: RecordingSummary) {
    if (playing === recording.folder_name) {
      playing = null;
    } else {
      delete playbackFailed[recording.folder_name];
      playing = recording.folder_name;
    }
  }

  const earlyText = $derived(finished ? endedEarlyText(finished.ended_early) : null);
</script>

{#snippet actions(recording: RecordingSummary)}
  {@const name = nameOf(recording)}
  {@const working = busy[recording.folder_name]}
  <div class="actions">
    <button
      type="button"
      class="secondary"
      aria-label="{reveal}: {name}"
      disabled={working === "reveal"}
      onclick={() => void revealIt(recording)}
    >
      {reveal}
    </button>
    {#if recording.needs_recovery}
      <button type="button" class="secondary" aria-label="Recover {name}" onclick={() => void recoverAll()}>Recover</button>
    {:else}
      <button
        type="button"
        class="secondary"
        aria-label="Transcribe {name}"
        disabled={Boolean(working || transcribeRun || reviewRun)}
        onclick={() => void transcribeIt(recording)}
      >
        {working === "transcribe" ? "Transcribing…" : "Transcribe"}
      </button>
      {#if recording.playable}
        <button
          type="button"
          class="secondary"
          aria-label="Review meeting: {name}"
          disabled={updatePreparing || Boolean(working || transcribeRun || reviewRun || meetingReview)}
          onclick={(event) => void reviewIt(recording, event.currentTarget)}
        >
          Review meeting
        </button>
      {/if}
    {/if}
    <button type="button" class="danger" aria-label="{trash}: {name}" disabled={Boolean(working)} onclick={() => void trashIt(recording)}>
      {trash}
    </button>
  </div>
  {#if transcribeRun?.folderName === recording.folder_name}
    {@const activeTranscribe = transcribeRun}
    {@const eta = formatRemainingEstimate(activeTranscribe.percent, activeTranscribe.elapsedSeconds)}
    <div class="progress-panel">
      <div class="progress-head">
        <span class="spinner" aria-hidden="true"></span>
        <p class="progress-label" role="status">
          {transcribeCancelling
            ? "Cancelling transcription…"
            : `${activeTranscribe.phase ? transcribePhaseLabels[activeTranscribe.phase] : "Starting transcription"}…`}
        </p>
        <span class="progress-meta">
          {#if activeTranscribe.percent !== null}<strong class="progress-percent">{activeTranscribe.percent}%</strong> ·
          {/if}{formatDuration(activeTranscribe.elapsedSeconds)}{#if eta}
            · {eta}{/if}
        </span>
      </div>
      <div
        class="progress-track"
        role="progressbar"
        aria-label="Transcription progress: {name}"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={activeTranscribe.percent ?? undefined}
      >
        <div
          class="progress-fill"
          class:indeterminate={activeTranscribe.percent === null}
          style:width={activeTranscribe.percent !== null ? `${activeTranscribe.percent}%` : undefined}
        ></div>
      </div>
      <div class="actions">
        <button type="button" class="secondary" disabled={transcribeCancelling} onclick={() => void cancelTranscribe()}>
          Cancel transcription
        </button>
      </div>
    </div>
  {/if}
  {#if recording.playable}
    {#if playbackFallback}
      <p class="muted">Playback not verified, use Reveal.</p>
    {:else}
      <button
        type="button"
        class="secondary play"
        aria-pressed={playing === recording.folder_name}
        onclick={() => togglePlayback(recording)}
      >
        {playing === recording.folder_name ? `Hide player: ${name}` : `Play: ${name}`}
      </button>
      {#if playing === recording.folder_name}
        {#if playbackFailed[recording.folder_name]}
          <p class="muted" role="alert">
            This recording could not be played here (the file may be missing, incomplete, or unsupported). Use {reveal} instead.
          </p>
        {:else}
          <audio
            controls
            preload="metadata"
            src={recordingAudioUrl(recording.folder_name)}
            aria-label="Recording audio: {name}"
            onerror={() => (playbackFailed[recording.folder_name] = true)}
          ></audio>
        {/if}
      {/if}
    {/if}
  {/if}
  {#if recording.folder_name in transcripts}
    {#if transcripts[recording.folder_name]}
      {@const lines = parseTranscriptLines(transcripts[recording.folder_name])}
      <div class="transcript" role="region" aria-label="Transcript: {name}">
        {#each lines as line, index (index)}
          {#if line.speaker !== null}
            <div class="transcript-turn speaker-color-{line.colorIndex}">
              <span class="speaker-label">{line.speaker}:</span>
              <span class="turn-text"> {line.text}</span>
            </div>
          {:else}
            <p class="transcript-plain">{line.text}</p>
          {/if}
        {/each}
      </div>
    {:else}
      <p class="muted" role="status">Transcription finished.</p>
    {/if}
  {/if}
{/snippet}

<div class="record">
  <h2 class="title">Record</h2>

  {#if active}
    <div class="indicator" role="status" aria-label="Recording state">
      <span class="dot" aria-hidden="true"></span>
      <span class="indicator-text">
        {#if phase === "starting"}Starting…{:else if phase === "stopping"}Saving the recording…{:else if live?.captures_system_audio}Recording
          system audio{:else}Recording{/if}
      </span>
    </div>
  {/if}

  <div class="timer" role="timer" aria-label="Elapsed time">{formatElapsed(live?.elapsed_ms ?? 0)}</div>

  <div class="meter-row">
    <div
      class="meter"
      role="meter"
      aria-label="Input level"
      aria-valuemin="0"
      aria-valuemax="100"
      aria-valuenow={percent}
      aria-valuetext={live ? formatLevelDb(live.level) : "not recording"}
    >
      <div class="meter-fill" class:clipped={live?.clipped} style:width="{percent}%"></div>
    </div>
    <span class="meter-db" aria-hidden="true">{live ? formatLevelDb(live.level) : ""}</span>
  </div>

  {#if notices.length > 0}
    <ul class="notices" aria-label="Recording notices">
      {#each notices as notice (notice)}
        <li>{notice}</li>
      {/each}
    </ul>
  {/if}

  {#if phase === "recording" || phase === "stopping"}
    <button type="button" class="primary big stop" disabled={phase === "stopping"} onclick={() => void stop()}>
      {phase === "stopping" ? "Saving…" : "Stop recording"}
    </button>
  {:else}
    <button
      type="button"
      class="primary big"
      disabled={!canStart(recorder) || sourceBlocked}
      aria-describedby={step === "done" ? undefined : "first-use"}
      onclick={() => void start()}
    >
      {phase === "starting" ? "Starting…" : "Start recording"}
    </button>
  {/if}

  {#if recorder.error && startError}
    <div class="alert" role="alert">
      <p>{startError.text}</p>
      {#if startError.hint}<p class="muted">{startError.hint}</p>{/if}
      <div class="actions">
        {#if recorder.error.code === "recording_recovery_needed"}
          <button type="button" class="secondary" onclick={() => void recoverAll()}>Recover</button>
        {:else if canStart(recorder)}
          <button type="button" class="secondary" onclick={() => void retry()}>Try again</button>
        {/if}
        <button type="button" class="secondary" onclick={() => dispatch({ type: "dismiss" })}>Dismiss</button>
      </div>
    </div>
  {/if}

  {#if actionError && actionErrorText}
    <div class="alert" role="alert">
      <p>{actionErrorText.text}</p>
      {#if actionErrorText.hint}<p class="muted">{actionErrorText.hint}</p>{/if}
      <div class="actions">
        <button type="button" class="secondary" onclick={() => (actionError = null)}>Dismiss</button>
      </div>
    </div>
  {/if}

  {#if step === "folder"}
    <section class="step" id="first-use" aria-labelledby="step-folder">
      <h3 id="step-folder">Where should recordings go?</h3>
      <p>
        Recordings are saved in
        {#if folder}<code>{folder.path}</code>{:else}the default folder{/if}. Use this folder, or change it first.
      </p>
      <button type="button" class="primary" onclick={() => void confirmFolder()}>Use this folder</button>
    </section>
  {:else if step === "consent"}
    <section class="step" id="first-use" aria-labelledby="step-consent">
      <h3 id="step-consent">Before you record</h3>
      <p>
        Recording other people can require their consent. Make sure everyone who can be heard knows they are being recorded and agrees to
        it.
      </p>
      <button type="button" class="primary" onclick={() => void acknowledgeConsent()}>I understand</button>
    </section>
  {/if}

  <RecordSourcePicker
    {source}
    unavailableReason={systemUnavailable}
    disabled={active || !sourceLoaded}
    onchoose={(next) => void chooseSource(next)}
  />

  <fieldset class="quality" disabled={active}>
    <legend>Quality</legend>
    {#each QUALITIES as option (option.id)}
      <label class="choice" class:selected={quality === option.id}>
        <input
          type="radio"
          name="recording-quality"
          value={option.id}
          checked={quality === option.id}
          aria-labelledby="name-{option.id}"
          aria-describedby="size-{option.id}"
          onchange={() => void chooseQuality(option.id)}
        />
        <span class="choice-name" id="name-{option.id}">{option.label}</span>
        <span class="choice-size" id="size-{option.id}">{formatSizePerHour(option.id)}</span>
      </label>
    {/each}
  </fieldset>

  <section class="folder" aria-label="Recording folder">
    <div class="folder-row">
      <div class="folder-path">
        <span class="field-label">Folder{folder?.is_default ? " (default)" : ""}</span>
        <code>{folder?.path ?? "…"}</code>
        {#if folder && folder.free_bytes !== null}<span class="muted">{formatBytes(folder.free_bytes)} free</span>{/if}
      </div>
      <button type="button" class="secondary" disabled={active} onclick={() => void changeFolder()}>Change…</button>
    </div>
    {#if folder && !folder.exists}
      <p class="muted">The folder does not exist yet; it is created with the first recording.</p>
    {/if}
    {#if folder && folder.warnings.length > 0}
      <ul class="notices" aria-label="Folder warnings">
        {#each folder.warnings as warning (warning)}
          <li>{warningText(warning)}</li>
        {/each}
      </ul>
    {/if}
  </section>

  {#if phase === "finished" && finished}
    {@const summary = finished.summary}
    <section class="finished" aria-label="Finished recording">
      <h3>Saved: {nameOf(summary)}</h3>
      <p class="meta">{formatDuration(summary.duration_seconds)} · {formatBytes(summary.bytes)}</p>
      {#if gapText(summary.gap_count, summary.gap_seconds)}
        <p class="meta">{gapText(summary.gap_count, summary.gap_seconds)}</p>
      {/if}
      {#if earlyText}<p class="alert" role="alert">{earlyText}</p>{/if}
      {@render actions(summary)}
    </section>
  {/if}

  <div class="status" role="status" aria-label="Last action" aria-live="polite">{statusMessage}</div>

  {#if reviewRun}
    {@const reviewEta = formatRemainingEstimate(reviewRun.percent, reviewRun.elapsedSeconds)}
    <div class="progress-panel">
      <div class="progress-head">
        <span class="spinner" aria-hidden="true"></span>
        <p class="progress-label" role="status">
          {reviewCancelling
            ? "Cancelling review…"
            : `${reviewRun.phase ? reviewPhaseLabels[reviewRun.phase] : "Preparing meeting review"} for ${reviewRun.name}…`}
        </p>
        <span class="progress-meta">
          {#if reviewRun.percent !== null}<strong class="progress-percent">{reviewRun.percent}%</strong> ·
          {/if}{formatDuration(reviewRun.elapsedSeconds)}{#if reviewEta}
            · {reviewEta}{/if}
        </span>
      </div>
      <div
        class="progress-track"
        role="progressbar"
        aria-label="Meeting review progress: {reviewRun.name}"
        aria-valuemin={0}
        aria-valuemax={100}
        aria-valuenow={reviewRun.percent ?? undefined}
      >
        <div
          class="progress-fill"
          class:indeterminate={reviewRun.percent === null}
          style:width={reviewRun.percent !== null ? `${reviewRun.percent}%` : undefined}
        ></div>
      </div>
      <div class="actions">
        <button type="button" class="secondary" disabled={reviewCancelling} onclick={() => void cancelReview()}> Cancel review </button>
      </div>
    </div>
  {/if}

  {#if meetingReview}
    {#key meetingReview.id}
      <RecordedMeetingReview
        bind:this={reviewPanel}
        {updatePreparing}
        id={meetingReview.id}
        name={meetingReview.name}
        initial={meetingReview.state}
        onClose={() => void closeReview()}
      />
    {/key}
  {/if}

  {#if recoveryTitle}
    <section class="recovery" aria-label="Recovered recordings">
      <h3>{recoveryTitle}</h3>
      <ul>
        {#each recoveryNotes as note (note.folder_name)}
          <li><strong>{note.title || note.folder_name}</strong>: {note.message}</li>
        {/each}
      </ul>
      <button type="button" class="secondary" onclick={() => (recovery = [])}>Dismiss</button>
    </section>
  {/if}

  <section class="recent" aria-labelledby="recent-title">
    <h3 id="recent-title">Recent recordings</h3>
    {#if recordings.length > 0}
      <div class="field transcribe-language-field">
        <label for="record-transcribe-language">Transcription language</label>
        <select
          id="record-transcribe-language"
          value={transcribeLanguage}
          onchange={(event) => {
            transcribeLanguage = event.currentTarget.value === "auto" ? "auto" : "";
          }}
        >
          <option value="">Default</option>
          <option value="auto">Auto (detect)</option>
        </select>
      </div>
      <label class="checkbox-field" for="record-separate-remote-speakers">
        <input
          id="record-separate-remote-speakers"
          type="checkbox"
          bind:checked={separateRemoteSpeakers}
          disabled={Boolean(transcribeRun || reviewRun)}
        />
        <span>Separate multiple speakers <span class="muted">(group calls or shared mic — slower)</span></span>
      </label>
    {/if}
    {#if needsRecovery}
      <p class="muted">Some recordings were interrupted. Recover them to keep what was saved.</p>
    {/if}
    {#if shownRecordings.length === 0}
      <p class="muted">No recordings yet.</p>
    {:else}
      <ul class="list">
        {#each shownRecordings as recording (recording.folder_name)}
          <li class="item">
            <div class="item-head">
              <span class="item-name">{nameOf(recording)}</span>
              {#if recording.recovered}<span class="badge">Recovered</span>{/if}
              {#if recording.needs_recovery}<span class="badge warn">Interrupted</span>{/if}
            </div>
            <div class="meta">{metaOf(recording)}</div>
            {@render actions(recording)}
          </li>
        {/each}
      </ul>
    {/if}
  </section>
</div>

<style>
  .record {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .title {
    font-size: 18px;
  }

  h3 {
    font-size: 14px;
    margin-bottom: 6px;
  }

  p {
    margin: 0;
  }

  code {
    font-family: ui-monospace, SFMono-Regular, Menlo, Consolas, monospace;
    font-size: 12px;
    word-break: break-all;
    user-select: text;
  }

  .muted,
  .meta {
    color: var(--text-muted);
    font-size: 12px;
  }

  .indicator {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 10px;
    padding: 10px 16px;
    border-radius: var(--radius);
    background: rgba(255, 59, 48, 0.14);
    border: 1px solid #ff3b30;
    color: #ff6b61;
    font-weight: 700;
    font-size: 15px;
    letter-spacing: 0.04em;
    text-transform: uppercase;
  }

  .dot {
    width: 14px;
    height: 14px;
    border-radius: 50%;
    background: #ff3b30;
    animation: pulse 1.2s ease-in-out infinite;
    flex-shrink: 0;
  }

  .timer {
    text-align: center;
    font-size: 44px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    line-height: 1.1;
  }

  .meter-row {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .meter {
    flex: 1;
    height: 10px;
    border-radius: 5px;
    background: var(--bg-secondary);
    border: 1px solid var(--border);
    overflow: hidden;
  }

  .meter-fill {
    height: 100%;
    background: var(--accent);
    transition: width 0.1s linear;
  }

  .meter-fill.clipped {
    background: var(--danger);
  }

  .meter-db {
    width: 52px;
    text-align: right;
    font-size: 11px;
    color: var(--text-muted);
    font-variant-numeric: tabular-nums;
  }

  button.big {
    padding: 14px 20px;
    font-size: 16px;
  }

  button.stop {
    background: #ff3b30;
    color: white;
  }

  button:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  button:focus-visible,
  input:focus-visible + .choice-name {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .alert {
    border: 1px solid var(--danger);
    border-radius: var(--radius);
    padding: 10px 12px;
    background: rgba(255, 107, 107, 0.08);
  }

  .alert .actions {
    margin-top: 8px;
  }

  .notices {
    list-style: none;
    border: 1px solid #ff9f0a;
    border-radius: var(--radius);
    padding: 8px 12px;
    background: rgba(255, 159, 10, 0.08);
    font-size: 12px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .step,
  .finished,
  .recovery {
    border: 1px solid var(--accent);
    border-radius: var(--radius);
    background: var(--accent-dim);
    padding: 12px 14px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    align-items: flex-start;
  }

  .recovery ul {
    padding-left: 18px;
    user-select: text;
  }

  fieldset.quality {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 8px 12px 10px;
    display: flex;
    gap: 16px;
  }

  fieldset.quality legend {
    padding: 0 6px;
    color: var(--text-muted);
    font-size: 12px;
  }

  .choice {
    display: grid;
    grid-template-columns: auto 1fr;
    column-gap: 8px;
    align-items: baseline;
    margin: 0;
    flex: 1;
    color: var(--text);
    cursor: pointer;
  }

  /* A disabled radio (while recording) loses its checked look: the chosen
     quality stays readable by its weight and colour. */
  .choice.selected .choice-name {
    color: var(--accent);
    font-weight: 600;
  }

  .choice-size {
    grid-column: 2;
    color: var(--text-muted);
    font-size: 11px;
  }

  .folder-row {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 12px;
  }

  .folder-path {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .folder .notices {
    margin-top: 8px;
  }

  .actions {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
  }

  .list {
    list-style: none;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .item {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 10px 12px;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .item-head {
    display: flex;
    gap: 8px;
    align-items: center;
  }

  .item-name {
    font-weight: 600;
  }

  .badge {
    font-size: 11px;
    padding: 1px 8px;
    border-radius: 10px;
    border: 1px solid var(--border);
    color: var(--text-muted);
  }

  .badge.warn {
    border-color: #ff9f0a;
    color: #ff9f0a;
  }

  .transcript {
    user-select: text;
    max-height: 320px;
    overflow-y: auto;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 12px 14px;
    background: var(--bg-secondary);
    display: flex;
    flex-direction: column;
    gap: 10px;
    font-size: 13.5px;
    line-height: 1.55;
  }

  .transcript-plain {
    white-space: pre-wrap;
    margin: 0;
  }

  .transcript-plain {
    margin: 0;
    white-space: pre-wrap;
  }

  .transcript-turn {
    padding: 6px 10px;
    border-left: 3px solid var(--speaker-color, var(--border));
    border-radius: 0 6px 6px 0;
    background: color-mix(in srgb, var(--speaker-color, transparent) 8%, transparent);
    white-space: pre-wrap;
  }

  .speaker-label {
    font-weight: 600;
    color: var(--speaker-color, var(--text));
  }

  .turn-text {
    color: var(--text);
  }

  .speaker-color-0 {
    --speaker-color: #5eead4;
  }

  .speaker-color-1 {
    --speaker-color: #7dd3fc;
  }

  .speaker-color-2 {
    --speaker-color: #fbbf24;
  }

  .speaker-color-3 {
    --speaker-color: #c4b5fd;
  }

  .speaker-color-4 {
    --speaker-color: #fda4af;
  }

  .speaker-color-5 {
    --speaker-color: #bef264;
  }

  @media (prefers-color-scheme: light) {
    .speaker-color-0 {
      --speaker-color: #0f766e;
    }

    .speaker-color-1 {
      --speaker-color: #0369a1;
    }

    .speaker-color-2 {
      --speaker-color: #b45309;
    }

    .speaker-color-3 {
      --speaker-color: #6d28d9;
    }

    .speaker-color-4 {
      --speaker-color: #be123c;
    }

    .speaker-color-5 {
      --speaker-color: #4d7c0f;
    }
  }

  audio {
    width: 100%;
  }

  .status:empty {
    display: none;
  }

  .progress-panel {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-secondary);
  }

  .progress-head {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .progress-label {
    flex: 1;
    font-size: 13px;
  }

  .progress-meta {
    font-size: 12px;
    color: var(--text-muted);
    font-variant-numeric: tabular-nums;
  }

  .progress-percent {
    color: var(--text);
    font-weight: 600;
  }

  .checkbox-field {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
    cursor: pointer;
    user-select: none;
  }

  .checkbox-field input[type="checkbox"] {
    width: 15px;
    height: 15px;
    accent-color: var(--accent, #5eead4);
    cursor: pointer;
  }

  .spinner {
    width: 14px;
    height: 14px;
    border-radius: 50%;
    border: 2px solid var(--border);
    border-top-color: var(--accent, #5eead4);
    animation: spin 0.8s linear infinite;
    flex-shrink: 0;
  }

  .progress-track {
    width: 100%;
    height: 10px;
    border-radius: 5px;
    background: color-mix(in srgb, var(--border) 85%, transparent);
    border: 1px solid var(--border);
    overflow: hidden;
    position: relative;
  }

  .progress-fill {
    height: 100%;
    background: var(--accent, #5eead4);
    border-radius: 4px;
    transition: width 150ms ease;
  }

  .progress-fill.indeterminate {
    width: 35%;
    position: absolute;
    animation: indeterminate-slide 1.2s ease-in-out infinite;
  }

  @keyframes spin {
    to {
      transform: rotate(360deg);
    }
  }

  @keyframes indeterminate-slide {
    0% {
      left: -35%;
    }
    100% {
      left: 100%;
    }
  }

  @keyframes pulse {
    0%,
    100% {
      opacity: 1;
      transform: scale(1);
    }
    50% {
      opacity: 0.45;
      transform: scale(0.85);
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .dot,
    .spinner,
    .progress-fill.indeterminate {
      animation: none;
    }

    .progress-fill.indeterminate {
      width: 100%;
      opacity: 0.45;
    }

    .meter-fill,
    .progress-fill {
      transition: none;
    }
  }
</style>
