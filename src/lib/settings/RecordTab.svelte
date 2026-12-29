<script lang="ts">
  // The Record tab (SAGA-607). The recorder lives in the main window beside
  // Dictate and Transcribe; the session itself is in the backend, so a
  // recording keeps running when this window is closed.
  import Record from "../Record.svelte";
  import type { SettingsPanelProps } from "./tabs";

  let { active, win }: SettingsPanelProps = $props();

  // Created when the tab is first opened (so the window does not query the
  // recorder at startup), then kept so its view survives a tab change.
  let opened = $state(false);
  $effect(() => {
    if (active) opened = true;
  });

  // A hidden tab must not keep playing a recording nobody can stop.
  let container: HTMLDivElement | undefined = $state();
  $effect(() => {
    if (!active) container?.querySelectorAll("audio").forEach((audio) => audio.pause());
  });
</script>

<div bind:this={container} hidden={!active}>
  {#if opened}
    <Record
      visible={active}
      updatePreparing={win.recovery.preparing}
      bind:this={() => win.recovery.recordPanel(), (panel) => win.recovery.setRecordPanel(panel)}
    />
  {/if}
</div>
