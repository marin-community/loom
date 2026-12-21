<script setup lang="ts">
import { computed, ref, watch, onMounted, onBeforeUnmount } from 'vue';

// A single fenced code block: `<pre class="hljs"><code>…</code></pre>`, syntax-
// highlighted by highlight.js. The highlighter is heavy, so it's lazy-loaded on
// mount (kept out of the main chunk) and re-run whenever the source or language
// changes. Until it resolves — and whenever there's no known language — the
// escaped source shows as plain text so there's no flash of nothing. hljs output
// is trusted HTML (it escapes the content and only wraps tokens in `hljs-*`
// spans), so it's assigned via innerHTML. Mermaid isn't handled here: the caller
// routes `lang === 'mermaid'` to MermaidBlock instead.
const props = defineProps<{
  /** Raw code source (markdown-it fence content — includes a trailing newline). */
  code: string;
  /** Fenced info-string language, e.g. `ts`. Absent → render as plain text. */
  lang?: string;
}>();

const codeEl = ref<HTMLElement | null>(null);

// The text as the reader sees it: the fence content minus the single trailing
// newline markdown-it always carries. Both the highlighter and the copy button
// serve this, so the clipboard matches the block exactly.
const source = computed(() => props.code.replace(/\n$/, ''));

// A monotonic token guards against an out-of-order finish: if the source/lang
// changes (or the block unmounts) while the async import is mid-flight, only the
// latest run gets to paint.
let runId = 0;

async function highlight() {
  const el = codeEl.value;
  if (!el) return;
  const mine = ++runId;
  const lang = props.lang;
  const src = source.value;
  // Show the escaped source immediately (textContent escapes natively) so there's
  // no flash before highlight.js loads — and it's the final render when there's
  // no highlightable language.
  el.textContent = src;
  if (!lang) return;
  const hljs = (await import('highlight.js')).default;
  // Superseded by a newer run, or unmounted → don't touch the (possibly stale)
  // node.
  if (mine !== runId || codeEl.value !== el) return;
  if (hljs.getLanguage(lang)) {
    try {
      el.innerHTML = hljs.highlight(src, { language: lang, ignoreIllegals: true }).value;
    } catch {
      // Leave the escaped plain text in place.
    }
  }
}

watch(() => [props.code, props.lang], highlight);
onMounted(highlight);

// --- Copy -------------------------------------------------------------------
// The wrapper (not the <pre>, which scrolls) anchors the button, so it stays
// pinned to the block's corner while long lines scroll under it.
const copied = ref(false);
let copiedTimer: ReturnType<typeof setTimeout> | undefined;

async function copy() {
  try {
    await navigator.clipboard.writeText(source.value);
    copied.value = true;
    clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => (copied.value = false), 1500);
  } catch {
    // Clipboard may be unavailable (insecure context, denied permission); the
    // code stays selectable so the reader can still copy by hand.
  }
}

onBeforeUnmount(() => clearTimeout(copiedTimer));
</script>

<template>
  <div class="code-block">
    <pre class="hljs"><code ref="codeEl" :class="lang ? `language-${lang}` : null"></code></pre>
    <button
      type="button"
      class="code-copy"
      :aria-label="copied ? 'Copied' : 'Copy code'"
      :title="copied ? 'Copied' : 'Copy code'"
      @click="copy"
    >
      <svg v-if="copied" width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
        <path
          d="M3.5 8.5 6.5 11.5 12.5 5"
          stroke="currentColor"
          stroke-width="1.6"
          stroke-linecap="round"
          stroke-linejoin="round"
        />
      </svg>
      <svg v-else width="14" height="14" viewBox="0 0 16 16" fill="none" aria-hidden="true">
        <rect
          x="5.5"
          y="5.5"
          width="8"
          height="8"
          rx="1.5"
          stroke="currentColor"
          stroke-width="1.4"
        />
        <path
          d="M10.5 3.5v-.5A1.5 1.5 0 0 0 9 1.5H3.5A1.5 1.5 0 0 0 2 3v6a1.5 1.5 0 0 0 1.5 1.5H4"
          stroke="currentColor"
          stroke-width="1.4"
          stroke-linecap="round"
        />
      </svg>
    </button>
  </div>
</template>

<style scoped>
/* flow-root keeps the <pre>'s margins inside the block so the wrapper slots into
   the surrounding prose exactly where the bare <pre> did. */
.code-block {
  display: flow-root;
  position: relative;
}

.code-copy {
  position: absolute;
  top: 0.3rem;
  right: 0.35rem;
  display: flex;
  align-items: center;
  justify-content: center;
  width: 1.5rem;
  height: 1.5rem;
  padding: 0;
  border: 1px solid var(--line);
  border-radius: 4px;
  background: var(--input);
  color: var(--muted);
  opacity: 0.55;
  cursor: pointer;
}

.code-block:hover .code-copy,
.code-copy:focus-visible,
.code-copy:hover {
  opacity: 1;
}

.code-copy:focus-visible {
  outline: 2px solid var(--fg);
  outline-offset: 1px;
}

.code-copy:hover {
  color: var(--fg);
  border-color: var(--muted);
}
</style>
