// Record.svelte (the recorder window) against the IPC mock (SAGA-564): what a
// user sees and can do, driven through roles and text. The pure decisions are
// tested in record-state.test.ts.
import { mockConvertFileSrc } from "@tauri-apps/api/mocks";
import { fireEvent, render, screen, waitFor, within } from "@testing-library/svelte";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, test, vi } from "vitest";
import Record from "./Record.svelte";
import type { MeetingReviewState, MeetingTranscript } from "./meeting-types";
import { backendError } from "../test/ipc";
import { settingsValue } from "../test/settings";
import {
  defaultFolder,
  finishedRecording,
  recorderBackend,
  recoveryNote,
  sessionInfo,
  summary,
  type RecorderBackend,
} from "../test/record";

const dialog = vi.hoisted(() => ({ open: vi.fn() }));
vi.mock("@tauri-apps/plugin-dialog", () => dialog);

beforeEach(() => {
  dialog.open.mockReset();
});

async function renderRecord(backend: RecorderBackend, props: { playbackFallback?: boolean } = {}) {
  render(Record, props);
  await waitFor(() => expect(backend.listenerCount("recording-session-changed")).toBe(1));
  await waitFor(() => expect(backend.callsTo("list_recordings").length).toBeGreaterThan(0));
  return userEvent.setup();
}

const startButton = () => screen.getByRole("button", { name: "Start recording" });
const stopButton = () => screen.getByRole("button", { name: "Stop recording" });

async function startedRecording(backend: RecorderBackend, user: ReturnType<typeof userEvent.setup>) {
  await waitFor(() => expect(startButton()).toBeEnabled());
  await user.click(startButton());
  await screen.findByRole("button", { name: "Stop recording" });
  return backend;
}

describe("first use", () => {
  test("recording cannot start until the folder is confirmed and the consent reminder acknowledged", async () => {
    const backend = recorderBackend({}, { recording_folder_confirmed: false, recording_consent_acknowledged: false });
    const user = await renderRecord(backend);

    expect(await screen.findByRole("heading", { name: "Where should recordings go?" })).toBeInTheDocument();
    expect(screen.getByText(defaultFolder.path, { selector: "section.step code" })).toBeInTheDocument();
    expect(startButton()).toBeDisabled();
    expect(screen.queryByRole("heading", { name: "Before you record" })).not.toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: "Use this folder" }));
    expect(await screen.findByRole("heading", { name: "Before you record" })).toBeInTheDocument();
    expect(backend.callsTo("confirm_recording_folder")).toHaveLength(1);
    expect(startButton()).toBeDisabled();

    await user.click(screen.getByRole("button", { name: "I understand" }));
    await waitFor(() => expect(startButton()).toBeEnabled());
    expect(backend.callsTo("acknowledge_recording_consent")).toHaveLength(1);
    expect(screen.queryByRole("heading", { name: "Before you record" })).not.toBeInTheDocument();
    expect(backend.callsTo("start_recording_session")).toEqual([]);
  });

  test("a returning user sees no first-use steps", async () => {
    const backend = recorderBackend();
    await renderRecord(backend);
    await waitFor(() => expect(startButton()).toBeEnabled());
    expect(screen.queryByRole("heading", { name: "Where should recordings go?" })).not.toBeInTheDocument();
    expect(screen.queryByRole("heading", { name: "Before you record" })).not.toBeInTheDocument();
  });

  test("a failed confirmation keeps the step and says why", async () => {
    const backend = recorderBackend(
      {
        confirm_recording_folder: () => {
          throw backendError("recording_io", "Could not save the setting.", true);
        },
      },
      { recording_folder_confirmed: false },
    );
    const user = await renderRecord(backend);
    await user.click(await screen.findByRole("button", { name: "Use this folder" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not save the setting.");
    expect(screen.getByRole("heading", { name: "Where should recordings go?" })).toBeInTheDocument();
  });
});

describe("recording", () => {
  test("start and stop invoke the commands and show the result", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    await startedRecording(backend, user);

    expect(backend.callsTo("start_recording_session")).toEqual([{ title: null }]);
    expect(screen.getByRole("status", { name: "Recording state" })).toHaveTextContent("Recording");
    expect(screen.queryByRole("button", { name: "Start recording" })).not.toBeInTheDocument();

    await user.click(stopButton());
    const saved = await screen.findByRole("region", { name: "Finished recording" });
    expect(backend.callsTo("stop_recording_session")).toHaveLength(1);
    expect(saved).toHaveTextContent("Saved: Interview");
    expect(saved).toHaveTextContent("1:02 · 5.1 MB");
    expect(within(saved).getByRole("button", { name: /Reveal in Finder: Interview/ })).toBeInTheDocument();
    expect(within(saved).getByRole("button", { name: "Transcribe Interview" })).toBeInTheDocument();
    expect(within(saved).getByRole("button", { name: /Move to Trash: Interview/ })).toBeInTheDocument();
    // The list was read again after the stop.
    expect(backend.callsTo("list_recordings").length).toBeGreaterThanOrEqual(2);
    expect(startButton()).toBeEnabled();
  });

  test("elapsed time, level and notices follow the session events", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    await startedRecording(backend, user);

    backend.emit("recording-session-changed", sessionInfo({ elapsed_ms: 65_400, level: 0.0316 }));
    await waitFor(() => expect(screen.getByRole("timer", { name: "Elapsed time" })).toHaveTextContent("0:01:05"));
    expect(screen.getByRole("meter", { name: "Input level" })).toHaveAttribute("aria-valuenow", "50");
    expect(screen.getByRole("meter", { name: "Input level" })).toHaveAttribute("aria-valuetext", "-30 dB");

    backend.emit(
      "recording-session-changed",
      sessionInfo({ elapsed_ms: 3_661_000, level: 1, clipped: true, gap_count: 1, gap_ms: 400, warnings: ["low_disk"] }),
    );
    await waitFor(() => expect(screen.getByRole("timer", { name: "Elapsed time" })).toHaveTextContent("1:01:01"));
    expect(screen.getByRole("meter", { name: "Input level" })).toHaveAttribute("aria-valuenow", "100");
    const notices = screen.getByRole("list", { name: "Recording notices" });
    expect(notices).toHaveTextContent("The input is clipping");
    expect(notices).toHaveTextContent("1 gap in the audio (0.4 s of silence).");
    expect(notices).toHaveTextContent("Low disk space");
  });

  test("the active recording indicator follows the back end's system audio track", async () => {
    const backend = recorderBackend();
    await renderRecord(backend);

    backend.emit("recording-session-changed", sessionInfo({ captures_system_audio: true }));
    const indicator = await screen.findByRole("status", { name: "Recording state" });
    expect(indicator).toHaveTextContent("Recording system audio");

    backend.emit("recording-session-changed", sessionInfo({ captures_system_audio: false }));
    await waitFor(() => expect(indicator).toHaveTextContent(/^Recording$/));
  });

  test("a session started elsewhere is followed", async () => {
    const backend = recorderBackend();
    await renderRecord(backend);
    backend.emit("recording-session-changed", sessionInfo({ elapsed_ms: 2000 }));
    expect(await screen.findByRole("button", { name: "Stop recording" })).toBeEnabled();
    expect(screen.getByRole("timer", { name: "Elapsed time" })).toHaveTextContent("0:00:02");
  });

  test("a session that is already running when the window opens is shown", async () => {
    const backend = recorderBackend({ get_recording_session: () => sessionInfo({ elapsed_ms: 125_000 }) });
    await renderRecord(backend);
    expect(await screen.findByRole("button", { name: "Stop recording" })).toBeInTheDocument();
    expect(screen.getByRole("timer", { name: "Elapsed time" })).toHaveTextContent("0:02:05");
  });

  test("the quality is chosen with its size per hour and locked while recording", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    const lossless = screen.getByRole("radio", { name: "Lossless" });
    const compact = screen.getByRole("radio", { name: "Compact" });
    expect(lossless).toBeChecked();
    expect(lossless).toHaveAccessibleDescription("about 295 MB per hour");
    expect(compact).toHaveAccessibleDescription("about 46.0 MB per hour");

    await user.click(compact);
    await waitFor(() => expect(backend.callsTo("set_recording_quality")).toEqual([{ quality: "compact" }]));
    expect(compact).toBeChecked();

    await startedRecording(backend, user);
    expect(compact).toBeDisabled();
    expect(lossless).toBeDisabled();
    expect(screen.getByRole("button", { name: "Change…" })).toBeDisabled();
  });

  test("the source is chosen, saved and locked while recording", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    const mic = screen.getByRole("radio", { name: "Microphone" });
    const both = screen.getByRole("radio", { name: "Both" });
    expect(mic).toBeChecked();
    expect(screen.getByRole("radio", { name: "System audio" })).toBeEnabled();

    await user.click(both);
    await waitFor(() => expect(backend.callsTo("set_recording_source")).toEqual([{ source: "both" }]));
    expect(both).toBeChecked();
    expect(screen.getByText(/other people on a call/)).toBeInTheDocument();

    await startedRecording(backend, user);
    expect(both).toBeDisabled();
    expect(mic).toBeDisabled();
  });

  test("the saved source is the one selected", async () => {
    const backend = recorderBackend({}, { recording_source: "both" });
    await renderRecord(backend);
    await waitFor(() => expect(screen.getByRole("radio", { name: "Both" })).toBeChecked());
  });

  test("where system audio is off, only the microphone and both can be chosen and the reason is shown", async () => {
    const reason = "system audio needs macOS 14.4 or later";
    const backend = recorderBackend({ get_system_audio_unavailable: () => reason }, { recording_source: "both" });
    await renderRecord(backend);
    await waitFor(() => expect(screen.getByRole("radio", { name: "System audio" })).toBeDisabled());
    expect(screen.getByRole("radio", { name: "Microphone" })).toBeEnabled();
    expect(screen.getByRole("radio", { name: "Both" })).toBeEnabled();
    expect(screen.getByText(`Only the microphone is recorded here: ${reason}.`)).toBeInTheDocument();
  });

  test("recording cannot start from a saved system source where system audio is off", async () => {
    const reason = "system audio is not built into this version";
    const backend = recorderBackend({ get_system_audio_unavailable: () => reason }, { recording_source: "system" });
    await renderRecord(backend);
    expect(await screen.findByText(new RegExp(`Choose another source`))).toBeInTheDocument();
    expect(startButton()).toBeDisabled();

    await userEvent.setup().click(screen.getByRole("radio", { name: "Microphone" }));
    await waitFor(() => expect(startButton()).toBeEnabled());
  });

  test("recording cannot start while a new source is still being saved", async () => {
    let finishSave: () => void = () => undefined;
    const saved = new Promise<null>((resolve) => {
      finishSave = () => resolve(null);
    });
    const backend = recorderBackend(
      { get_system_audio_unavailable: () => "system audio is not built into this version", set_recording_source: () => saved },
      { recording_source: "system" },
    );
    const user = await renderRecord(backend);
    await screen.findByText(new RegExp("Choose another source"));

    await user.click(screen.getByRole("radio", { name: "Microphone" }));
    await waitFor(() => expect(backend.callsTo("set_recording_source")).toEqual([{ source: "mic" }]));
    expect(startButton()).toBeDisabled();

    finishSave();
    await waitFor(() => expect(startButton()).toBeEnabled());
  });

  test("two failed saves in a row go back to the source the settings still hold", async () => {
    const reason = "system audio is not built into this version";
    const backend = recorderBackend(
      {
        get_system_audio_unavailable: () => reason,
        set_recording_source: () => {
          throw backendError("invalid_setting_value", "no");
        },
      },
      { recording_source: "system" },
    );
    const user = await renderRecord(backend);
    await screen.findByText(new RegExp("Choose another source"));

    await user.click(screen.getByRole("radio", { name: "Microphone" }));
    await user.click(screen.getByRole("radio", { name: "Both" }));

    await waitFor(() => expect(backend.callsTo("set_recording_source")).toHaveLength(2));
    await waitFor(() => expect(screen.getByRole("radio", { name: "System audio" })).toBeChecked());
    expect(startButton()).toBeDisabled();
  });

  test("the source cannot be changed before the saved source has loaded", async () => {
    let finishLoad: () => void = () => undefined;
    const loaded = new Promise<void>((resolve) => {
      finishLoad = resolve;
    });
    const backend = recorderBackend(
      {
        get_settings: async () => {
          await loaded;
          return {
            ...settingsValue(),
            recording_source: "both",
            recording_folder_confirmed: true,
            recording_consent_acknowledged: true,
          };
        },
      },
      { recording_source: "both" },
    );
    await renderRecord(backend);
    expect(screen.getByRole("radio", { name: "Both" })).toBeDisabled();
    expect(screen.getByRole("radio", { name: "Microphone" })).toBeDisabled();

    finishLoad();
    await waitFor(() => expect(screen.getByRole("radio", { name: "Both" })).toBeChecked());
    expect(screen.getByRole("radio", { name: "Microphone" })).toBeEnabled();
  });

  test("system audio cannot be chosen while it is not known whether the computer supports it", async () => {
    const backend = recorderBackend({
      get_system_audio_unavailable: () => {
        throw backendError("recording_io", "x");
      },
    });
    await renderRecord(backend);
    await waitFor(() => expect(screen.getByRole("radio", { name: "System audio" })).toBeDisabled());
    expect(screen.getByRole("radio", { name: "Both" })).toBeEnabled();
  });

  test("a failed save puts the previous source back", async () => {
    const backend = recorderBackend({
      set_recording_source: () => {
        throw backendError("invalid_setting_value", "no");
      },
    });
    const user = await renderRecord(backend);
    await user.click(screen.getByRole("radio", { name: "Both" }));
    await waitFor(() => expect(screen.getByRole("radio", { name: "Microphone" })).toBeChecked());
  });

  test("the saved quality is the one selected", async () => {
    const backend = recorderBackend({}, { recording_quality: "compact" });
    await renderRecord(backend);
    await waitFor(() => expect(screen.getByRole("radio", { name: "Compact" })).toBeChecked());
  });
});

describe("the list", () => {
  test("is read again when the window gets focus (a recording restored from the bin shows up)", async () => {
    const backend = recorderBackend();
    await renderRecord(backend);
    const before = backend.callsTo("list_recordings").length;

    window.dispatchEvent(new Event("focus"));

    await waitFor(() => expect(backend.callsTo("list_recordings").length).toBe(before + 1));
  });

  test("is read again when the document becomes visible again", async () => {
    const visibility = vi.spyOn(document, "visibilityState", "get");
    try {
      const backend = recorderBackend();
      await renderRecord(backend);
      const before = backend.callsTo("list_recordings").length;

      visibility.mockReturnValue("hidden");
      document.dispatchEvent(new Event("visibilitychange"));
      expect(backend.callsTo("list_recordings").length).toBe(before);

      visibility.mockReturnValue("visible");
      document.dispatchEvent(new Event("visibilitychange"));
      await waitFor(() => expect(backend.callsTo("list_recordings").length).toBe(before + 1));
    } finally {
      visibility.mockRestore();
    }
  });

  test("does not overlap refreshes when focus and visibilitychange fire back to back", async () => {
    const visibility = vi.spyOn(document, "visibilityState", "get").mockReturnValue("visible");
    try {
      let releaseRefresh: (() => void) | undefined;
      let calls = 0;
      const backend = recorderBackend({
        list_recordings: () => {
          calls += 1;
          if (calls === 1) return [];
          return new Promise((resolve) => {
            releaseRefresh = () => resolve([summary({ folder_name: "restored", title: "Restored" })]);
          });
        },
      });
      await renderRecord(backend);
      const before = backend.callsTo("list_recordings").length;

      window.dispatchEvent(new Event("focus"));
      document.dispatchEvent(new Event("visibilitychange"));
      window.dispatchEvent(new Event("focus"));

      await waitFor(() => expect(backend.callsTo("list_recordings").length).toBe(before + 1));
      releaseRefresh?.();
      expect(await screen.findByText("Restored")).toBeInTheDocument();
      // Only one refresh ran; no queued follow-up call fired afterwards.
      expect(backend.callsTo("list_recordings").length).toBe(before + 1);
    } finally {
      visibility.mockRestore();
    }
  });

  test("does not refresh on focus while recording or after unmounting", async () => {
    const backend = recorderBackend();
    const view = render(Record);
    await waitFor(() => expect(backend.listenerCount("recording-session-changed")).toBe(1));
    await waitFor(() => expect(backend.callsTo("list_recordings").length).toBeGreaterThan(0));
    const user = userEvent.setup();
    await startedRecording(backend, user);
    const whileRecording = backend.callsTo("list_recordings").length;

    window.dispatchEvent(new Event("focus"));
    expect(backend.callsTo("list_recordings").length).toBe(whileRecording);

    view.unmount();
    window.dispatchEvent(new Event("focus"));
    expect(backend.callsTo("list_recordings").length).toBe(whileRecording);
  });

  test("a stale focus refresh does not restore a recording that was just moved to Trash", async () => {
    const talk = summary({ folder_name: "2026-11-05 15.30 Talk", title: "Talk", recording_id: "talk-1" });
    let finishStaleRefresh: (() => void) | undefined;
    let calls = 0;
    const backend = recorderBackend({
      list_recordings: () => {
        calls += 1;
        if (calls === 1) return [talk];
        if (calls === 2) {
          return new Promise((resolve) => {
            finishStaleRefresh = () => resolve([talk]);
          });
        }
        return [];
      },
    });
    const user = await renderRecord(backend);
    expect(await screen.findByText("Talk")).toBeInTheDocument();

    window.dispatchEvent(new Event("focus"));
    await waitFor(() => expect(finishStaleRefresh).toBeDefined());

    await user.click(screen.getByRole("button", { name: /Move to Trash: Talk/ }));
    expect(await screen.findByText("No recordings yet.")).toBeInTheDocument();

    finishStaleRefresh?.();
    await waitFor(() => expect(calls).toBe(3));
    expect(screen.getByText("No recordings yet.")).toBeInTheDocument();
  });

  test("trashing during an in-flight refresh queues a follow-up read so new recordings still appear", async () => {
    const talk = summary({ folder_name: "2026-11-05 15.30 Talk", title: "Talk", recording_id: "talk-1" });
    const fresh = summary({ folder_name: "2026-11-05 15.35 Fresh", title: "Fresh", recording_id: "fresh-1" });
    let finishInFlight: (() => void) | undefined;
    let calls = 0;
    const backend = recorderBackend({
      list_recordings: () => {
        calls += 1;
        if (calls === 1) return [talk];
        if (calls === 2) {
          // Simulates a refresh triggered externally (e.g. recovery event) that already includes `fresh` and `talk`.
          return new Promise((resolve) => {
            finishInFlight = () => resolve([fresh, talk]);
          });
        }
        return [fresh];
      },
    });
    const user = await renderRecord(backend);
    expect(await screen.findByText("Talk")).toBeInTheDocument();

    backend.emit("recordings-recovered", []);
    await waitFor(() => expect(finishInFlight).toBeDefined());

    await user.click(screen.getByRole("button", { name: /Move to Trash: Talk/ }));
    expect(await screen.findByText("No recordings yet.")).toBeInTheDocument();

    finishInFlight?.();
    expect(await screen.findByText("Fresh")).toBeInTheDocument();
    expect(screen.queryByText("Talk")).not.toBeInTheDocument();
    expect(calls).toBe(3);
  });
});

describe("failures", () => {
  test.each([
    ["recording_permission_denied", "Sagascript is not allowed to use the microphone."],
    ["recording_system_audio_permission_denied", "Sagascript could not access system audio."],
    ["recording_source_unavailable", "No microphone is available."],
    ["recording_disk_full", "The disk is full."],
    ["recording_device_changed", "The audio device changed or was disconnected."],
  ])("a refused start with %s shows its text and can be retried", async (code, text) => {
    let attempts = 0;
    const backend = recorderBackend({
      start_recording_session: () => {
        attempts++;
        if (attempts === 1) throw backendError(code, "backend words", true);
        return sessionInfo();
      },
    });
    const user = await renderRecord(backend);
    await waitFor(() => expect(startButton()).toBeEnabled());
    await user.click(startButton());

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(text);
    expect(alert).not.toHaveTextContent("backend words");

    await user.click(within(alert).getByRole("button", { name: "Try again" }));
    expect(await screen.findByRole("button", { name: "Stop recording" })).toBeInTheDocument();
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(backend.callsTo("start_recording_session")).toHaveLength(2);
  });

  test("an interrupted recording offers recovery instead of a retry", async () => {
    const backend = recorderBackend({
      start_recording_session: () => {
        throw backendError("recording_recovery_needed", "x");
      },
      recover_recordings: () => [recoveryNote()],
    });
    const user = await renderRecord(backend);
    await waitFor(() => expect(startButton()).toBeEnabled());
    await user.click(startButton());
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent("has to be recovered");
    expect(within(alert).queryByRole("button", { name: "Try again" })).not.toBeInTheDocument();
    await user.click(within(alert).getByRole("button", { name: "Recover" }));
    expect(await screen.findByRole("region", { name: "Recovered recordings" })).toBeInTheDocument();
    expect(screen.queryByText(/has to be recovered/)).not.toBeInTheDocument();
  });

  test("an unknown code shows the backend's message", async () => {
    const backend = recorderBackend({
      start_recording_session: () => {
        throw backendError("recording_encoder", "The encoder stopped.", false);
      },
    });
    const user = await renderRecord(backend);
    await waitFor(() => expect(startButton()).toBeEnabled());
    await user.click(startButton());
    expect(await screen.findByRole("alert")).toHaveTextContent("The encoder stopped.");
  });

  test("a session that fails while recording shows its error code", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    await startedRecording(backend, user);
    backend.emit("recording-session-changed", sessionInfo({ state: "failed", error_code: "recording_disk_full" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The disk is full.");
    expect(startButton()).toBeEnabled();
  });

  test("a recording that ended early says why", async () => {
    const backend = recorderBackend({
      stop_recording_session: () => ({ ...finishedRecording, ended_early: "device_changed" }),
    });
    const user = await renderRecord(backend);
    await startedRecording(backend, user);
    await user.click(stopButton());
    const saved = await screen.findByRole("region", { name: "Finished recording" });
    expect(within(saved).getByRole("alert")).toHaveTextContent("ended early because an audio device changed");
  });

  test("a failed stop is reported", async () => {
    const backend = recorderBackend({
      stop_recording_session: () => {
        throw backendError("recording_io", "Could not finish the file.", true);
      },
    });
    const user = await renderRecord(backend);
    await startedRecording(backend, user);
    await user.click(stopButton());
    expect(await screen.findByRole("alert")).toHaveTextContent("Could not finish the file.");
  });
});

describe("folder", () => {
  test("the folder, its free space and its warnings are shown", async () => {
    const backend = recorderBackend({
      get_recording_folder_info: () => ({ ...defaultFolder, warnings: ["fat32", "cloud_synced"] }),
    });
    await renderRecord(backend);
    const folder = await screen.findByRole("region", { name: "Recording folder" });
    expect(await within(folder).findByText(defaultFolder.path)).toBeInTheDocument();
    expect(folder).toHaveTextContent("120 GB free");
    const warnings = within(folder).getByRole("list", { name: "Folder warnings" });
    expect(warnings).toHaveTextContent("FAT32");
    expect(warnings).toHaveTextContent("synced to the cloud");
  });

  test("changing the folder sets and confirms the chosen directory", async () => {
    dialog.open.mockResolvedValue("/Volumes/Work/Talks");
    let folder = defaultFolder;
    const backend = recorderBackend({
      get_recording_folder_info: () => folder,
      set_recording_directory: () => {
        folder = { ...defaultFolder, path: "/Volumes/Work/Talks", is_default: false };
        return null;
      },
    });
    const user = await renderRecord(backend);
    await user.click(screen.getByRole("button", { name: "Change…" }));
    expect(await screen.findByText("/Volumes/Work/Talks")).toBeInTheDocument();
    expect(dialog.open).toHaveBeenCalledWith(expect.objectContaining({ directory: true, multiple: false }));
    expect(backend.callsTo("set_recording_directory")).toEqual([{ path: "/Volumes/Work/Talks" }]);
    expect(backend.callsTo("confirm_recording_folder")).toHaveLength(1);
  });

  test("cancelling the folder dialog changes nothing", async () => {
    dialog.open.mockResolvedValue(null);
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    await user.click(screen.getByRole("button", { name: "Change…" }));
    await waitFor(() => expect(dialog.open).toHaveBeenCalled());
    expect(backend.callsTo("set_recording_directory")).toEqual([]);
  });
});

describe("recordings", () => {
  const talk = summary({ folder_name: "2026-11-05 15.30 Talk", title: "Talk", recording_id: "talk-1", duration_seconds: 3_725 });
  const interrupted = summary({
    folder_name: "2026-11-04 09.00 Lost",
    title: "Lost",
    recording_id: "lost-1",
    state: "recording",
    needs_recovery: true,
    playable: false,
  });

  test("the list shows recent recordings with their actions", async () => {
    const backend = recorderBackend({ list_recordings: () => [talk, interrupted] });
    await renderRecord(backend);
    const items = await screen.findAllByRole("listitem");
    const first = items.find((item) => item.textContent?.includes("Talk"))!;
    expect(first).toHaveTextContent("1:02:05");
    expect(within(first).getByRole("button", { name: /Reveal in Finder: Talk/ })).toBeInTheDocument();
    const lost = items.find((item) => item.textContent?.includes("Lost"))!;
    expect(lost).toHaveTextContent("Interrupted");
    expect(within(lost).getByRole("button", { name: "Recover Lost" })).toBeInTheDocument();
    expect(within(lost).queryByRole("button", { name: /Transcribe/ })).not.toBeInTheDocument();
  });

  test("an empty list says so", async () => {
    await renderRecord(recorderBackend());
    expect(await screen.findByText("No recordings yet.")).toBeInTheDocument();
  });

  test("reveal, transcribe and move to Trash act on the recording", async () => {
    let listed = [talk];
    const backend = recorderBackend({ list_recordings: () => listed });
    const user = await renderRecord(backend);

    await user.click(await screen.findByRole("button", { name: /Reveal in Finder: Talk/ }));
    await waitFor(() => expect(backend.callsTo("reveal_recording")).toEqual([{ folderName: talk.folder_name }]));

    await user.click(screen.getByRole("button", { name: "Transcribe Talk" }));
    const transcript = await screen.findByRole("region", { name: "Transcript: Talk" });
    expect(transcript).toHaveTextContent("Hello from the recording.");
    expect(backend.callsTo("transcribe_recording")).toEqual([{ folderName: talk.folder_name, runId: expect.any(String) }]);

    listed = [];
    await user.click(screen.getByRole("button", { name: /Move to Trash: Talk/ }));
    await waitFor(() => expect(backend.callsTo("delete_recording")).toEqual([{ folderName: talk.folder_name }]));
    expect(await screen.findByText("No recordings yet.")).toBeInTheDocument();
    expect(screen.getByText("Moved “Talk” to the Trash.")).toBeInTheDocument();
  });

  test("selecting Auto (detect) sends language: auto when transcribing a recording", async () => {
    const backend = recorderBackend({ list_recordings: () => [talk] });
    const user = await renderRecord(backend);

    const select = await screen.findByRole("combobox", { name: "Transcription language" });
    await user.selectOptions(select, "auto");
    await user.click(screen.getByRole("button", { name: "Transcribe Talk" }));
    await screen.findByRole("region", { name: "Transcript: Talk" });
    expect(backend.callsTo("transcribe_recording")).toEqual([
      { folderName: talk.folder_name, language: "auto", runId: expect.any(String) },
    ]);
  });

  test("shows live transcription progress with percentage and supports cancelling", async () => {
    let finishCancellation: () => void = () => {
      throw new Error("Transcription has not started");
    };
    const backend = recorderBackend({
      list_recordings: () => [talk],
      transcribe_recording: () =>
        new Promise((_resolve, reject) => {
          finishCancellation = () => reject(backendError("cancelled", "Cancelled."));
        }),
      cancel_file_transcription: () => true,
    });
    const user = await renderRecord(backend);
    const transcribeButton = await screen.findByRole("button", { name: "Transcribe Talk" });
    await user.click(transcribeButton);

    const { runId } = backend.callsTo("transcribe_recording")[0] as { runId: string };
    backend.ipc.emit("plain-transcription-progress", { runId, phase: "transcribing", percent: 42 });

    expect(await screen.findByText("Transcribing speech…")).toBeVisible();
    const bar = screen.getByRole("progressbar", { name: "Transcription progress: Talk" });
    expect(bar).toHaveAttribute("aria-valuenow", "42");
    expect(screen.getByText(/42%/)).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Cancel transcription" }));
    expect(backend.callsTo("cancel_file_transcription")).toEqual([{ runId }]);
    expect(screen.getByText("Cancelling transcription…")).toBeVisible();

    finishCancellation();
    await waitFor(() => expect(transcribeButton).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  test("renders colour-coded speaker turns in the recording transcript", async () => {
    const backend = recorderBackend({
      list_recordings: () => [talk],
      transcribe_recording: () => "System audio 1: First point\nSystem audio 2: Second point\nMicrophone 1: My reply",
    });
    const user = await renderRecord(backend);

    await user.click(await screen.findByRole("button", { name: "Transcribe Talk" }));
    const transcript = await screen.findByRole("region", { name: "Transcript: Talk" });
    expect(within(transcript).getByText("System audio 1:")).toBeVisible();
    expect(within(transcript).getByText("System audio 2:")).toBeVisible();
    expect(within(transcript).getByText("Microphone 1:")).toBeVisible();
    expect(transcript).toHaveTextContent("First point");
    expect(transcript).toHaveTextContent("My reply");
  });

  test("reviews and exports a recording with a local and two remote speakers", async () => {
    const transcript: MeetingTranscript = {
      schema_version: 3,
      source_sha256: "a".repeat(64),
      language: "sv",
      model: "fixture",
      duration_seconds: 4,
      speakers: [
        { id: "mic-0", label: "Local speaker" },
        { id: "system-0", label: "Remote speaker one" },
        { id: "system-1", label: "Remote speaker two" },
      ],
      segments: [
        { id: "seg-1", start: 0, end: 1, text: "First turn", speaker: "mic-0" },
        { id: "seg-2", start: 1, end: 2, text: "Second turn", speaker: "system-0" },
        { id: "seg-3", start: 2, end: 4, text: "Third turn", speaker: "system-1" },
      ],
      recording: {
        recording_id: talk.recording_id,
        segment_tracks: { "seg-1": "mic", "seg-2": "system", "seg-3": "system" },
        echo_dropped: 1,
      },
    };
    const state: MeetingReviewState = {
      review: { schema_version: 1, original: transcript, original_revision: "original", generation: 0, batches: [], revision: "revision" },
      transcript,
    };
    const backend = recorderBackend({
      list_recordings: () => [{ ...talk, track_count: 2 }],
      transcribe_recording_meeting: () => state,
      save_meeting_review: () => true,
    });
    const user = await renderRecord(backend);

    await user.click(await screen.findByRole("button", { name: "Review meeting: Talk" }));
    const review = await screen.findByRole("region", { name: "Recorded meeting review: Talk" });
    const conversation = within(review).getByRole("region", { name: "Transcript segments" });
    expect(within(conversation).getByText("Local speaker", { selector: "strong" })).toBeVisible();
    expect(within(conversation).getByText("Remote speaker one", { selector: "strong" })).toBeVisible();
    expect(within(conversation).getByText("Remote speaker two", { selector: "strong" })).toBeVisible();
    expect(within(conversation).getByText("Microphone")).toBeVisible();
    expect(within(conversation).getAllByText("System audio")).toHaveLength(2);
    expect(within(review).queryByRole("button", { name: "Attach audio" })).not.toBeInTheDocument();

    await user.click(within(review).getByRole("button", { name: "WebVTT subtitles" }));
    expect(backend.callsTo("save_meeting_review")).toEqual([{ review: state.review, format: "vtt" }]);
    expect(backend.callsTo("transcribe_recording_meeting")).toEqual([{ folderName: talk.folder_name, runId: expect.any(String) }]);
    await user.click(within(review).getByRole("button", { name: "Close review" }));
    expect(review).not.toBeInTheDocument();
  });

  test("cancels the active review and waits for the transcriber to stop", async () => {
    let finishCancellation: () => void = () => {
      throw new Error("The review has not started");
    };
    const backend = recorderBackend({
      list_recordings: () => [talk],
      transcribe_recording_meeting: () =>
        new Promise((_resolve, reject) => {
          finishCancellation = () => reject(backendError("cancelled", "Cancelled."));
        }),
      cancel_file_transcription: () => true,
    });
    const user = await renderRecord(backend);
    const reviewButton = await screen.findByRole("button", { name: "Review meeting: Talk" });
    await user.click(reviewButton);
    await user.click(await screen.findByRole("button", { name: "Cancel review" }));
    expect(backend.callsTo("cancel_file_transcription")).toEqual([{ runId: backend.callsTo("transcribe_recording_meeting")[0].runId }]);
    expect(reviewButton).toBeDisabled();
    expect(screen.getByText("Cancelling review…")).toBeVisible();
    finishCancellation();
    await waitFor(() => expect(reviewButton).toBeEnabled());
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  test("reports only the current review phase and keeps a queued stop visible", async () => {
    let finishCancellation: () => void = () => {
      throw new Error("The review has not started");
    };
    const backend = recorderBackend({
      list_recordings: () => [{ ...talk, track_count: 2 }],
      transcribe_recording_meeting: () =>
        new Promise((_resolve, reject) => {
          expect(backend.ipc.listenerCount("plain-transcription-progress")).toBe(1);
          finishCancellation = () => reject(backendError("cancelled", "Cancelled."));
        }),
      // The stop arrives before the native run is registered and is queued.
      cancel_file_transcription: () => false,
    });
    const user = await renderRecord(backend);
    const reviewButton = await screen.findByRole("button", { name: "Review meeting: Talk" });
    await user.click(reviewButton);
    const { runId } = backend.callsTo("transcribe_recording_meeting")[0] as { runId: string };
    const progress = (phase: "preparing" | "transcribing" | "decoding", id = runId) =>
      backend.ipc.emit("plain-transcription-progress", { runId: id, phase, percent: null });

    progress("preparing");
    expect(await screen.findByText("Separating speakers for Talk…")).toBeVisible();
    progress("transcribing", "a different run");
    expect(screen.queryByText("Transcribing speech for Talk…")).not.toBeInTheDocument();
    progress("transcribing");
    expect(await screen.findByText("Transcribing speech for Talk…")).toBeVisible();
    progress("decoding");
    expect(await screen.findByText("Reading audio for Talk…")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Cancel review" }));
    progress("preparing");
    expect(screen.getByText("Cancelling review…")).toBeVisible();
    expect(screen.getByRole("button", { name: "Cancel review" })).toBeDisabled();
    finishCancellation();
    await waitFor(() => expect(reviewButton).toBeEnabled());
    expect(backend.ipc.listenerCount("plain-transcription-progress")).toBe(0);
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
  });

  test("the finished recording can be moved to the Trash from its card", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    await startedRecording(backend, user);
    await user.click(stopButton());
    const saved = await screen.findByRole("region", { name: "Finished recording" });
    await user.click(within(saved).getByRole("button", { name: /Move to Trash/ }));
    await waitFor(() => expect(screen.queryByRole("region", { name: "Finished recording" })).not.toBeInTheDocument());
    expect(backend.callsTo("delete_recording")).toEqual([{ folderName: finishedRecording.summary.folder_name }]);
  });

  test("a failing action shows its error", async () => {
    const backend = recorderBackend({
      list_recordings: () => [talk],
      transcribe_recording: () => {
        throw backendError("recording_corrupt_track", "The track is damaged.");
      },
    });
    const user = await renderRecord(backend);
    await user.click(await screen.findByRole("button", { name: "Transcribe Talk" }));
    expect(await screen.findByRole("alert")).toHaveTextContent("The track is damaged.");
  });

  test("Windows names Explorer and the Recycle Bin", async () => {
    const backend = recorderBackend({ list_recordings: () => [talk], get_platform: () => "windows" });
    await renderRecord(backend);
    expect(await screen.findByRole("button", { name: /Reveal in Explorer: Talk/ })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /Move to Recycle Bin: Talk/ })).toBeInTheDocument();
  });
});

describe("playback", () => {
  const playable = summary({ folder_name: "a", title: "Playable", playable: true });
  const notPlayable = summary({ folder_name: "b", title: "Broken", playable: false, needs_recovery: true });

  test("the fallback replaces the player with a pointer to Reveal", async () => {
    const backend = recorderBackend({ list_recordings: () => [playable] });
    await renderRecord(backend, { playbackFallback: true });
    expect(await screen.findByText("Playback not verified, use Reveal.")).toBeInTheDocument();
    expect(screen.queryByRole("button", { name: /^Play/ })).not.toBeInTheDocument();
  });

  test("without the fallback a playable recording has a player", async () => {
    const backend = recorderBackend({ list_recordings: () => [playable] });
    const user = await renderRecord(backend, { playbackFallback: false });
    mockConvertFileSrc("macos");
    await user.click(await screen.findByRole("button", { name: "Play: Playable" }));
    const player = await screen.findByLabelText("Recording audio: Playable");
    expect(player.tagName).toBe("AUDIO");
    expect(player).toHaveAttribute("preload", "metadata");
    expect(player).toHaveAttribute("controls");
    expect(player).toHaveAttribute("src", expect.stringContaining("recording-audio"));
    await user.click(screen.getByRole("button", { name: "Hide player: Playable" }));
    expect(screen.queryByLabelText("Recording audio: Playable")).not.toBeInTheDocument();
  });

  test("built-in playback is enabled by default for both lossless and compact recordings", async () => {
    const compact = summary({ folder_name: "compact-1", title: "Compact clip", quality: "compact", playable: true });
    const backend = recorderBackend({ list_recordings: () => [playable, compact] });
    const user = await renderRecord(backend);
    mockConvertFileSrc("windows");
    await user.click(await screen.findByRole("button", { name: "Play: Compact clip" }));
    const player = await screen.findByLabelText("Recording audio: Compact clip");
    expect(player).toHaveAttribute("src", expect.stringContaining("recording-audio.localhost"));
  });

  test("shows a clear alert keeping Reveal intact when audio fails, and clears it on retry", async () => {
    const backend = recorderBackend({ list_recordings: () => [playable] });
    const user = await renderRecord(backend);
    mockConvertFileSrc("macos");
    await user.click(await screen.findByRole("button", { name: "Play: Playable" }));
    const player = await screen.findByLabelText("Recording audio: Playable");
    await fireEvent.error(player);

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/could not be played/i);
    expect(alert).toHaveTextContent(/Reveal in Finder/i);
    expect(screen.getByRole("button", { name: /Reveal in Finder: Playable/ })).toBeEnabled();

    await user.click(screen.getByRole("button", { name: "Hide player: Playable" }));
    await user.click(screen.getByRole("button", { name: "Play: Playable" }));
    expect(screen.queryByRole("alert")).not.toBeInTheDocument();
    expect(await screen.findByLabelText("Recording audio: Playable")).toBeInTheDocument();
  });

  test("unmounts the audio element before delete_recording starts when trashing the playing clip", async () => {
    let playerMountedWhenDeleteStarted: boolean | null = null;
    let finishDelete: () => void = () => undefined;
    const deleted = new Promise<null>((resolve) => {
      finishDelete = () => resolve(null);
    });
    const backend = recorderBackend({
      list_recordings: () => [playable],
      delete_recording: () => {
        playerMountedWhenDeleteStarted = screen.queryByLabelText("Recording audio: Playable") !== null;
        return deleted;
      },
    });
    const user = await renderRecord(backend);
    mockConvertFileSrc("windows");
    await user.click(await screen.findByRole("button", { name: "Play: Playable" }));
    expect(await screen.findByLabelText("Recording audio: Playable")).toBeInTheDocument();

    await user.click(screen.getByRole("button", { name: /Move to Trash: Playable/ }));
    await waitFor(() => expect(backend.callsTo("delete_recording")).toEqual([{ folderName: playable.folder_name }]));
    expect(playerMountedWhenDeleteStarted).toBe(false);
    expect(screen.queryByLabelText("Recording audio: Playable")).not.toBeInTheDocument();

    finishDelete();
    expect(await screen.findByText("Moved “Playable” to the Trash.")).toBeInTheDocument();
  });

  test("a recording that is not playable has no player and no fallback note", async () => {
    const backend = recorderBackend({ list_recordings: () => [notPlayable] });
    await renderRecord(backend, { playbackFallback: false });
    await screen.findByText("Broken");
    expect(screen.queryByRole("button", { name: /^Play/ })).not.toBeInTheDocument();
    expect(screen.queryByLabelText(/Recording audio/)).not.toBeInTheDocument();
  });

  test("a recording that is not playable shows no fallback note either", async () => {
    const backend = recorderBackend({ list_recordings: () => [notPlayable] });
    await renderRecord(backend, { playbackFallback: true });
    await screen.findByText("Broken");
    expect(screen.queryByText("Playback not verified, use Reveal.")).not.toBeInTheDocument();
  });
});

describe("recovery", () => {
  test("a recovery at app start is reported and can be dismissed", async () => {
    const backend = recorderBackend();
    const user = await renderRecord(backend);
    expect(screen.queryByRole("region", { name: "Recovered recordings" })).not.toBeInTheDocument();

    backend.emit("recordings-recovered", [recoveryNote(), recoveryNote({ folder_name: "x", title: "Done", outcome: "already_complete" })]);
    const note = await screen.findByRole("region", { name: "Recovered recordings" });
    expect(note).toHaveTextContent("Recovered 1 recording");
    expect(note).toHaveTextContent("Lecture: Kept 10 minutes of audio; the last second was lost.");
    expect(note).not.toHaveTextContent("Done");

    await user.click(within(note).getByRole("button", { name: "Dismiss" }));
    expect(screen.queryByRole("region", { name: "Recovered recordings" })).not.toBeInTheDocument();
  });

  test("notes kept from app start are shown when the window opens", async () => {
    const backend = recorderBackend({ recover_recordings: () => [recoveryNote(), recoveryNote({ folder_name: "y", title: "Memo" })] });
    await renderRecord(backend);
    const note = await screen.findByRole("region", { name: "Recovered recordings" });
    expect(note).toHaveTextContent("Recovered 2 recordings");
  });
});

describe("lifecycle", () => {
  test("closing the window unlistens", async () => {
    const backend = recorderBackend();
    const view = render(Record);
    await waitFor(() => expect(backend.listenerCount("recording-session-changed")).toBe(1));
    expect(backend.listenerCount("recordings-recovered")).toBe(1);
    view.unmount();
    await waitFor(() => expect(backend.ipc.listeners()).toEqual([]));
  });

  test("separate remote speakers checkbox defaults off and forwards true when checked", async () => {
    const calls: unknown[] = [];
    const backend = recorderBackend({
      list_recordings: () => [summary({ folder_name: "call", title: "Call" })],
      transcribe_recording: (args) => {
        calls.push(args);
        return "Microphone: Hi\nSystem audio: Hello";
      },
    });
    const user = await renderRecord(backend);
    await screen.findByText("Call");

    const toggle = screen.getByRole("checkbox", { name: /Separate multiple remote speakers/ });
    expect(toggle).not.toBeChecked();

    await user.click(toggle);
    expect(toggle).toBeChecked();

    await user.click(screen.getByRole("button", { name: "Transcribe Call" }));
    await waitFor(() => expect(calls).toHaveLength(1));
    expect(calls[0]).toEqual({
      folderName: "call",
      runId: expect.any(String),
      separateRemoteSpeakers: true,
    });
  });
});
