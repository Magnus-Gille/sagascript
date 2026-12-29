<script lang="ts">
  import {
    setBeamSize,
    setTemperatureFallback,
    setPianissimoGlossaryBoost,
    setVadEnabled,
    setEnginePrewarm,
    setEngineIdleUnloadMinutes,
    setVoiceSamplesEnabled,
    setVoiceSamplesMaxMb,
    getVoiceSamplesStatus,
    revealVoiceSamples,
    deleteVoiceSamples,
    type EnginePrewarm,
    type VoiceSamplesStatus,
  } from "../api";
  import type { SettingsWindow } from "./settingsWindow.svelte";

  let { win, active }: { win: SettingsWindow; active: boolean } = $props();
  // The window is one object for the life of the panel.
  // svelte-ignore state_referenced_locally
  const { session } = win;

  const settings = $derived(session.settings!); // the window renders panels only once the settings are loaded
  const engineIdleChoices = [5, 10, 30, 60, 0];
  const voiceSampleCaps = [512, 1024, 2048, 5120, 10240];

  // Local voice samples (SAGA-616): totals come from the folder, not the settings file.
  let voiceSamples = $state<VoiceSamplesStatus | null>(null);
  let confirmingDelete = $state(false);
  let voiceSamplesError = $state("");

  async function refreshVoiceSamples() {
    try {
      voiceSamples = await getVoiceSamplesStatus();
    } catch {
      voiceSamples = null;
    }
  }

  // The window stays mounted while hidden or on another tab, and dictation adds
  // samples meanwhile: read the totals again whenever the panel becomes active
  // and whenever the window regains focus.
  $effect(() => {
    if (!active) return;
    void refreshVoiceSamples();
    const onFocus = () => void refreshVoiceSamples();
    window.addEventListener("focus", onFocus);
    return () => window.removeEventListener("focus", onFocus);
  });

  function describeVoiceSamples(status: VoiceSamplesStatus | null): string {
    if (!status) return "";
    const minutes = (status.total_seconds / 60).toFixed(1);
    const megabytes = (status.total_bytes / (1024 * 1024)).toFixed(1);
    return `${status.count} samples, ${minutes} min, ${megabytes} MB. Folder: ${status.folder}`;
  }

  async function onVoiceSamplesToggle() {
    if (!settings) return;
    const next = !settings.voice_samples_enabled;
    await session.applyScalar(() => setVoiceSamplesEnabled(next));
  }

  async function onVoiceSamplesCapChange(e: Event) {
    const select = e.currentTarget as HTMLSelectElement;
    const value = Number(select.value);
    const saved = await session.applyScalar(() => setVoiceSamplesMaxMb(value));
    if (!saved && settings) select.value = String(settings.voice_samples_max_mb);
  }

  async function runVoiceSamplesCommand(command: () => Promise<void>) {
    voiceSamplesError = "";
    try {
      await command();
    } catch (error) {
      voiceSamplesError = (error as { message?: string })?.message ?? "That did not work.";
    }
    await refreshVoiceSamples();
  }

  async function onDeleteVoiceSamples() {
    if (!confirmingDelete) {
      confirmingDelete = true;
      return;
    }
    confirmingDelete = false;
    await runVoiceSamplesCommand(deleteVoiceSamples);
  }

  async function onBeamSizeChange(e: Event) {
    const select = e.currentTarget as HTMLSelectElement;
    const value = Number(select.value);
    const saved = await session.applyScalar(() => setBeamSize(value));
    if (!saved && settings) select.value = String(settings.beam_size);
  }

  async function onTemperatureFallbackToggle() {
    if (!settings) return;
    const next = !settings.temperature_fallback;
    await session.applyScalar(() => setTemperatureFallback(next));
  }

  async function onPianissimoGlossaryBoostToggle() {
    if (!settings) return;
    const next = !settings.pianissimo_glossary_boost;
    await session.applyScalar(() => setPianissimoGlossaryBoost(next));
  }

  async function onEnginePrewarmChange(e: Event) {
    const select = e.currentTarget as HTMLSelectElement;
    const value = select.value as EnginePrewarm;
    const saved = await session.applyScalar(() => setEnginePrewarm(value));
    if (!saved && settings) select.value = settings.engine_prewarm;
  }

  async function onEngineIdleChange(e: Event) {
    const select = e.currentTarget as HTMLSelectElement;
    const value = Number(select.value);
    const saved = await session.applyScalar(() => setEngineIdleUnloadMinutes(value));
    if (!saved && settings) select.value = String(settings.engine_idle_unload_minutes);
  }

  async function onVadToggle() {
    if (!settings) return;
    const next = !settings.vad_enabled;
    await session.applyScalar(() => setVadEnabled(next));
  }
</script>

<details class="advanced-section">
  <summary>Advanced</summary>
  <div class="advanced-content">
    <p class="advanced-intro">
      Sagascript automatically chooses the recommended local model for each language. Change these controls only when you have a specific
      quality or performance need.
    </p>

    <div class="field advanced-field">
      <label for="beam-size">Decoding mode</label>
      <select id="beam-size" value={settings.beam_size} onchange={onBeamSizeChange} disabled={session.locked}>
        <option value={0}>Greedy (fast)</option>
        <option value={5}>Beam search (accurate)</option>
      </select>
    </div>

    <div class="field-row">
      <span class="field-label">Temperature fallback</span>
      <button
        type="button"
        class="toggle"
        class:active={settings.temperature_fallback}
        onclick={onTemperatureFallbackToggle}
        role="switch"
        aria-checked={settings.temperature_fallback}
        aria-label="Temperature fallback"
        disabled={session.locked}
      ></button>
    </div>
    <div class="hotkey-hint">Re-decode hard segments; off is faster but less robust.</div>

    {#if win.engineStatus?.supported}
      <div class="field advanced-field">
        <label for="engine-prewarm">Prepare Pianissimo when</label>
        <select id="engine-prewarm" value={settings.engine_prewarm} onchange={onEnginePrewarmChange} disabled={session.locked}>
          <option value="on_app_start">When Sagascript starts (recommended)</option>
          <option value="on_key_down">When I press the dictation key</option>
          <option value="off">Only when needed</option>
        </select>
      </div>
      <div class="hotkey-hint">Earlier preparation uses more memory but makes the first word faster.</div>

      <div class="field advanced-field">
        <label for="engine-idle">Unload after idle</label>
        <select id="engine-idle" value={settings.engine_idle_unload_minutes} onchange={onEngineIdleChange} disabled={session.locked}>
          {#each engineIdleChoices as minutes (minutes)}
            <option value={minutes}>{minutes === 0 ? "Never" : `${minutes} minutes`}</option>
          {/each}
          {#if !engineIdleChoices.includes(settings.engine_idle_unload_minutes)}
            <option value={settings.engine_idle_unload_minutes}>{settings.engine_idle_unload_minutes} minutes</option>
          {/if}
        </select>
      </div>
      <div class="hotkey-hint">Frees the Pianissimo model's memory after this much inactivity.</div>

      <div class="field-row advanced-toggle">
        <span class="field-label">Steer Pianissimo with dictionary</span>
        <button
          type="button"
          class="toggle"
          class:active={settings.pianissimo_glossary_boost}
          onclick={onPianissimoGlossaryBoostToggle}
          role="switch"
          aria-checked={settings.pianissimo_glossary_boost}
          aria-label="Steer Pianissimo with dictionary"
          disabled={session.locked}
        ></button>
      </div>
      <div class="hotkey-hint">Boost names and terms from the active profile's dictionary during Pianissimo decoding (off when empty).</div>
    {/if}

    <div class="field-row advanced-toggle">
      <span class="field-label">Voice activity detection</span>
      <button
        type="button"
        class="toggle"
        class:active={settings.vad_enabled}
        onclick={onVadToggle}
        role="switch"
        aria-checked={settings.vad_enabled}
        aria-label="Voice activity detection"
        disabled={session.locked}
      ></button>
    </div>
    <div class="hotkey-hint">Skip silence; downloads a small model on first enable.</div>

    <div class="field-row advanced-toggle">
      <span class="field-label">Save voice samples</span>
      <button
        type="button"
        class="toggle"
        class:active={settings.voice_samples_enabled}
        onclick={onVoiceSamplesToggle}
        role="switch"
        aria-checked={settings.voice_samples_enabled}
        aria-label="Save voice samples"
        disabled={session.locked}
      ></button>
    </div>
    <div class="hotkey-hint">
      Keeps the audio and text of each dictation on this computer, for later training of your own voice model. Never uploaded. Turning this
      off stops saving but keeps what is saved.
    </div>
    <div class="field advanced-field">
      <label for="voice-samples-cap">Voice sample storage limit</label>
      <select id="voice-samples-cap" value={settings.voice_samples_max_mb} onchange={onVoiceSamplesCapChange} disabled={session.locked}>
        {#each voiceSampleCaps as megabytes (megabytes)}
          <option value={megabytes}>{megabytes >= 1024 ? `${megabytes / 1024} GB` : `${megabytes} MB`}</option>
        {/each}
        {#if !voiceSampleCaps.includes(settings.voice_samples_max_mb)}
          <option value={settings.voice_samples_max_mb}>{settings.voice_samples_max_mb} MB</option>
        {/if}
      </select>
    </div>
    <div class="hotkey-hint">The oldest samples are removed first; samples you have corrected are kept longest.</div>
    {#if voiceSamples}
      <div class="hotkey-hint" aria-live="polite">{describeVoiceSamples(voiceSamples)}</div>
      <div class="advanced-actions">
        <button type="button" onclick={() => runVoiceSamplesCommand(revealVoiceSamples)}>Show voice samples</button>
        <button type="button" onclick={onDeleteVoiceSamples} disabled={voiceSamples.count === 0 && !confirmingDelete}>
          {confirmingDelete ? "Press again to delete all" : "Delete all voice samples"}
        </button>
      </div>
    {/if}
    {#if voiceSamplesError}
      <div class="hotkey-hint" role="alert">{voiceSamplesError}</div>
    {/if}
  </div>
</details>

<style>
  :global(.content) > * {
    min-width: 0;
    max-width: 100%;
  }

  /* While the settings are unconfirmed, the controls that save a setting are disabled;
     make that visible (Settings.svelte, .settings-locked). Placed before the scoped
     :disabled rules below so those win where they set the same properties. */
  :global(.settings-locked) button:disabled,
  :global(.settings-locked) select:disabled {
    opacity: 0.5;
    cursor: not-allowed;
  }

  :global(.settings-locked) .toggle:disabled.active {
    background: var(--text-muted);
  }

  .advanced-actions {
    display: flex;
    gap: 8px;
    margin-top: 8px;
  }

  .hotkey-hint {
    margin-top: 4px;
    font-size: 11px;
    color: var(--text-secondary, #888);
  }

  /* Model picker */

  .advanced-section {
    margin: 22px 0 18px;
    border-top: 1px solid var(--border);
    border-bottom: 1px solid var(--border);
  }

  .advanced-section summary {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 13px 0;
    color: var(--text);
    font-weight: 600;
    cursor: pointer;
    list-style: none;
  }

  .advanced-section summary::-webkit-details-marker {
    display: none;
  }

  .advanced-section summary::after {
    content: "+";
    color: var(--text-muted);
    font-size: 18px;
    font-weight: 400;
  }

  .advanced-section[open] summary::after {
    content: "−";
  }

  .advanced-content {
    padding: 2px 0 18px;
  }

  .advanced-intro {
    margin-bottom: 16px;
    color: var(--text-muted);
    font-size: 12px;
    line-height: 1.55;
  }

  .advanced-field {
    margin-top: 20px;
  }

  .advanced-toggle {
    margin-top: 16px;
  }
</style>
