// The Record tab (SAGA-607) holds the recorder and only hides it while another tab shows.
import { render, screen, waitFor } from "@testing-library/svelte";
import { expect, test } from "vitest";
import { recorderBackend } from "../../test/record";
import RecordTab from "./RecordTab.svelte";
import type { SettingsWindow } from "./settingsWindow.svelte";

const win = { recovery: { preparing: false, recordPanel: () => undefined, setRecordPanel: () => undefined } } as unknown as SettingsWindow;

test("the Record tab shows the recorder while it is the active tab", async () => {
  recorderBackend();
  render(RecordTab, { win, active: true });
  expect(await screen.findByRole("heading", { name: "Record" })).toBeVisible();
  expect(await screen.findByRole("button", { name: "Start recording" })).toBeVisible();
});

test("the Record tab creates the recorder when first opened and keeps it while another tab shows", async () => {
  recorderBackend();
  const view = render(RecordTab, { win, active: false });
  expect(screen.queryByRole("heading", { name: "Record", hidden: true })).not.toBeInTheDocument();
  await view.rerender({ win, active: true });
  expect(await screen.findByRole("heading", { name: "Record" })).toBeVisible();
  await view.rerender({ win, active: false });
  expect(screen.getByRole("heading", { name: "Record", hidden: true })).not.toBeVisible();
});

test("the Record tab refreshes the list when shown again and skips focus refreshes while hidden", async () => {
  const backend = recorderBackend();
  const view = render(RecordTab, { win, active: true });
  await waitFor(() => expect(backend.callsTo("list_recordings").length).toBeGreaterThan(0));
  const initial = backend.callsTo("list_recordings").length;

  await view.rerender({ win, active: false });
  window.dispatchEvent(new Event("focus"));
  expect(backend.callsTo("list_recordings").length).toBe(initial);

  await view.rerender({ win, active: true });
  await waitFor(() => expect(backend.callsTo("list_recordings").length).toBe(initial + 1));
});
