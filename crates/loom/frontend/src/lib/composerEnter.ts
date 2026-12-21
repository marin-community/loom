// Message-composer Enter policy. On-screen keyboards have no Shift key, so a
// touch device's return key can never produce the Shift+Enter that breaks the
// line on desktop. The policy flips there: plain return inserts a newline and
// the Send button submits, with Ctrl+Enter kept as the keyboard shortcut for
// the rare hardware keyboard attached to a touch-primary device.

import { shallowRef, type Ref } from 'vue';

const coarsePointer = shallowRef(false);

// The primary pointer is stable for a page's lifetime, but a change listener
// keeps hybrids honest; one shared query serves every composer.
if (typeof window !== 'undefined' && typeof window.matchMedia === 'function') {
  const media = window.matchMedia('(pointer: coarse)');
  coarsePointer.value = media.matches;
  media.addEventListener('change', (event) => {
    coarsePointer.value = event.matches;
  });
}

export function useCoarsePointer(): Ref<boolean> {
  return coarsePointer;
}

// Whether an Enter keydown in a message composer should submit. Desktop keeps
// the chat convention (Enter sends, Shift+Enter breaks the line); touch-primary
// devices invert it (return breaks the line, Ctrl+Enter or Send submits).
export function composerEnterSubmits(
  event: Pick<KeyboardEvent, 'key' | 'shiftKey' | 'ctrlKey' | 'metaKey'>,
  coarsePointer: boolean,
): boolean {
  if (event.key !== 'Enter') return false;
  if (event.shiftKey) return false;
  if (coarsePointer) return event.ctrlKey || event.metaKey;
  return true;
}
