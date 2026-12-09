<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { applyMeetingCorrections, detachMeetingAudio, resetMeetingReview, saveMeetingReview, undoMeetingReview } from "./api";
  import MeetingReview from "./MeetingReview.svelte";
  import type { CorrectionOperation, MeetingExportFormat, MeetingReviewState } from "./meeting-types";

  interface Props {
    id: string;
    name: string;
    initial: MeetingReviewState;
    updatePreparing: boolean;
    onClose: () => void;
  }

  let { id, name, initial, updatePreparing, onClose }: Props = $props();
  let current = $state.raw(untrack(() => initial));
  // The initial machine transcript can be regenerated from the recording.
  let savedRevision = $state(untrack(() => initial.review.revision));
  const unsaved = $derived(current.review.revision !== savedRevision);
  let editor = $state<{ hasPendingReviewChanges(): boolean }>();
  let heading: HTMLHeadingElement;

  onMount(() => heading.focus());

  async function apply(operations: CorrectionOperation[]) {
    const { review } = current;
    current = await applyMeetingCorrections(review, {
      schema_version: 1,
      source_sha256: review.original.source_sha256,
      original_revision: review.original_revision,
      expected_revision: review.revision,
      operations,
    });
  }

  async function undo() {
    current = await undoMeetingReview(current.review, current.review.revision);
  }

  async function reset() {
    current = await resetMeetingReview(current.review, current.review.revision);
  }

  async function save() {
    const { review } = current;
    const saved = await saveMeetingReview(review, "json");
    if (saved) savedRevision = review.revision;
    return saved;
  }

  function exportReview(format: MeetingExportFormat) {
    return saveMeetingReview(current.review, format);
  }

  export function checkUpdatePreparation(): void {
    if (!editor) throw new Error("A recorded meeting review is still opening. Retry the update once it finishes.");
    if (unsaved || editor.hasPendingReviewChanges()) {
      throw new Error("Save or close the recorded meeting review in Record before installing the update.");
    }
  }

  function close() {
    if (updatePreparing) return;
    if ((unsaved || editor?.hasPendingReviewChanges()) && !window.confirm("Close this meeting review and discard its unsaved edits?"))
      return;
    onClose();
  }
</script>

<section aria-label="Recorded meeting review: {name}">
  <header>
    <h3 bind:this={heading} tabindex="-1">{name}</h3>
    <button type="button" class="secondary" disabled={updatePreparing} onclick={close}>Close review</button>
  </header>
  <MeetingReview
    bind:this={editor}
    busy={updatePreparing}
    idPrefix={id + "-"}
    review={current.review}
    transcript={current.transcript}
    onApply={apply}
    onUndo={undo}
    onReset={reset}
    onSave={save}
    onExport={exportReview}
    onDetachAudio={detachMeetingAudio}
  />
</section>

<style>
  header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 8px;
  }

  h3 {
    margin: 0;
    overflow-wrap: anywhere;
  }
</style>
