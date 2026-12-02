<script lang="ts">
  import type { RecordSource } from "./record-types";

  interface Props {
    source: RecordSource;
    /**
     * Why system audio cannot be recorded here (decision D3): null when it can,
     * undefined while that is not yet known (then it cannot be chosen either).
     */
    unavailableReason: string | null | undefined;
    /** Locked while a recording runs. */
    disabled: boolean;
    onchoose: (next: RecordSource) => void;
  }
  let { source, unavailableReason, disabled, onchoose }: Props = $props();

  const OPTIONS: { id: RecordSource; label: string; hint: string }[] = [
    { id: "mic", label: "Microphone", hint: "your voice and the room" },
    { id: "system", label: "System audio", hint: "what this computer plays" },
    { id: "both", label: "Both", hint: "two separate tracks" },
  ];

  /** Only `system` cannot be chosen where system audio is off; `both` still records the microphone. */
  const blocked = (id: RecordSource) => id === "system" && unavailableReason !== null;
  const known = $derived(unavailableReason !== undefined);
  const needsSystem = $derived(source !== "mic");
</script>

<fieldset class="source" {disabled}>
  <legend>Record</legend>
  {#each OPTIONS as option (option.id)}
    <label class="choice" class:selected={source === option.id}>
      <input
        type="radio"
        name="recording-source"
        value={option.id}
        checked={source === option.id}
        disabled={blocked(option.id)}
        aria-labelledby="source-name-{option.id}"
        aria-describedby="source-hint-{option.id}"
        onchange={() => onchoose(option.id)}
      />
      <span class="choice-name" id="source-name-{option.id}">{option.label}</span>
      <span class="choice-hint" id="source-hint-{option.id}">{option.hint}</span>
    </label>
  {/each}
  {#if !known}
    <!-- Checking what this computer can record. -->
  {:else if unavailableReason}
    <p class="note">
      {#if source === "system"}
        Nothing can be recorded from the system source: {unavailableReason}. Choose another source.
      {:else if source === "both"}
        Only the microphone is recorded here: {unavailableReason}.
      {:else}
        System audio is off here: {unavailableReason}.
      {/if}
    </p>
  {:else if needsSystem}
    <p class="note">System audio can include other people on a call. Make sure they know the call is being recorded and agree to it.</p>
  {/if}
</fieldset>

<style>
  fieldset.source {
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 8px 12px 10px;
    display: flex;
    flex-wrap: wrap;
    gap: 8px 16px;
  }

  legend {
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

  .choice.selected .choice-name {
    color: var(--accent);
    font-weight: 600;
  }

  .choice-hint {
    grid-column: 2;
    color: var(--text-muted);
    font-size: 11px;
  }

  .note {
    flex-basis: 100%;
    margin: 0;
    color: var(--text-muted);
    font-size: 12px;
  }
</style>
