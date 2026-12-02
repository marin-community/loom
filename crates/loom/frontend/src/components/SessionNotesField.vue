<script setup lang="ts">
import { computed, onBeforeUnmount, ref, watch } from 'vue';
import { saveSessionNotes } from '../api';

// The session's notes memo as one inline editable text box — no dialog, no
// save button. Edits autosave (debounced while typing, flushed on unmount);
// the memo is stored verbatim and only an all-blank draft clears it. The host
// reloads on `saved`. The status banner follows the save cycle: up with
// "Saving…" while edits are unsaved, "Saved" for a few seconds after the
// write lands, then gone.
const props = defineProps<{ sessionId: string; notes: string }>();
const emit = defineEmits<{ saved: [] }>();

const draft = ref(props.notes);
const error = ref('');
const status = ref<'idle' | 'saving' | 'saved'>('idle');
// The memo as last persisted — the autosave baseline, re-seeded whenever a
// fresh memo arrives and the draft holds no unsaved edits.
let saved = props.notes;
let timer: number | undefined;
let hideTimer: number | undefined;
let flushing = false;

watch(
  () => props.notes,
  (notes) => {
    if (draft.value === saved) {
      draft.value = notes;
      saved = notes;
    }
  },
);

// Keep flushing while the draft diverges: keystrokes landing mid-save queue
// behind the in-flight request instead of being dropped.
async function flush(): Promise<void> {
  if (flushing) return;
  flushing = true;
  error.value = '';
  let persisted = false;
  try {
    for (;;) {
      const notes = draft.value.trim() ? draft.value : '';
      if (notes === saved) break;
      await saveSessionNotes(props.sessionId, notes);
      saved = notes;
      emit('saved');
      persisted = true;
    }
    if (persisted) {
      status.value = 'saved';
      window.clearTimeout(hideTimer);
      hideTimer = window.setTimeout(() => {
        status.value = 'idle';
      }, 3000);
    }
  } catch (cause) {
    error.value = (cause as Error).message;
  } finally {
    flushing = false;
  }
}

watch(draft, () => {
  if (draft.value === saved) return;
  status.value = 'saving';
  window.clearTimeout(timer);
  window.clearTimeout(hideTimer);
  timer = window.setTimeout(() => void flush(), 600);
});
onBeforeUnmount(() => {
  window.clearTimeout(timer);
  window.clearTimeout(hideTimer);
  void flush();
});

const banner = computed(() =>
  status.value === 'saving' ? 'Saving…' : status.value === 'saved' ? 'Saved' : '',
);
</script>

<template>
  <div>
    <textarea
      v-model="draft"
      rows="4"
      aria-label="Session notes"
      data-testid="session-notes-field"
      placeholder="Operator memo"
      class="block w-full resize-y rounded bg-input px-2 py-1.5 font-sans text-sm text-fg"
    />
    <p v-if="error" class="mt-1 text-xs text-block" role="alert">{{ error }}</p>
    <p v-else-if="banner" class="mt-1 text-2xs text-faint" role="status">{{ banner }}</p>
  </div>
</template>
