<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { applyMeetingCorrections, detachMeetingAudio, resetMeetingReview, saveMeetingReview, undoMeetingReview } from "./api";
  import MeetingReview from "./MeetingReview.svelte";
  import type { CorrectionOperation, MeetingExportFormat, MeetingReviewState } from "./meeting-types";

  interface Props {
    id: string;
    name: string;
    initial: MeetingReviewState;
    onClose: () => void;
  }

  let { id, name, initial, onClose }: Props = $props();
  let current = $state.raw(untrack(() => initial));
  let savedRevision = $state<string | null>(null);
  let draftsDirty = $state(false);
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

  function close() {
    const unsaved = current.review.batches.length > 0 && current.review.revision !== savedRevision;
    if ((unsaved || draftsDirty) && !window.confirm("Close this meeting review and discard its unsaved edits?")) return;
    onClose();
  }
</script>

<section aria-label="Recorded meeting review: {name}">
  <header>
    <h3 bind:this={heading} tabindex="-1">{name}</h3>
    <button type="button" class="secondary" onclick={close}>Close review</button>
  </header>
  <MeetingReview
    idPrefix={id + "-"}
    review={current.review}
    transcript={current.transcript}
    onApply={apply}
    onUndo={undo}
    onReset={reset}
    onSave={save}
    onExport={exportReview}
    onDetachAudio={detachMeetingAudio}
    onDraftDirtyChange={(dirty) => (draftsDirty = dirty)}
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
