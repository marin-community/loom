<script setup lang="ts">
import { nextTick, onBeforeUnmount, ref, watch } from 'vue';
import { saveSessionNotes } from '../api';

// The session's notes affordance: one icon that opens a small overlay for the
// user-owned memo. Notes are pure operator context — the write goes straight
// to `sessions.update` and the host reloads on `saved`.
const props = defineProps<{
  sessionId: string;
  notes: string;
  /** Which screen edge the overlay grows away from. */
  align?: 'left' | 'right';
}>();
const emit = defineEmits<{ saved: [] }>();

const root = ref<HTMLElement | null>(null);
const trigger = ref<HTMLButtonElement | null>(null);
const open = ref(false);
const draft = ref('');
const busy = ref(false);
const error = ref('');

function close(focusTrigger = false) {
  open.value = false;
  if (focusTrigger) void nextTick(() => trigger.value?.focus());
}

function toggle() {
  if (open.value) {
    close(true);
    return;
  }
  draft.value = props.notes;
  error.value = '';
  open.value = true;
}

async function save() {
  if (busy.value) return;
  busy.value = true;
  error.value = '';
  try {
    await saveSessionNotes(props.sessionId, draft.value.trim());
    close(true);
    emit('saved');
  } catch (cause) {
    error.value = (cause as Error).message;
  } finally {
    busy.value = false;
  }
}

// Match the header's popovers: outside pointer presses light-dismiss without
// swallowing the target, while Escape closes and restores the trigger.
function onOutsidePointerDown(event: PointerEvent) {
  const target = event.target;
  if (!(target instanceof Element) || root.value?.contains(target)) return;
  close();
}

watch(open, async (isOpen) => {
  document.removeEventListener('pointerdown', onOutsidePointerDown, true);
  if (!isOpen) return;
  await nextTick();
  if (open.value) document.addEventListener('pointerdown', onOutsidePointerDown, true);
});
onBeforeUnmount(() => document.removeEventListener('pointerdown', onOutsidePointerDown, true));
</script>

<template>
  <div ref="root" class="relative shrink-0" @keydown.esc.stop.prevent="close(true)">
    <button
      ref="trigger"
      type="button"
      class="min-h-7 rounded px-1 text-xs text-faint hover:bg-subtle hover:text-fg"
      data-testid="session-notes-edit"
      :aria-expanded="open"
      :title="notes ? 'Edit session notes' : 'Add session notes'"
      aria-label="Session notes"
      @click="toggle"
    >
      ☰
    </button>
    <div
      v-if="open"
      class="absolute top-full z-40 mt-1 w-80 rounded border border-line bg-surface p-3 shadow-lg"
      :class="align === 'right' ? 'right-0' : 'left-0'"
      data-testid="session-notes-popover"
    >
      <form class="space-y-2" data-testid="session-notes-form" @submit.prevent="save">
        <span class="block text-2xs font-semibold uppercase tracking-wider text-muted">
          Notes
        </span>
        <label class="block text-2xs text-muted">
          Operator memo — never sent to the agent
          <textarea
            v-model="draft"
            rows="5"
            class="mt-1 block w-full resize-y rounded bg-input px-2 py-1.5 text-xs text-fg"
          />
        </label>
        <p v-if="error" class="text-xs text-block" role="alert">{{ error }}</p>
        <div class="flex gap-1.5">
          <button type="submit" class="btn-primary px-2 py-1 text-xs" :disabled="busy">
            {{ busy ? 'Saving…' : 'Save' }}
          </button>
          <button
            type="button"
            class="btn-secondary px-2 py-1 text-xs"
            :disabled="busy"
            @click="close(true)"
          >
            Cancel
          </button>
        </div>
      </form>
    </div>
  </div>
</template>
