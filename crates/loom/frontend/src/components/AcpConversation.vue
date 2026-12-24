<script setup lang="ts">
import {
  ref,
  reactive,
  computed,
  onMounted,
  onActivated,
  onDeactivated,
  onUnmounted,
  watch,
  nextTick,
} from 'vue';
import {
  getSessionChat,
  promptSession,
  stopAndSendSession,
  forceQueuedSession,
  retractQueuedSession,
  deferQueuedSession,
  interruptSession,
  answerPermission,
  setSessionMode,
  setSessionConfigOption,
  listSessionFiles,
  uploadSessionScratch,
  recoverSession,
} from '../api';
import type {
  Session,
  ChatBlock,
  SseDelta,
  SseSnapshot,
  SseTool,
  SseTurn,
  SseQueue,
  UserMessagePayload,
  AgentMessagePayload,
  ThoughtPayload,
  ToolCallPayload,
  ToolImageContent,
  ToolTextContent,
  PlanEntry,
  PlanPayload,
  PermissionPayload,
  UsagePayload,
  TurnEndPayload,
  AcpMetadata,
  AcpCommand,
  AcpConfigOption,
  AcpConfigChoice,
  AcpMode,
  HandoffPayload,
  AcpUsage,
} from '../types';
import type { AcpMetadataView, QueuedInputView } from '../api/generated';
import { canSend } from '../lib/sessionState';
import { draftStorage, restoreDraft, saveDraft } from '../lib/composerDraft';
import { openTopic, type TopicHandle } from '../lib/eventStream';
import { chatBlockKey, ChatJournalReconciler } from '../lib/chatJournal';
import { useFollowFoot } from '../lib/followFoot';
import { formatTokens } from '../lib/usage';
import { localTime } from '../lib/time';
import {
  firstLine,
  fileName,
  toolCommand,
  toolFailure,
  toolLabel,
  toolStatusDetail,
} from '../lib/toolPresentation';
import MarkdownView from './MarkdownView.vue';
import AgentUsage from './AgentUsage.vue';
import TransitionProgressStrip from './TransitionProgressStrip.vue';
import ToolContentPreview from './ToolContentPreview.vue';
import ScrollToEndButton from './ScrollToEndButton.vue';

// The Conversation surface for an *ACP* session (`protocol='acp'`): typeset
// dialogue, not chat bubbles. Serif prose for the humans and the agent; the
// machine's apparatus recedes — every run of tool calls folds to one quiet
// activity line (closed by default). During a turn, the status at the
// transcript's tail follows the newest tool through completion.
//
// Its data source is the durable chat journal: it paints the `GET /chat`
// snapshot, then applies the `sessions.chat.stream` SSE tail in place — `block` upserts
// by (turn, seq), `delta` streams into a shadow message/thought, `tool` tracks
// live tool state (feeding the status line), `turn` drives the live-turn state,
// and `queue` carries all durable next-turn inputs.
// The composer posts to `/prompt`; Stop posts `/interrupt`; permission cards
// answer via `/permissions/{id}`; the mode chip drives `/mode`.
const props = withDefaults(
  defineProps<{
    session: Session;
    /** Client-local commands owned by the embedding surface (Chat supplies
     * `/clear`; everything else comes from the ACP agent). */
    localCommands?: AcpCommand[];
    /** Whether the hosting conversation pane is on screen (not hidden by the
     * work-area tab or a docked artifact). Drives scroll restoration. */
    active?: boolean;
  }>(),
  { localCommands: () => [], active: true },
);
const emit = defineEmits<{ command: [name: string, args: string] }>();
const id = computed(() => props.session.id);

// ── The render state the stream feeds ────────────────────────────────────────
const blocks = reactive(new Map<string, ChatBlock>());
const journal = new ChatJournalReconciler(blocks);
const shadows = reactive(
  new Map<string, { turn: number; kind: 'agent_message' | 'thought'; text: string }>(),
);
const liveTools = reactive(new Map<string, SseTool>());
const turnLive = ref(false);
const liveTurnNo = ref<number | null>(null);
const turnStartedAt = ref<number | null>(null);
const lastProgressAt = ref<number | null>(null);
// Optimistic rows exist only while an HTTP send is unresolved. Delivery state
// comes from the durable queue snapshot/SSE, never from the click that initiated
// the request.
const optimistic = ref<{ key: number; text: string }[]>([]);
const pendingInputs = ref<QueuedInputView[]>([]);
let queueRevision = 0;
const editableInput = computed(() =>
  [...pendingInputs.value].reverse().find((input) => input.editable && input.state === 'queued'),
);
function updateBody(text: string, sourceSession: string | null | undefined): string {
  const prefix = sourceSession ? `Update from loom session ${sourceSession}\n` : '';
  return prefix && text.startsWith(prefix) ? text.slice(prefix.length).trimStart() : text;
}
let nextOptimisticKey = 0;
const emptyMetadata = (): AcpMetadata => ({
  commands: [],
  config_options: [],
  modes: [],
  steering_supported: false,
  prompt_queueing_supported: false,
});
const metadata = ref<AcpMetadata>(emptyMetadata());

// `AcpMetadataView`'s three lists are `Vec<serde_json::Value>` in Rust: Loom
// relays the adapter's own command and configuration descriptors without
// interpreting them, so reading one is a decode, and this is the only place
// the composer performs it.
const decodeMetadata = (view: AcpMetadataView): AcpMetadata => ({
  commands: view.commands as AcpCommand[],
  config_options: view.config_options as AcpConfigOption[],
  modes: view.modes as AcpMode[],
  steering_supported: view.steering_supported,
  prompt_queueing_supported: view.prompt_queueing_supported,
});

// The live mode, seeded from the session and advanced by `mode_change` blocks or
// a local set — so the composer chip reads true without a refetch.
const currentMode = ref<string | null>(props.session.current_mode);
const effectiveMode = ref<string | null>(null);
let liveRevision = 0;
let hasLiveSnapshot = false;
watch(
  () => props.session.current_mode,
  (m) => {
    if (m) currentMode.value = m;
  },
);

function applyMetadata(next: AcpMetadata) {
  metadata.value = next;
  // Config options are the state acknowledged or pushed by the adapter. Keep
  // the permissions chip aligned even when the agent changes it unsolicited.
  const mode = next.config_options.find(isModeOption)?.currentValue;
  if (typeof mode === 'string') currentMode.value = mode;
}

function timeOf(value: string | undefined): number | null {
  if (!value) return null;
  const parsed = Date.parse(value);
  return Number.isNaN(parsed) ? null : parsed;
}

function markProgress(at?: string) {
  const next = timeOf(at) ?? Date.now();
  lastProgressAt.value = Math.max(lastProgressAt.value ?? 0, next);
  if (turnStartedAt.value == null) turnStartedAt.value = next;
}

/** Rebuild timing from durable journal timestamps after a reload. The opening
 * user message is the turn start; the newest block is the last server-observed
 * progress. Live deltas/tools advance the latter in real time below. */
function restoreLiveTiming(turn: number | null, preserveObserved = false) {
  if (turn == null) {
    turnStartedAt.value = null;
    lastProgressAt.value = null;
    return;
  }
  const current = [...blocks.values()]
    .filter((block) => block.turn === turn)
    .sort((a, b) => a.seq - b.seq);
  const opening = current.find((block) => block.kind === 'user_message') ?? current[0];
  const restoredStart = timeOf(opening?.created_at) ?? Date.now();
  const restoredProgress =
    current.reduce<number | null>((latest, block) => {
      const at = timeOf(block.created_at);
      return at == null ? latest : Math.max(latest ?? 0, at);
    }, null) ?? restoredStart;
  turnStartedAt.value = preserveObserved
    ? Math.min(turnStartedAt.value ?? restoredStart, restoredStart)
    : restoredStart;
  lastProgressAt.value = preserveObserved
    ? Math.max(lastProgressAt.value ?? restoredProgress, restoredProgress)
    : restoredProgress;
}

type LoadState = 'loading' | 'ready' | 'error';
const state = ref<LoadState>('loading');
const errorMsg = ref('');
const olderCursor = ref<{ turn: number; seq: number } | null>(null);
const loadingOlder = ref(false);
const olderError = ref('');
const refreshError = ref('');
const recovering = ref(false);
const recoveryError = ref('');
const recoveryNotice = ref('');

let loadSeq = 0;
type ChatCursor = { turn: number; seq: number };
function after(a: ChatCursor, b: ChatCursor): boolean {
  return a.turn > b.turn || (a.turn === b.turn && a.seq > b.seq);
}

function newestBlock(): ChatCursor | null {
  let newest: ChatCursor | null = null;
  for (const block of blocks.values()) {
    if (!newest || after(block, newest)) newest = block;
  }
  return newest;
}

// `undefined` means there is no trusted pre-gap snapshot; `null` means the
// journal was known to be empty, so every page written during the gap matters.
let gapAnchor: ChatCursor | null | undefined;
async function load({
  preserve = false,
  bridgeTo,
}: { preserve?: boolean; bridgeTo?: ChatCursor | null } = {}): Promise<
  ChatCursor | null | undefined
> {
  const seq = ++loadSeq;
  const requestId = id.value;
  refreshError.value = '';
  // A fresh load (mount / session switch) re-pins the view to the foot — a chat
  // opens at its newest exchange; a preserved refresh keeps the reader's pin.
  if (!preserve) {
    state.value = 'loading';
    pinned.value = true;
    journal.reset();
    shadows.clear();
    liveTools.clear();
    openFolds.clear();
    olderCursor.value = null;
    olderError.value = '';
    pendingInputs.value = [];
  }
  const journalRevision = journal.beginSnapshot();
  const queueAt = queueRevision;
  const liveAt = liveRevision;
  const needsDialogue = state.value !== 'ready';
  try {
    const snap = await getSessionChat(requestId);
    if (seq !== loadSeq) return;
    const firstTail = snap.blocks[snap.blocks.length - 1] ?? null;
    const accepted = journal.applySnapshot(journalRevision, snap.blocks);
    for (const b of accepted) settleDurableBlock(b);
    if (!hasLiveSnapshot && liveAt === liveRevision) {
      liveTurnNo.value = snap.live_turn;
      turnLive.value = snap.live_turn != null;
      effectiveMode.value = snap.effective_mode ?? null;
    }
    // A queue event received during this request is newer than its snapshot.
    if (queueAt === queueRevision) applyQueue(snap.pending_inputs);
    applyMetadata(snap.metadata ? decodeMetadata(snap.metadata) : emptyMetadata());
    // Keep each response bounded, even when one run of tools spans many pages.
    // Open on dialogue, and on reconnect walk back to the known stream tail.
    let page = snap;
    let hasDialogue = snap.blocks.some(isDialogue);
    while (
      page.older_cursor &&
      ((needsDialogue && !hasDialogue) ||
        bridgeTo === null ||
        (bridgeTo && page.blocks[0] && after(page.blocks[0], bridgeTo)))
    ) {
      const nextRevision = journal.beginSnapshot();
      page = await getSessionChat(requestId, page.older_cursor);
      if (seq !== loadSeq) return;
      journal.applySnapshot(nextRevision, page.blocks);
      hasDialogue ||= page.blocks.some(isDialogue);
    }
    if (needsDialogue) olderCursor.value = page.older_cursor;
    restoreLiveTiming(liveTurnNo.value, preserve || liveAt !== liveRevision);
    state.value = 'ready';
    await nextTick();
    if (seq !== loadSeq) return;
    if (pinned.value) scrollToBottom();
    updateActive();
    return firstTail;
  } catch (e) {
    if (seq !== loadSeq) return;
    const message =
      (e as Error).name === 'TimeoutError'
        ? 'Loading the conversation timed out. Please retry.'
        : ((e as Error).message ?? 'Failed to load conversation');
    if (state.value === 'ready') refreshError.value = message;
    else {
      errorMsg.value = message;
      state.value = 'error';
    }
  }
}

function isDialogue(block: ChatBlock): boolean {
  return (
    (block.kind === 'user_message' || block.kind === 'agent_message') &&
    !!(block.payload as unknown as UserMessagePayload | AgentMessagePayload)?.text?.trim()
  );
}

function retryReconcile() {
  const requestedSeq = loadSeq + 1;
  void load({ preserve: true, bridgeTo: gapAnchor }).then((tail) => {
    if (tail !== undefined && loadSeq === requestedSeq) gapAnchor = undefined;
  });
}

/** Prepend older dialogue while keeping the same prose under the reader's
 * eyes. The live stream continues applying tail blocks during this request. */
async function loadOlder() {
  const cursor = olderCursor.value;
  if (!cursor || loadingOlder.value) return;
  const requestId = id.value;
  const requestLoadSeq = loadSeq;
  loadingOlder.value = true;
  olderError.value = '';
  const journalRevision = journal.beginSnapshot();
  try {
    const olderBlocks: ChatBlock[] = [];
    let before: ChatCursor | null = cursor;
    while (before) {
      const page = await getSessionChat(requestId, before);
      if (requestId !== id.value || requestLoadSeq !== loadSeq) return;
      olderBlocks.push(...page.blocks);
      before = page.older_cursor;
      if (page.blocks.some(isDialogue)) break;
    }
    const root = convScroll.value;
    const oldHeight = root?.scrollHeight ?? 0;
    const oldTop = root?.scrollTop ?? 0;
    journal.applySnapshot(journalRevision, olderBlocks);
    olderCursor.value = before;
    await nextTick();
    if (root) root.scrollTop = oldTop + (root.scrollHeight - oldHeight);
    updateActive();
  } catch (e) {
    if (requestId !== id.value || requestLoadSeq !== loadSeq) return;
    olderError.value = (e as Error).message ?? 'Failed to load earlier conversation';
  } finally {
    loadingOlder.value = false;
  }
}

// ── Stream application ───────────────────────────────────────────────────────
function settleDurableBlock(b: ChatBlock) {
  if (b.turn === liveTurnNo.value) markProgress(b.created_at);
  if (b.kind === 'mode_change') {
    const m = (b.payload as { mode_id?: string }).mode_id;
    if (m) currentMode.value = m;
  } else if (b.kind === 'user_message') {
    const text = (b.payload as unknown as UserMessagePayload).text ?? '';
    const i = optimistic.value.findIndex((o) => o.text === text);
    if (i >= 0) optimistic.value.splice(i, 1);
  }
}

function onBlock(b: ChatBlock) {
  liveRevision++;
  journal.applyStream(b);
  // Only the ordered stream can settle a live buffer. A REST page can contain
  // earlier prose of the same kind and turn while newer chunks are streaming.
  if (b.kind === 'tool_call') {
    const tid = (b.payload as unknown as ToolCallPayload).tool_call_id;
    if (tid) liveTools.delete(tid);
  } else if (b.kind === 'agent_message' || b.kind === 'thought') {
    shadows.delete(`${b.turn}:${b.kind}`);
  }
  settleDurableBlock(b);
  autoFollow();
}

function onDelta(d: SseDelta) {
  liveRevision++;
  turnLive.value = true;
  liveTurnNo.value = d.turn;
  markProgress();
  const k = `${d.turn}:${d.kind}`;
  const cur = shadows.get(k) ?? { turn: d.turn, kind: d.kind, text: '' };
  cur.text += d.text;
  shadows.set(k, cur);
  autoFollow();
}

function onTool(t: SseTool) {
  liveRevision++;
  liveTools.set(t.tool_call_id, t);
  turnLive.value = true;
  liveTurnNo.value = t.turn;
  markProgress();
  autoFollow();
}

function onTurn(ev: SseTurn) {
  liveRevision++;
  if (ev.state === 'started') {
    turnLive.value = true;
    liveTurnNo.value = ev.turn;
    turnStartedAt.value = Date.now();
    lastProgressAt.value = turnStartedAt.value;
    effectiveMode.value = ev.effective_mode ?? null;
    autoFollow();
  } else {
    turnLive.value = false;
    liveTurnNo.value = null;
    turnStartedAt.value = null;
    lastProgressAt.value = null;
    effectiveMode.value = null;
  }
}

function onSnapshot(snapshot: SseSnapshot) {
  hasLiveSnapshot = true;
  liveRevision++;
  shadows.clear();
  liveTools.clear();
  liveTurnNo.value = snapshot.live_turn;
  turnLive.value = snapshot.live_turn != null;
  effectiveMode.value = snapshot.effective_mode;
  for (const delta of snapshot.deltas) {
    shadows.set(`${delta.turn}:${delta.kind}`, { ...delta });
  }
  for (const tool of snapshot.tools) liveTools.set(tool.tool_call_id, tool);
  restoreLiveTiming(snapshot.live_turn);
  autoFollow();
}

function applyQueue(inputs: QueuedInputView[]) {
  pendingInputs.value = inputs;
  const durableTexts = new Set(inputs.filter((input) => input.editable).map((input) => input.text));
  optimistic.value = optimistic.value.filter((input) => !durableTexts.has(input.text));
}

function onQueue(ev: SseQueue) {
  queueRevision++;
  applyQueue(ev.pending_inputs);
  autoFollow();
}

// ── SSE lifecycle (kept-alive discipline) ────────────────────────────────────
let source: TopicHandle | null = null;
function rebindAfterHandoff(event: Event) {
  const handedOffId = (event as CustomEvent<{ id?: string }>).detail?.id;
  if (handedOffId !== id.value) return;
  // A handoff replaces the task behind this session and closes the old
  // broadcast. The topic name is unchanged, so only a reconnect makes the
  // server re-resolve it onto the new task.
  source?.refresh();
}
function openStream() {
  const topic = openTopic(`chat:${id.value}`);
  source = topic;
  // Stored history must not wait for the live agent to accept a subscription.
  // Paint the initial page first, then repair any gap once SSE is subscribed.
  hasLiveSnapshot = false;
  if (gapAnchor === undefined && state.value === 'ready') gapAnchor = newestBlock();
  let initialLoad: Promise<ChatCursor | null | undefined> | null = load({
    preserve: state.value === 'ready',
    bridgeTo: gapAnchor,
  });
  let reconcileAfterInitial = false;
  initialLoad.then((tail) => {
    initialLoad = null;
    if (source !== topic) return;
    if (tail !== undefined) gapAnchor = tail;
    if (reconcileAfterInitial) retryReconcile();
  });
  topic.on('block', (d) => onBlock(d as ChatBlock));
  topic.on('snapshot', (d) => onSnapshot(d as SseSnapshot));
  topic.on('delta', (d) => onDelta(d as SseDelta));
  topic.on('tool', (d) => onTool(d as SseTool));
  topic.on('turn', (d) => onTurn(d as SseTurn));
  topic.on('queue', (d) => onQueue(d as SseQueue));
  topic.on('metadata', (d) => applyMetadata(d as AcpMetadata));
  topic.on('resync', () => {
    topic.refresh();
  });
  // A snapshot taken after subscription repairs the initial or reconnect gap,
  // retaining older pages. Coalesce opens while the first page is in flight so
  // reconnects cannot keep superseding it and prolong the loading state.
  topic.onOpen(() => {
    hasLiveSnapshot = false;
    if (initialLoad) reconcileAfterInitial = true;
    else {
      if (gapAnchor === undefined) gapAnchor = newestBlock();
      retryReconcile();
    }
  });
  // The shared connection may still carry this topic from a previous visit.
  // Rebind so this subscriber receives the current live buffers as well.
  topic.refresh();
}
function closeStream() {
  loadSeq++;
  source?.close();
  source = null;
}

onMounted(() => {
  window.addEventListener('loom:acp-handoff', rebindAfterHandoff);
  openStream();
});
onActivated(() => {
  if (source) return;
  openStream();
});
onDeactivated(closeStream);
onUnmounted(() => {
  window.removeEventListener('loom:acp-handoff', rebindAfterHandoff);
  closeStream();
});
watch(id, () => {
  closeStream();
  gapAnchor = undefined;
  state.value = 'loading';
  openStream();
});
watch(
  () => props.session.agent_kind,
  (runtime, previous) => {
    if (runtime === previous) return;
    // A handoff replaces the task and its broadcast channel without replacing
    // loom's stable session id. Rebind deterministically when the header reloads
    // the new provider; clean SSE EOF is not reported consistently by browsers.
    source?.refresh();
  },
);

// ── Composer ─────────────────────────────────────────────────────────────────
// The draft seeds from browser-local storage so a refresh never eats a
// half-typed message; every later mutation re-saves it there.
const draft = ref(restoreDraft(id.value, draftStorage()));
const composerInput = ref<HTMLTextAreaElement | null>(null);
const sending = ref(false);
const sendingReplacement = ref(false);
const editingQueued = ref(false);
const cancellingAutoSend = ref(false);
const sendError = ref('');
const composerVisible = computed(() => canSend(props.session));
const selectedFiles = ref<string[]>([]);
const attachmentInput = ref<HTMLInputElement | null>(null);
const uploadingAttachment = ref(false);
const pendingAttachments: File[] = [];
let attachmentEpoch = 0;
const settingsOpen = ref(false);
const settingsRoot = ref<HTMLElement | null>(null);
const settingsPanel = ref<HTMLElement | null>(null);
const settingsButton = ref<HTMLButtonElement | null>(null);

async function toggleSettings(event: MouseEvent) {
  if (settingsOpen.value) {
    closeSettings();
    return;
  }
  settingsOpen.value = true;
  if (event.detail !== 0) return;
  await nextTick();
  const first =
    settingsPanel.value?.querySelector<HTMLElement>(
      'select:not(:disabled), input:not(:disabled)',
    ) ?? settingsPanel.value?.querySelector<HTMLElement>('button:not(:disabled)');
  first?.focus();
}

function closeSettings(restoreFocus = true) {
  settingsOpen.value = false;
  if (restoreFocus) void nextTick(() => settingsButton.value?.focus());
}

function onSettingsFocusout(event: FocusEvent) {
  if (event.relatedTarget instanceof Node && !settingsRoot.value?.contains(event.relatedTarget))
    closeSettings(false);
}
onDeactivated(() => closeSettings(false));

function resizeComposer() {
  nextTick(() => {
    const input = composerInput.value;
    if (!input) return;
    input.style.height = 'auto';
    input.style.height = `${Math.min(input.scrollHeight, 256)}px`;
  });
}
// Immediate so a draft restored from storage sizes the textarea at mount,
// not only after the first keystroke.
watch([draft, composerInput], resizeComposer, { immediate: true });
watch(draft, () => saveDraft(id.value, draft.value, draftStorage()));
watch(id, () => {
  // An in-place switch must adopt the destination's saved draft, not clear
  // the slot: writing '' here would ripple through the saver below and
  // delete the new session's stored draft under its key.
  draft.value = restoreDraft(id.value, draftStorage());
  selectedFiles.value = [];
  sendError.value = '';
  settingsOpen.value = false;
  // Abandon any upload owned by the session we just left.
  pendingAttachments.length = 0;
  attachmentEpoch += 1;
  uploadingAttachment.value = false;
});

function removeSelectedFile(path: string) {
  selectedFiles.value = selectedFiles.value.filter((selected) => selected !== path);
}

async function attachFiles(files: File[]) {
  if (!files.length) return;
  pendingAttachments.push(...files);
  // A drop during an in-flight upload joins the queue; the active drain picks
  // it up rather than letting the browser handle the dropped file itself.
  if (uploadingAttachment.value) return;
  const sessionId = id.value;
  const epoch = ++attachmentEpoch;
  uploadingAttachment.value = true;
  sendError.value = '';
  try {
    while (pendingAttachments.length) {
      const file = pendingAttachments.shift()!;
      const uploaded = await uploadSessionScratch(sessionId, file);
      // A session switch mid-upload must not hand one session's files to another.
      if (id.value !== sessionId || epoch !== attachmentEpoch) return;
      if (!selectedFiles.value.includes(uploaded.path)) selectedFiles.value.push(uploaded.path);
    }
    window.dispatchEvent(new CustomEvent('loom:scratch-changed', { detail: { id: sessionId } }));
    resizeComposer();
  } catch (e) {
    if (id.value !== sessionId || epoch !== attachmentEpoch) return;
    pendingAttachments.length = 0;
    sendError.value = (e as Error).message ?? 'Failed to attach file';
  } finally {
    if (epoch === attachmentEpoch) uploadingAttachment.value = false;
  }
}

async function onAttachmentPick(event: Event) {
  const input = event.target as HTMLInputElement;
  const files = Array.from(input.files ?? []);
  input.value = '';
  await attachFiles(files);
}

// The composer accepts a file drop wherever it is, staging the same Scratch
// attachments as the Attach button so both input paths end up in the prompt.
const droppingFiles = ref(false);

function isFileDrag(event: DragEvent): boolean {
  const types = Array.from(event.dataTransfer?.types ?? []);
  // Some browsers omit or misreport DataTransfer.types; the drop payload is
  // the authority, so an empty list still counts as a possible file drag.
  return !types.length || types.includes('Files');
}

function onComposerDragEnter(event: DragEvent) {
  if (isFileDrag(event)) droppingFiles.value = true;
}

function onComposerDragOver(event: DragEvent) {
  if (!isFileDrag(event)) return;
  // Keep accepting the drop during an upload: the file is queued instead of
  // falling through to the browser's own open/navigate handling.
  event.preventDefault();
  if (event.dataTransfer) event.dataTransfer.dropEffect = 'copy';
}

function onComposerDragLeave(event: DragEvent) {
  if (!droppingFiles.value) return;
  // Children fire their own dragleave as the pointer crosses them; only the
  // exit that leaves the composer ends the highlight.
  if (
    event.relatedTarget instanceof Node &&
    (event.currentTarget as Node).contains(event.relatedTarget)
  )
    return;
  droppingFiles.value = false;
}

function onComposerDrop(event: DragEvent) {
  droppingFiles.value = false;
  const files = event.dataTransfer?.files;
  if (!files?.length) return;
  event.preventDefault();
  void attachFiles(Array.from(files));
}

async function submitPrompt() {
  if (
    !draft.value.trim() ||
    sending.value ||
    sendingReplacement.value ||
    editingQueued.value ||
    uploadingAttachment.value
  )
    return;
  const local = localCommand(draft.value);
  if (local) {
    draft.value = '';
    emit('command', local.name, local.args);
    return;
  }
  // Disabling a focused textarea moves focus to the document body. Remember an
  // Enter-key submission so the composer can resume typing after the request;
  // button submits and users who move to another control keep their new focus.
  const restoreComposerFocus = document.activeElement === composerInput.value;
  sending.value = true;
  sendError.value = '';
  recoveryError.value = '';
  recoveryNotice.value = '';
  const text = draft.value;
  draft.value = '';
  const pending = { key: nextOptimisticKey++, text };
  optimistic.value.push(pending);
  autoFollow();
  try {
    await promptSession(id.value, text, [...selectedFiles.value]);
    const index = optimistic.value.findIndex((o) => o.key === pending.key);
    if (index >= 0) optimistic.value.splice(index, 1);
    selectedFiles.value = [];
    // Reconcile against the journal + durable queue that produced the ack. SSE
    // covers other clients; this closes the request/event race for this client.
    await load({ preserve: true });
    autoFollow();
  } catch (e) {
    const index = optimistic.value.findIndex((o) => o.key === pending.key);
    if (index >= 0) optimistic.value.splice(index, 1);
    draft.value = text;
    sendError.value = (e as Error).message ?? 'Failed to send';
  } finally {
    sending.value = false;
    if (
      restoreComposerFocus &&
      (!document.activeElement || document.activeElement === document.body)
    ) {
      await nextTick();
      composerInput.value?.focus();
    }
  }
}

// Local slash commands act on the dashboard without interrupting the agent.
const draftIsLocalCommand = computed(() => localCommand(draft.value) !== null);

async function stopAndSendPrompt() {
  if (
    !draft.value.trim() ||
    draftIsLocalCommand.value ||
    sending.value ||
    sendingReplacement.value ||
    editingQueued.value ||
    uploadingAttachment.value
  )
    return;
  const restoreComposerFocus = document.activeElement === composerInput.value;
  sendingReplacement.value = true;
  sendError.value = '';
  const text = draft.value;
  draft.value = '';
  try {
    await stopAndSendSession(id.value, text, [...selectedFiles.value]);
    selectedFiles.value = [];
    await load({ preserve: true });
    autoFollow();
  } catch (e) {
    draft.value = text;
    sendError.value = (e as Error).message ?? 'Failed to stop and send';
  } finally {
    sendingReplacement.value = false;
    if (
      restoreComposerFocus &&
      (!document.activeElement || document.activeElement === document.body)
    ) {
      await nextTick();
      composerInput.value?.focus();
    }
  }
}

async function forceQueued(deliveryKey?: string) {
  if (sending.value || sendingReplacement.value || editingQueued.value) return;
  sending.value = true;
  sendError.value = '';
  try {
    await forceQueuedSession(id.value, deliveryKey);
    await load({ preserve: true });
    autoFollow();
  } catch (e) {
    sendError.value = (e as Error).message ?? 'Failed to send queued feedback';
  } finally {
    sending.value = false;
  }
}

// Cancelling the deadline keeps the input queued; it just waits for the running
// turn to end instead of interrupting it. The queue SSE carries the durable
// view, so the local edit only bridges until it arrives.
async function cancelAutoSend(deliveryKey: string) {
  if (cancellingAutoSend.value) return;
  cancellingAutoSend.value = true;
  sendError.value = '';
  try {
    await deferQueuedSession(id.value, deliveryKey);
    pendingInputs.value = pendingInputs.value.map((input) =>
      input.delivery_key === deliveryKey ? { ...input, interrupt_at: null } : input,
    );
  } catch (e) {
    sendError.value = (e as Error).message ?? 'Failed to cancel auto-send';
    await load({ preserve: true });
  } finally {
    cancellingAutoSend.value = false;
  }
}

async function editQueued(deliveryKey = editableInput.value?.delivery_key) {
  if (!deliveryKey || sending.value || sendingReplacement.value || editingQueued.value) return;
  editingQueued.value = true;
  sendError.value = '';
  let moved = false;
  try {
    const { text } = await retractQueuedSession(id.value, deliveryKey);
    // A click can race with typing in another tab or in the composer itself.
    // Preserve both pieces of human-authored text instead of overwriting either.
    draft.value = draft.value.trim() ? `${text}\n\n${draft.value}` : text;
    pendingInputs.value = pendingInputs.value.filter((input) => input.delivery_key !== deliveryKey);
    await load({ preserve: true });
    moved = true;
  } catch (e) {
    sendError.value = (e as Error).message ?? 'Failed to edit queued feedback';
    await load({ preserve: true });
  } finally {
    editingQueued.value = false;
  }
  if (moved) {
    // Re-enable before focusing: disabled form controls cannot receive focus.
    await nextTick();
    composerInput.value?.focus();
    composerInput.value?.setSelectionRange(draft.value.length, draft.value.length);
  }
}

// ── Agent-owned slash commands ---------------------------------------------
// The adapter replaces its command catalogue at runtime. Local surface hooks
// win on a duplicate name, then the remainder is
// filtered as the user types. Selecting a command with input leaves a trailing
// space and exposes the adapter's hint in the composer placeholder.
const commands = computed<AcpCommand[]>(() => {
  const seen = new Set<string>();
  const out: AcpCommand[] = [];
  for (const command of [...props.localCommands, ...metadata.value.commands]) {
    if (!command.name || seen.has(command.name)) continue;
    seen.add(command.name);
    out.push(command);
  }
  return out;
});
const slashQuery = computed(() => draft.value.match(/^\/([^\s/]*)$/)?.[1] ?? null);
const commandMatches = computed(() => {
  if (slashQuery.value == null) return [];
  const q = slashQuery.value.toLowerCase();
  return commands.value.filter((command) => command.name.toLowerCase().includes(q)).slice(0, 10);
});
const commandIndex = ref(0);
watch(slashQuery, () => (commandIndex.value = 0));
const activeCommand = computed(() => commandMatches.value[commandIndex.value] ?? null);
const commandHint = computed(() => {
  const match = draft.value.match(/^\/([^\s]+)\s*$/);
  if (!match) return '';
  return commands.value.find((command) => command.name === match[1])?.input?.hint ?? '';
});

// ── Server-backed @file completion ----------------------------------------
// The browser cannot inspect a session worktree. Once the current token starts
// with `@`, ask loom for tracked/unignored paths; a chosen path is also sent as
// an ACP resource_link rather than relying on adapter-specific text parsing.
const fileQuery = computed(() => draft.value.match(/(?:^|[\s|])@([^\s@]*)$/)?.[1] ?? null);
const fileMatches = ref<string[]>([]);
const fileIndex = ref(0);
let fileSearchSeq = 0;
let fileSearchTimer: ReturnType<typeof setTimeout> | null = null;
watch(fileQuery, (query) => {
  fileIndex.value = 0;
  const seq = ++fileSearchSeq;
  if (fileSearchTimer) {
    clearTimeout(fileSearchTimer);
    fileSearchTimer = null;
  }
  if (query == null) {
    fileMatches.value = [];
    return;
  }
  fileSearchTimer = setTimeout(async () => {
    fileSearchTimer = null;
    try {
      const result = await listSessionFiles(id.value, query);
      if (seq === fileSearchSeq) fileMatches.value = result.files;
    } catch {
      if (seq === fileSearchSeq) fileMatches.value = [];
    }
  }, 150);
});
onUnmounted(() => {
  if (fileSearchTimer) clearTimeout(fileSearchTimer);
});
const activeFile = computed(() => fileMatches.value[fileIndex.value] ?? null);

function chooseFile(path: string) {
  // The visible pill owns the attachment. Remove the completion token so a
  // long path does not pollute the prose the agent receives.
  draft.value = draft.value.replace(/@[^\s@]*$/, '').replace(/[ \t]+$/, ' ');
  if (!selectedFiles.value.includes(path)) selectedFiles.value.push(path);
  fileMatches.value = [];
  nextTick(() => composerInput.value?.focus());
}

function chooseCommand(command: AcpCommand) {
  // Keep a trailing space even for argument-less commands. It closes the
  // autocomplete so the next Enter submits instead of selecting forever.
  draft.value = `/${command.name} `;
  nextTick(() => composerInput.value?.focus());
}
function showCommands() {
  settingsOpen.value = false;
  draft.value = '/';
  nextTick(() => composerInput.value?.focus());
}
function localCommand(text: string): { name: string; args: string } | null {
  const match = text.trim().match(/^\/([^\s]+)(?:\s+(.*))?$/s);
  if (!match || !props.localCommands.some((command) => command.name === match[1])) return null;
  return { name: match[1], args: match[2] ?? '' };
}
function onComposerKeydown(e: KeyboardEvent) {
  if (fileMatches.value.length) {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      const d = e.key === 'ArrowDown' ? 1 : -1;
      fileIndex.value = (fileIndex.value + d + fileMatches.value.length) % fileMatches.value.length;
      return;
    }
    if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey)) {
      e.preventDefault();
      if (activeFile.value) chooseFile(activeFile.value);
      return;
    }
  }
  if (commandMatches.value.length) {
    if (e.key === 'ArrowDown' || e.key === 'ArrowUp') {
      e.preventDefault();
      const d = e.key === 'ArrowDown' ? 1 : -1;
      commandIndex.value =
        (commandIndex.value + d + commandMatches.value.length) % commandMatches.value.length;
      return;
    }
    if (e.key === 'Tab' || (e.key === 'Enter' && !e.shiftKey)) {
      e.preventDefault();
      if (activeCommand.value) chooseCommand(activeCommand.value);
      return;
    }
  }
  // Chat-history convention, scoped to the only message that is still
  // editable: ArrowUp in an empty composer retracts unseen queued feedback.
  if (e.key === 'ArrowUp' && draft.value === '' && editableInput.value) {
    e.preventDefault();
    editQueued();
    return;
  }
  if (e.key === 'Enter' && !e.shiftKey) {
    e.preventDefault();
    submitPrompt();
  }
}

const stopping = ref(false);
async function stopTurn() {
  if (stopping.value) return;
  stopping.value = true;
  try {
    await interruptSession(id.value);
  } catch {
    /* the turn may have just ended; the SSE `turn` edge reconciles */
  } finally {
    stopping.value = false;
  }
}

async function recoverRuntime() {
  if (recovering.value) return;
  recovering.value = true;
  recoveryError.value = '';
  recoveryNotice.value = '';
  try {
    await recoverSession(id.value);
    recoveryNotice.value = 'Recovered';
    sendError.value = '';
    // Recovery replaces the task and its broadcast channel behind the stable
    // session id. Re-resolve that channel, then reconcile the durable journal.
    source?.refresh();
    await load({ preserve: true });
  } catch (e) {
    recoveryError.value = (e as Error).message ?? 'Failed to recover the session';
  } finally {
    recovering.value = false;
  }
}

// ── Mode chip ────────────────────────────────────────────────────────────────
// The well-known claude/codex ACP modes, used until the adapter advertises its
// live mode catalogue through the conversation metadata.
const KNOWN_MODES = ['auto', 'default', 'acceptEdits', 'plan', 'bypassPermissions'];
const MODE_LABEL: Record<string, string> = {
  auto: 'auto',
  default: 'default',
  acceptEdits: 'accept edits',
  plan: 'plan',
  bypassPermissions: 'bypass',
};
const modeOptions = computed(() =>
  metadata.value.modes.length ? metadata.value.modes.map((mode) => mode.id) : KNOWN_MODES,
);
const modeLabel = (m: string | null) => {
  if (!m) return 'mode';
  return metadata.value.modes.find((mode) => mode.id === m)?.name ?? MODE_LABEL[m] ?? m;
};
// Mode changes need a live ACP task — `sessions.mode` refuses a dormant row —
// so the control is interactive only for a clean running session, unlike the
// composer (whose send is itself a wake signal).
const modeInteractive = computed(
  () =>
    props.session.status === 'running' && !props.session.transition && modeOptions.value.length > 1,
);
const legacyModeVisible = computed(() => !metadata.value.config_options.some(isModeOption));
async function pickMode(m: string) {
  if (m === currentMode.value) return;
  try {
    await setSessionMode(id.value, m);
    currentMode.value = m;
  } catch (e) {
    sendError.value = (e as Error).message ?? 'Failed to change agent permissions';
  }
}
function onDocClick(event: MouseEvent) {
  if (settingsOpen.value && !settingsRoot.value?.contains(event.target as Node))
    closeSettings(false);
}
function onDocKeydown(event: KeyboardEvent) {
  if (event.key !== 'Escape' || !settingsOpen.value) return;
  event.preventDefault();
  event.stopPropagation();
  closeSettings();
}
onMounted(() => {
  document.addEventListener('click', onDocClick);
  document.addEventListener('keydown', onDocKeydown);
});
onUnmounted(() => {
  document.removeEventListener('click', onDocClick);
  document.removeEventListener('keydown', onDocKeydown);
});

// ── Agent-owned model / reasoning / config controls -------------------------
const configBusy = ref('');
const configOptions = computed(() =>
  metadata.value.config_options
    .filter(
      (option) =>
        (option.type === 'select' && typeof option.currentValue === 'string') ||
        (option.type === 'boolean' && typeof option.currentValue === 'boolean'),
    )
    .sort((a, b) => configRank(a) - configRank(b)),
);
const settingsModel = computed(() => {
  const option = configOptions.value.find(
    (option) => option.category === 'model' || option.id === 'model',
  );
  return option ? configValueLabel(option) : '';
});
const settingsSummary = computed(() =>
  configOptions.value
    .map((option) => `${configName(option)}: ${configValueLabel(option)}`)
    .join(' · '),
);
const settingsFullAccess = computed(
  () =>
    configOptions.value.some(
      (option) => isModeOption(option) && isFullAccess(option.currentValue),
    ) || isFullAccess(currentMode.value),
);
function configRank(option: AcpConfigOption): number {
  if (isModeOption(option)) return 0;
  if (option.category === 'model' || option.id === 'model') return 1;
  if (option.category === 'thought_level' || option.id.includes('reasoning')) return 2;
  return 3;
}
function configName(option: AcpConfigOption): string {
  if (isModeOption(option)) return 'Permissions';
  if (option.category === 'thought_level') return 'Effort';
  return option.name;
}
function configTone(option: AcpConfigOption): string {
  if (!isModeOption(option)) return '';
  return isFullAccess(option.currentValue) ? 'acp-config-danger' : 'acp-config-permission';
}
function configChoices(option: AcpConfigOption): AcpConfigChoice[] {
  const choices = option.options ?? [];
  if (!choices.length) return [];
  if ('value' in choices[0]) return choices as AcpConfigChoice[];
  return (choices as { options: AcpConfigChoice[] }[]).flatMap((group) => group.options ?? []);
}
function configValueLabel(option: AcpConfigOption): string {
  if (typeof option.currentValue === 'boolean') return option.currentValue ? 'On' : 'Off';
  const current = String(option.currentValue);
  return configChoices(option).find((choice) => choice.value === current)?.name ?? current;
}
function selectionAppliesNextTurn(value: unknown): boolean {
  return (
    turnLive.value &&
    effectiveMode.value !== null &&
    typeof value === 'string' &&
    value !== effectiveMode.value
  );
}
function configAppliesNextTurn(option: AcpConfigOption): boolean {
  return isModeOption(option) && selectionAppliesNextTurn(option.currentValue);
}
const permissionModeAppliesNextTurn = computed(() => selectionAppliesNextTurn(currentMode.value));
async function pickConfig(option: AcpConfigOption, event: Event) {
  const control = event.target as HTMLSelectElement | HTMLInputElement;
  const value = control instanceof HTMLInputElement ? control.checked : control.value;
  if (value === option.currentValue || configBusy.value) return;
  const hadFocus = document.activeElement === control;
  configBusy.value = option.id;
  try {
    const response = await setSessionConfigOption(id.value, option.id, value);
    // Clear the write lock before publishing the acknowledged value. Vue can
    // paint that value before this async function's `finally` runs; keeping the
    // lock through that paint makes an immediate change to the next control vanish.
    configBusy.value = '';
    // The response is the full state acknowledged by the agent. This matters
    // when changing one value also changes another control's choices (a model
    // switch can alter its supported reasoning efforts).
    const acknowledged = decodeMetadata(response.metadata);
    metadata.value = acknowledged;
    const mode = acknowledged.config_options.find(isModeOption)?.currentValue;
    if (typeof mode === 'string') currentMode.value = mode;
  } catch (e) {
    sendError.value = (e as Error).message ?? 'Failed to change agent configuration';
    if (control instanceof HTMLSelectElement) control.value = String(option.currentValue);
    if (control instanceof HTMLInputElement) control.checked = Boolean(option.currentValue);
  } finally {
    configBusy.value = '';
    await nextTick();
    // Disabling a native control while saving can move focus to the body.
    // Restore it unless the operator has already moved elsewhere.
    if (
      settingsOpen.value &&
      hadFocus &&
      control.isConnected &&
      document.activeElement === document.body
    )
      control.focus();
  }
}

function isModeOption(option: AcpConfigOption): boolean {
  return option.category === 'mode' || option.id === 'mode';
}
function isFullAccess(value: unknown): boolean {
  return value === 'agent-full-access' || value === 'bypassPermissions';
}

// ── Permission answering ─────────────────────────────────────────────────────
const answering = ref<Set<string>>(new Set());
async function answer(perm: PermissionPayload, optionId: string) {
  if (answering.value.has(perm.request_id)) return;
  answering.value = new Set(answering.value).add(perm.request_id);
  try {
    await answerPermission(id.value, perm.request_id, optionId);
  } catch {
    /* the request may have been cancelled/resolved already */
  } finally {
    const s = new Set(answering.value);
    s.delete(perm.request_id);
    answering.value = s;
  }
}

// ── The render model ─────────────────────────────────────────────────────────
// A stretch of settled reasoning and tool calls is one piece of *activity*.
// Agents frequently alternate a tiny thought with every command; rendering
// those as separate folds turns one investigation into a wall of “thinking”.
// Keep their order in the expanded view, but give the collapsed transcript one
// summary, with failure counts and previews still visible. A live tool
// drives the status line until its terminal block journals into the group.

interface ActivityItem {
  tool: ToolCallPayload;
  failed: boolean;
}
interface ThoughtItem {
  key: string;
  text: string;
}
type ActivityEntry =
  { type: 'thought'; thought: ThoughtItem } | { type: 'tool'; item: ActivityItem };

interface ActivityPreview {
  key: string;
  title: string;
  path?: string;
  content: ToolImageContent | ToolTextContent;
}

type Row =
  | {
      type: 'turnRule';
      key: string;
      turn: number;
      stop: string;
      usage: AcpUsage | null;
      loud: boolean;
      recoverable: boolean;
    }
  | {
      type: 'user';
      key: string;
      anchor: string;
      n: number;
      turn: number;
      time: string;
      text: string;
      steered: boolean;
      deliveryUncertain: boolean;
      sourceSession: string | null;
      sourceChannel: string | null;
      sourceMessage: string | null;
    }
  | {
      type: 'agent';
      key: string;
      time: string;
      text: string;
      streaming: boolean;
      continued: boolean;
    }
  | { type: 'thought'; key: string; text: string; streaming: boolean }
  | {
      type: 'activity';
      key: string;
      entries: ActivityEntry[];
      items: ActivityItem[];
      thoughts: ThoughtItem[];
      failures: number;
      previews: ActivityPreview[];
      turn: number;
    }
  | { type: 'permission'; key: string; perm: PermissionPayload }
  | { type: 'mode'; key: string; mode: string }
  | { type: 'handoff'; key: string; handoff: HandoffPayload };

interface TocItem {
  anchor: string;
  n: number;
  title: string;
}

function titleOf(text: string): string {
  const f = firstLine(text) || '(no text)';
  return f.replace(/^[#>\-*`\s]+/, '').trim() || f;
}
function usageFromPayload(payload: UsagePayload): AcpUsage | null {
  return typeof payload.used === 'number' && typeof payload.size === 'number' && payload.size > 0
    ? { used: payload.used, size: payload.size, cost: payload.cost ?? null }
    : null;
}

// The latest plan block feeds the right rail, not the transcript flow.
const latestPlan = computed<PlanEntry[]>(() => {
  let entries: PlanEntry[] = [];
  let latest: [number, number] = [-1, -1];
  for (const b of blocks.values()) {
    if (b.kind === 'plan' && (b.turn > latest[0] || (b.turn === latest[0] && b.seq > latest[1]))) {
      entries = (b.payload as unknown as PlanPayload).entries ?? entries;
      latest = [b.turn, b.seq];
    }
  }
  return entries;
});
const contextOpen = ref(false);
const CONTEXT_OVERLAY_QUERY = '(max-width: 1023px)';
const contextButton = ref<HTMLButtonElement | null>(null);
const contextRail = ref<HTMLElement | null>(null);

async function toggleContext(event: MouseEvent) {
  if (contextOpen.value) {
    contextOpen.value = false;
    return;
  }
  contextOpen.value = true;
  // Keyboard activation emits a click with detail=0. Move into the disclosure
  // so an immediate Escape is handled there; pointer activation keeps focus on
  // the trigger the user clicked.
  if (event.detail !== 0) return;
  await nextTick();
  const first = contextRail.value?.querySelector<HTMLElement>(
    'button:not(:disabled), a[href], input:not(:disabled), select:not(:disabled), textarea:not(:disabled)',
  );
  (first ?? contextRail.value)?.focus();
}

function closeContext() {
  if (!contextOpen.value) return;
  contextOpen.value = false;
  void nextTick(() => contextButton.value?.focus());
}

// Calls can finish out of order. Use their first frame when available, and
// journal order for older entries without a first_seq.
function latestTool(previous: ToolCallPayload | null, next: ToolCallPayload): ToolCallPayload {
  if (
    previous?.first_seq != null &&
    next.first_seq != null &&
    previous.first_seq > next.first_seq
  ) {
    return previous;
  }
  return next;
}

const model = computed(() => {
  const rows: Row[] = [];
  const toc: TocItem[] = [];

  const sorted = [...blocks.values()].sort((a, b) => a.turn - b.turn || a.seq - b.seq);

  let currentUsage: AcpUsage | null = null;
  let lastTool: ToolCallPayload | null = null;

  let activity: ActivityEntry[] = [];
  let activityKey = '';
  let activityTurn = 0;
  let agentSpoke = false;
  const flushActivity = () => {
    if (!activity.length) return;
    const items = activity.flatMap((entry) => (entry.type === 'tool' ? [entry.item] : []));
    rows.push({
      type: 'activity',
      key: activityKey,
      entries: activity,
      items,
      thoughts: activity.flatMap((entry) => (entry.type === 'thought' ? [entry.thought] : [])),
      failures: items.filter((item) => item.failed).length,
      previews: items.flatMap(({ tool }) => toolPreviews(tool)),
      turn: activityTurn,
    });
    activity = [];
  };

  for (const b of sorted) {
    const k = chatBlockKey(b);
    switch (b.kind) {
      case 'user_message': {
        flushActivity();
        agentSpoke = false;
        const user = b.payload as unknown as UserMessagePayload;
        const steered = user.steered === true;
        const n = b.turn + 1;
        const anchor = steered ? `acp-steer-${b.turn}-${b.seq}` : `acp-turn-${b.turn}`;
        const text = user.text ?? '';
        rows.push({
          type: 'user',
          key: k,
          anchor,
          n,
          turn: b.turn,
          time: localTime(b.created_at),
          text: updateBody(text, user.source_session_id),
          steered,
          deliveryUncertain: user.delivery_uncertain === true,
          sourceSession: user.source_session_id ?? null,
          sourceChannel: user.source_channel_id ?? null,
          sourceMessage: user.source_message_id ?? null,
        });
        if (!steered) toc.push({ anchor, n, title: titleOf(text) });
        break;
      }
      case 'agent_message': {
        const text = (b.payload as unknown as AgentMessagePayload).text ?? '';
        if (!text.trim()) break;
        flushActivity();
        const previous = rows[rows.length - 1];
        if (previous?.type === 'agent') {
          // Metadata updates can split one streamed answer into multiple durable
          // blocks. They are not speaker boundaries, so keep the transcript as
          // one readable response until a user/tool/other visible row intervenes.
          previous.text += text;
          break;
        }
        rows.push({
          type: 'agent',
          key: k,
          time: localTime(b.created_at),
          text,
          streaming: false,
          continued: agentSpoke,
        });
        agentSpoke = true;
        break;
      }
      case 'thought':
        if (!activity.length) {
          activityKey = `act-${k}`;
          activityTurn = b.turn;
        }
        activity.push({
          type: 'thought',
          thought: { key: k, text: (b.payload as unknown as ThoughtPayload).text ?? '' },
        });
        break;
      case 'tool_call': {
        const tool = b.payload as unknown as ToolCallPayload;
        if (b.turn === liveTurnNo.value) lastTool = latestTool(lastTool, tool);
        if (!activity.length) {
          activityKey = `act-${k}`;
          activityTurn = b.turn;
        }
        activity.push({ type: 'tool', item: { tool, failed: tool.status === 'failed' } });
        break;
      }
      case 'permission_request': {
        const perm = b.payload as unknown as PermissionPayload;
        if (perm.outcome?.automatic) break;
        flushActivity();
        rows.push({ type: 'permission', key: k, perm });
        break;
      }
      case 'mode_change':
        flushActivity();
        rows.push({
          type: 'mode',
          key: k,
          mode: (b.payload as { mode_id?: string }).mode_id ?? '',
        });
        break;
      case 'handoff':
        flushActivity();
        agentSpoke = false;
        currentUsage = null;
        rows.push({
          type: 'handoff',
          key: k,
          handoff: b.payload as unknown as HandoffPayload,
        });
        break;
      case 'turn_end': {
        flushActivity();
        agentSpoke = false;
        const stop = (b.payload as unknown as TurnEndPayload).stop_reason ?? 'end_turn';
        rows.push({
          type: 'turnRule',
          key: k,
          turn: b.turn,
          stop,
          usage: currentUsage ? { ...currentUsage } : null,
          loud: stop === 'refusal' || stop === 'error',
          recoverable: false,
        });
        break;
      }
      case 'usage':
        currentUsage = usageFromPayload(b.payload as unknown as UsagePayload);
        break;
      // plan: rendered in the rail rather than inline.
    }
  }
  flushActivity();

  // Recovery is a session action, not a historical action on every failed
  // turn. Offer it only beside the newest completed turn when that latest
  // observed outcome is an error.
  const latestTurnRule = [...rows].reverse().find((row) => row.type === 'turnRule');
  if (latestTurnRule?.type === 'turnRule' && latestTurnRule.stop === 'error') {
    latestTurnRule.recoverable = true;
  }

  // Trailing live prose of the in-flight turn. A streaming thought renders open
  // (its tail visible); a streaming message renders as ordinary prose growing in
  // place. Live tools stay out of the flow — the status line carries them.
  const lt = liveTurnNo.value;
  if (lt != null) {
    const thought = shadows.get(`${lt}:thought`);
    if (thought && thought.text) {
      rows.push({
        type: 'thought',
        key: `shadow-${lt}-thought`,
        text: thought.text,
        streaming: true,
      });
    }
    const msg = shadows.get(`${lt}:agent_message`);
    if (msg && msg.text) {
      const previous = rows[rows.length - 1];
      if (previous?.type === 'agent') {
        previous.text += msg.text;
        previous.streaming = true;
      } else {
        rows.push({
          type: 'agent',
          key: `shadow-${lt}-agent`,
          time: '',
          text: msg.text,
          streaming: true,
          continued: agentSpoke,
        });
      }
    }
  }

  return { rows, toc, usage: currentUsage, lastTool };
});
const hasContext = computed(() => model.value.toc.length > 0 || latestPlan.value.length > 0);
const contextTurn = computed(
  () =>
    (model.value.toc.find((turn) => turn.anchor === activeAnchor.value)?.n ??
      model.value.toc.at(-1)?.n ??
      1) - 1,
);
const contextActivities = computed(() =>
  model.value.rows.filter(
    (row): row is Extract<Row, { type: 'activity' }> =>
      row.type === 'activity' && row.turn === contextTurn.value,
  ),
);
const contextImages = computed(() =>
  contextActivities.value.flatMap((row) =>
    row.previews
      .filter((preview) => preview.content.type === 'image')
      .map((image) => ({
        key: image.key,
        activityKey: row.key,
        kind: 'image' as const,
        label: fileName(image.path, image.title),
      })),
  ),
);
const contextFailures = computed(() =>
  contextActivities.value.flatMap((row) =>
    row.items
      .filter((item) => item.failed)
      .map(({ tool }) => ({
        key: tool.tool_call_id,
        activityKey: row.key,
        kind: 'failure' as const,
        label: toolLabel(tool),
      })),
  ),
);

// The empty conversation, styled on purpose — a fresh session has no journal
// yet, and a bare canvas reads as breakage.
const isEmpty = computed(
  () =>
    state.value === 'ready' &&
    !model.value.rows.length &&
    !optimistic.value.length &&
    !pendingInputs.value.length &&
    !turnLive.value,
);

// ── Live status line ─────────────────────────────────────────────────────────
const turnTools = computed(() =>
  [...liveTools.values()].filter((tool) => tool.turn === liveTurnNo.value),
);
const currentTool = computed(() =>
  turnTools.value.reduce<ToolCallPayload | null>(latestTool, model.value.lastTool),
);
function isActiveTool(tool: ToolCallPayload): boolean {
  return !['completed', 'failed', 'cancelled'].includes(tool.status);
}
const activeToolCount = computed(() => turnTools.value.filter(isActiveTool).length);
const statusDetail = computed(() => (currentTool.value ? toolStatusDetail(currentTool.value) : ''));
const statusLabel = computed(() => {
  const tool = currentTool.value;
  if (tool) {
    switch (tool.status) {
      case 'pending':
        return 'Tool pending';
      case 'completed':
        return 'Tool completed';
      case 'failed':
        return 'Tool failed';
      case 'cancelled':
        return 'Tool cancelled';
      default:
        return 'Tool running';
    }
  }
  const lt = liveTurnNo.value;
  if (shadows.get(`${lt}:agent_message`)?.text) return 'Writing…';
  if (shadows.get(`${lt}:thought`)?.text) return 'Thinking…';
  return 'Working…';
});

// ── Presentational helpers ───────────────────────────────────────────────────
function toolGlyph(kind: string): string {
  return (
    (
      {
        edit: '✎',
        execute: '⌗',
        delete: '✕',
        move: '⇄',
        read: '❏',
        search: '⌕',
        fetch: '⤓',
        think: '✳',
      } as Record<string, string>
    )[kind] ?? '•'
  );
}
// Keep the detailed census inside the disclosure rather than in the conversation.
function activityBreakdown(row: Extract<Row, { type: 'activity' }>): string {
  const counts = new Map<string, number>();
  for (const it of row.items) {
    const kind = it.tool.tool_kind || 'other';
    counts.set(kind, (counts.get(kind) ?? 0) + 1);
  }
  const parts = [...counts.entries()]
    .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
    .map(([kind, c]) => {
      const noun =
        (
          {
            read: 'file read',
            edit: 'file edit',
            execute: 'command',
            search: 'search',
            think: 'review',
          } as Record<string, string>
        )[kind] || 'action';
      return `${c} ${noun}${c === 1 ? '' : noun === 'search' ? 'es' : 's'}`;
    });
  if (row.thoughts.length)
    parts.push(`${row.thoughts.length} reasoning ${row.thoughts.length === 1 ? 'note' : 'notes'}`);
  return parts.join(' · ');
}
function activitySummary(row: Extract<Row, { type: 'activity' }>): string {
  const parts: string[] = [];
  if (row.items.length) {
    parts.push(`${row.items.length} ${row.items.length === 1 ? 'action' : 'actions'}`);
  }
  const previews = row.previews.length;
  if (previews) parts.push(`${previews} ${previews === 1 ? 'preview' : 'previews'}`);
  return parts.join(' · ') || 'Reasoning';
}
// Whether a call carries anything worth expanding.
function hasDetail(t: ToolCallPayload): boolean {
  return (t.content ?? []).some(
    (content) => content.type === 'diff' || (content.type === 'text' && !!content.text),
  );
}
function toolPreviews(tool: ToolCallPayload): ActivityPreview[] {
  const toolId = tool.tool_call_id;
  const images = tool.content.flatMap((content, index) =>
    content.type === 'image'
      ? [
          {
            key: `${toolId}-${index}`,
            content,
            title: toolLabel(tool),
            path: content.uri || tool.locations[0]?.path,
          },
        ]
      : [],
  );
  if (images.length || tool.tool_kind !== 'read' || tool.status !== 'completed') return images;
  // A read's journaled output is the version the agent saw, even if the file
  // has since changed. Only label it with a path when the read identified one file.
  const paths = new Set(tool.locations.map((location) => location.path));
  const path = tool.locations[0]?.path;
  if (!path || paths.size !== 1) return [];
  const text = tool.content
    .flatMap((content) => (content.type === 'text' && content.text.trim() ? [content.text] : []))
    .join('\n');
  return text
    ? [
        {
          key: toolId,
          title: fileName(path, tool.title),
          path,
          content: { type: 'text', text },
        },
      ]
    : [];
}
function toolDetails(t: ToolCallPayload) {
  return t.content.filter((content) => content.type !== 'image');
}
// Execute titles are the command line itself. Keep long commands compact in the
// activity list, but always let the operator disclose the complete command even
// when the call produced no output to use as a detail panel.
function canExpandTool(t: ToolCallPayload): boolean {
  return t.status === 'failed' || !!toolCommand(t) || hasDetail(t);
}
function planGlyph(status: string): string {
  return status === 'completed' ? '✓' : status === 'in_progress' ? '▸' : '○';
}
function planTone(status: string): string {
  return status === 'completed'
    ? 'text-ok'
    : status === 'in_progress'
      ? 'text-agent'
      : 'text-muted';
}
function isAllow(kind: string): boolean {
  return kind.startsWith('allow');
}

// ── Folds ────────────────────────────────────────────────────────────────────
const openFolds = reactive(new Set<string>());
function toggleFold(key: string) {
  if (!openFolds.delete(key)) openFolds.add(key);
}
function toolFoldKey(toolId: string): string {
  return `tool-${toolId}`;
}
function isSoloToolActivity(row: Extract<Row, { type: 'activity' }>): boolean {
  return row.entries.length === 1 && row.items.length === 1;
}
function canExpandActivity(row: Extract<Row, { type: 'activity' }>): boolean {
  return !isSoloToolActivity(row) || canExpandTool(row.items[0].tool);
}
function activityFoldKey(row: Extract<Row, { type: 'activity' }>): string {
  return isSoloToolActivity(row) ? toolFoldKey(row.items[0].tool.tool_call_id) : row.key;
}

// ── Working timer (elapsed + time since observable progress) ─────────────────
const clock = ref(Date.now());
let elapsedTimer: ReturnType<typeof setInterval> | null = null;
watch(turnLive, (live) => {
  if (elapsedTimer) {
    clearInterval(elapsedTimer);
    elapsedTimer = null;
  }
  if (live) {
    clock.value = Date.now();
    elapsedTimer = setInterval(() => (clock.value = Date.now()), 1000);
  }
});
onUnmounted(() => {
  if (elapsedTimer) clearInterval(elapsedTimer);
});
function durationLabel(seconds: number): string {
  const m = Math.floor(seconds / 60);
  const s = seconds % 60;
  return `${m}:${String(s).padStart(2, '0')}`;
}
/** Classify a delivering input by how the adapter takes it. A plain
 * `session/prompt` is the adapter's native queue when it advertises one
 * (Claude), and steering into the live turn when it does not (Antigravity) —
 * the wire method alone cannot tell the two apart. */
type DeliveringClass = 'native-queue' | 'steering' | 'sending';
function deliveringClass(input: QueuedInputView): DeliveringClass {
  if (input.input_method === 'session/prompt' && metadata.value.prompt_queueing_supported) {
    return 'native-queue';
  }
  if (input.input_method === 'session/prompt' || input.input_method === '_session/steering') {
    return 'steering';
  }
  return 'sending';
}
function inputTimeoutLabel(input: QueuedInputView): string {
  if (input.state === 'delivering') {
    switch (deliveringClass(input)) {
      case 'native-queue':
        return 'Waiting for current turn to finish';
      case 'steering':
        return 'Waiting for agent acknowledgement';
      default:
        return 'Starting next turn';
    }
  }
  const deadline = timeOf(input.interrupt_at ?? undefined);
  if (deadline == null) return 'Next turn';
  if (!turnLive.value) return 'Waiting to start';
  const seconds = Math.max(0, Math.ceil((deadline - clock.value) / 1000));
  return seconds > 0 ? `Auto-send in ${durationLabel(seconds)}` : 'Auto-send pending';
}
function secondsSince(timestamp: number | null): number {
  return timestamp == null ? 0 : Math.max(0, Math.floor((clock.value - timestamp) / 1000));
}
const elapsedSeconds = computed(() => secondsSince(turnStartedAt.value));
const progressAgeSeconds = computed(() => secondsSince(lastProgressAt.value));
const elapsedLabel = computed(() => durationLabel(elapsedSeconds.value));
// A quiet turn is not necessarily stuck (the model may be reasoning without
// streaming), so the UI reports the observable fact and lets the operator judge.
const visiblyQuiet = computed(() => progressAgeSeconds.value >= 15);
const progressLabel = computed(() => {
  if (progressAgeSeconds.value < 2) return 'updated just now';
  if (!visiblyQuiet.value) return `updated ${durationLabel(progressAgeSeconds.value)} ago`;
  return `no updates for ${durationLabel(progressAgeSeconds.value)}`;
});

// ── Follow-the-foot scroll (lib/followFoot.ts): pinned-at-the-newest-exchange. ──
const convScroll = ref<HTMLElement | null>(null);
const convBody = ref<HTMLElement | null>(null);
const paneActive = computed(() => props.active !== false);
const { pinned, scrollToBottom, scrollToEnd, autoFollow, trackPin } = useFollowFoot(
  convScroll,
  convBody,
  paneActive,
);
function onScroll() {
  trackPin();
  updateActive();
}
// Activating the floating button unmounts it. Hand focus to the transcript so a
// keyboard reader stays in the conversation instead of falling back to <body>.
function jumpToEnd() {
  scrollToEnd();
  convScroll.value?.focus({ preventScroll: true });
}

// ── Jump-list scroll-spy ─────────────────────────────────────────────────────
const activeAnchor = ref('');
function updateActive() {
  const root = convScroll.value;
  if (!root) return;
  const rootTop = root.getBoundingClientRect().top;
  const anchors = root.querySelectorAll<HTMLElement>('[data-anchor]');
  let current = anchors[0]?.dataset.anchor ?? '';
  for (const el of anchors) {
    if (el.getBoundingClientRect().top - rootTop <= 72) current = el.dataset.anchor ?? current;
    else break;
  }
  if (current) activeAnchor.value = current;
}
watch(
  () => model.value.rows.length,
  () => nextTick(updateActive),
);
async function goTo(anchor: string) {
  activeAnchor.value = anchor;
  if (window.matchMedia(CONTEXT_OVERLAY_QUERY).matches) contextOpen.value = false;
  await nextTick();
  const element = convScroll.value?.querySelector<HTMLElement>(
    `[data-anchor="${CSS.escape(anchor)}"]`,
  );
  element?.scrollIntoView({ behavior: 'smooth', block: 'start' });
  element?.focus({ preventScroll: true });
}

function revealPreview(event: FocusEvent) {
  (event.target as HTMLElement).scrollIntoView({ block: 'nearest', inline: 'nearest' });
}

async function goToActivity(target: {
  key: string;
  activityKey: string;
  kind: 'image' | 'failure';
}) {
  if (target.kind === 'failure') {
    openFolds.add(target.activityKey);
    openFolds.add(toolFoldKey(target.key));
  }
  if (window.matchMedia(CONTEXT_OVERLAY_QUERY).matches) contextOpen.value = false;
  await nextTick();
  const group = convScroll.value?.querySelector<HTMLElement>(
    `[data-activity-anchor="${CSS.escape(target.activityKey)}"]`,
  );
  const key = CSS.escape(target.key);
  const selector =
    target.kind === 'failure' ? `[data-tool-id="${key}"]` : `[data-preview-key="${key}"]`;
  const element = group?.querySelector<HTMLElement>(selector) || group;
  (element?.querySelector<HTMLButtonElement>('button:not(:disabled)') ?? element)?.focus({
    preventScroll: true,
  });
  element?.scrollIntoView({ behavior: 'smooth', block: 'center' });
}
</script>

<template>
  <div class="flex h-full flex-col">
    <p v-if="state === 'loading'" class="text-sm text-muted">Loading conversation…</p>
    <div v-else-if="state === 'error'" class="text-sm text-block" role="alert">
      <p>{{ errorMsg }}</p>
      <button type="button" class="btn-secondary mt-2" @click="load()">Retry</button>
    </div>

    <template v-else>
      <div v-if="refreshError" class="mb-2 text-sm text-block" role="alert">
        {{ refreshError }}
        <button type="button" class="btn-secondary ml-2" @click="retryReconcile">Retry</button>
      </div>
      <div v-if="hasContext" class="mb-1 flex shrink-0 justify-end">
        <button
          ref="contextButton"
          type="button"
          class="btn-secondary min-h-7 px-2 py-0.5 text-xs"
          data-testid="acp-context-toggle"
          :aria-expanded="contextOpen"
          aria-controls="acp-context-rail"
          @click="toggleContext"
        >
          Context
        </button>
      </div>

      <div class="relative flex min-h-0 flex-1 gap-4">
        <!-- The transcript. -->
        <div
          ref="convScroll"
          data-testid="acp-conversation"
          class="acp-scroll min-h-0 flex-1 overflow-auto pb-6 pr-1"
          tabindex="-1"
          @scroll.passive="onScroll"
        >
          <div ref="convBody">
            <!-- A fresh session: say so, instead of a blank canvas. -->
            <div v-if="isEmpty" class="acp-empty" data-testid="acp-empty">
              <p class="acp-empty-lede">No conversation yet</p>
              <p class="acp-empty-hint">
                {{
                  composerVisible
                    ? 'The transcript appears when the agent takes its first turn — or start one with a message below.'
                    : 'The transcript appears when the agent takes its first turn.'
                }}
              </p>
            </div>

            <div v-if="olderCursor" class="mb-4 flex justify-center">
              <div class="text-center">
                <button
                  type="button"
                  class="btn-secondary px-3 py-1 text-xs"
                  :disabled="loadingOlder"
                  data-testid="acp-load-older"
                  @click="loadOlder"
                >
                  {{ loadingOlder ? 'Loading earlier conversation…' : 'Load earlier conversation' }}
                </button>
                <p v-if="olderError" class="mt-2 text-xs text-block">{{ olderError }}</p>
              </div>
            </div>

            <template v-for="row in model.rows" :key="row.key">
              <!-- Turn rule — dashed hairline between turns. -->
              <div
                v-if="row.type === 'turnRule'"
                class="acp-turn-rule"
                :class="{ loud: row.loud, error: row.stop === 'error' }"
                data-testid="acp-turn-rule"
                :role="row.recoverable ? 'alert' : undefined"
              >
                <span
                  >turn {{ row.turn + 1 }} · {{ row.stop
                  }}<template v-if="row.usage">
                    · {{ formatTokens(row.usage.used) }} /
                    {{ formatTokens(row.usage.size) }} context</template
                  ></span
                >
                <template v-if="row.recoverable">
                  <span aria-hidden="true">·</span>
                  <button
                    type="button"
                    class="acp-recover-action"
                    data-testid="acp-recover"
                    :disabled="recovering || !!recoveryNotice"
                    @click="recoverRuntime"
                  >
                    {{ recovering ? 'Recovering…' : recoveryNotice || 'Recover' }}
                  </button>
                  <span
                    v-if="recoveryError"
                    class="acp-recover-error"
                    data-testid="acp-recover-error"
                    >{{ recoveryError }}</span
                  >
                </template>
              </div>

              <!-- YOU — the human turn. -->
              <section
                v-else-if="row.type === 'user'"
                :id="row.anchor"
                :data-anchor="row.anchor"
                tabindex="-1"
                class="acp-speaker"
              >
                <header class="acp-rule">
                  <RouterLink
                    v-if="row.sourceSession"
                    :to="`/s/${row.sourceSession}`"
                    class="acp-label text-accent"
                  >
                    Update from loom session {{ row.sourceSession }}
                  </RouterLink>
                  <span v-else class="acp-label text-accent">{{
                    row.sourceChannel ? 'Channel update' : 'You'
                  }}</span>
                  <RouterLink
                    v-if="row.sourceChannel"
                    :to="`/channels/${row.sourceChannel}#${row.sourceMessage}`"
                    class="acp-prompt-action"
                    >Open source</RouterLink
                  >
                  <span v-if="row.steered" class="acp-prompt-state" data-testid="acp-steered">{{
                    row.deliveryUncertain ? 'delivery unconfirmed' : `steered turn ${row.turn + 1}`
                  }}</span>
                  <span class="acp-time">{{ row.time }}</span>
                </header>
                <MarkdownView :id="id" path="" :work-dir="session.work_dir" :source="row.text" />
              </section>

              <!-- AGENT — the model's prose. -->
              <section
                v-else-if="row.type === 'agent'"
                class="acp-speaker"
                :class="{ 'acp-speaker-continued': row.continued }"
                aria-label="Agent update"
              >
                <header v-if="!row.continued" class="acp-rule">
                  <span class="acp-label">Agent</span>
                  <span v-if="row.time" class="acp-time">{{ row.time }}</span>
                </header>
                <MarkdownView :id="id" path="" :work-dir="session.work_dir" :source="row.text" />
              </section>

              <!-- Only a live thought remains a standalone row; settled thoughts
                 are folded into the surrounding activity run below. -->
              <div v-else-if="row.type === 'thought'" class="acp-thought" data-testid="acp-thought">
                <div class="acp-thought-live-clip">
                  <p class="acp-thought-body">{{ row.text }}</p>
                </div>
              </div>

              <!-- Apparatus: one folded activity line per continuous run of
                 settled thinking and tool calls. -->
              <div
                v-else-if="row.type === 'activity'"
                class="acp-activity"
                :class="{ 'acp-activity-error': isSoloToolActivity(row) && row.failures > 0 }"
                :data-activity-anchor="row.key"
                tabindex="-1"
                data-testid="acp-activity"
              >
                <button
                  type="button"
                  class="acp-fold-head"
                  data-testid="acp-activity-head"
                  :disabled="!canExpandActivity(row)"
                  :aria-expanded="
                    canExpandActivity(row) ? openFolds.has(activityFoldKey(row)) : undefined
                  "
                  @click="toggleFold(activityFoldKey(row))"
                >
                  <span
                    v-if="canExpandActivity(row)"
                    class="chev"
                    :class="{ open: openFolds.has(activityFoldKey(row)) }"
                    >▸</span
                  >
                  <span v-if="isSoloToolActivity(row)" class="acp-activity-solo">
                    <span class="acp-tool-glyph" aria-hidden="true">{{
                      toolGlyph(row.items[0].tool.tool_kind)
                    }}</span>
                    <span
                      class="acp-activity-title truncate"
                      :title="row.items[0].tool.title"
                      data-testid="acp-activity-title"
                      >{{ toolLabel(row.items[0].tool) }}</span
                    >
                  </span>
                  <span v-else>{{ activitySummary(row) }}</span>
                  <span
                    v-if="row.failures"
                    class="acp-activity-failbadge"
                    data-testid="acp-activity-failed"
                    >{{ row.failures }} failed</span
                  >
                </button>
                <div
                  v-if="row.previews.length"
                  class="acp-activity-previews"
                  @focusin="revealPreview"
                >
                  <div
                    v-for="preview in row.previews"
                    :key="preview.key"
                    :data-preview-key="preview.key"
                  >
                    <ToolContentPreview
                      :content="preview.content"
                      :title="preview.title"
                      :file-path="preview.path"
                      thumbnail
                    />
                  </div>
                </div>
                <div
                  v-if="
                    isSoloToolActivity(row) &&
                    canExpandTool(row.items[0].tool) &&
                    openFolds.has(activityFoldKey(row))
                  "
                  class="acp-detail acp-detail-solo"
                  data-testid="acp-detail"
                >
                  <p
                    v-if="row.items[0].failed"
                    class="acp-tool-error"
                    data-testid="acp-tool-failure"
                  >
                    {{ toolFailure(row.items[0].tool) }}
                  </p>
                  <div v-if="toolCommand(row.items[0].tool)" class="acp-command-detail">
                    <h3>Command</h3>
                    <ToolContentPreview
                      :content="{ type: 'text', text: toolCommand(row.items[0].tool)! }"
                      :title="toolLabel(row.items[0].tool)"
                      text-label="command"
                    />
                  </div>
                  <ToolContentPreview
                    v-for="(content, index) in toolDetails(row.items[0].tool)"
                    :key="index"
                    :content="content"
                    :title="toolLabel(row.items[0].tool)"
                  />
                </div>
                <div v-else-if="!isSoloToolActivity(row) && openFolds.has(row.key)">
                  <p class="acp-activity-breakdown">
                    {{ activityBreakdown(row) }}
                  </p>
                  <ul class="acp-activity-list">
                    <li
                      v-for="entry in row.entries"
                      :key="
                        entry.type === 'thought' ? entry.thought.key : entry.item.tool.tool_call_id
                      "
                      :data-testid="entry.type === 'tool' ? 'acp-activity-item' : undefined"
                      :data-tool-id="
                        entry.type === 'tool' ? entry.item.tool.tool_call_id : undefined
                      "
                      :class="{ 'acp-activity-error': entry.type === 'tool' && entry.item.failed }"
                      tabindex="-1"
                    >
                      <template v-if="entry.type === 'thought'">
                        <p class="acp-activity-thought" data-testid="acp-activity-thought">
                          {{ entry.thought.text }}
                        </p>
                      </template>
                      <template v-else>
                        <button
                          type="button"
                          class="acp-activity-line"
                          :disabled="!canExpandTool(entry.item.tool)"
                          :aria-expanded="
                            canExpandTool(entry.item.tool)
                              ? openFolds.has(toolFoldKey(entry.item.tool.tool_call_id))
                              : undefined
                          "
                          @click="toggleFold(toolFoldKey(entry.item.tool.tool_call_id))"
                        >
                          <span class="acp-tool-glyph" aria-hidden="true">{{
                            toolGlyph(entry.item.tool.tool_kind)
                          }}</span>
                          <span
                            class="acp-activity-title truncate"
                            :title="entry.item.tool.title"
                            data-testid="acp-activity-title"
                            >{{ toolLabel(entry.item.tool) }}</span
                          >
                          <span v-if="entry.item.failed" class="acp-activity-status text-block"
                            >failed</span
                          >
                          <span
                            v-if="canExpandTool(entry.item.tool)"
                            class="chev sm"
                            :class="{
                              open: openFolds.has(toolFoldKey(entry.item.tool.tool_call_id)),
                            }"
                            >▸</span
                          >
                        </button>
                        <div
                          v-if="
                            canExpandTool(entry.item.tool) &&
                            openFolds.has(toolFoldKey(entry.item.tool.tool_call_id))
                          "
                          class="acp-detail"
                          data-testid="acp-detail"
                        >
                          <p
                            v-if="entry.item.failed"
                            class="acp-tool-error"
                            data-testid="acp-tool-failure"
                          >
                            {{ toolFailure(entry.item.tool) }}
                          </p>
                          <div v-if="toolCommand(entry.item.tool)" class="acp-command-detail">
                            <h3>Command</h3>
                            <ToolContentPreview
                              :content="{ type: 'text', text: toolCommand(entry.item.tool)! }"
                              :title="toolLabel(entry.item.tool)"
                              text-label="command"
                            />
                          </div>
                          <ToolContentPreview
                            v-for="(content, index) in toolDetails(entry.item.tool)"
                            :key="index"
                            :content="content"
                            :title="toolLabel(entry.item.tool)"
                          />
                        </div>
                      </template>
                    </li>
                  </ul>
                </div>
              </div>

              <!-- Permission — the one interactive block. -->
              <div
                v-else-if="row.type === 'permission'"
                class="acp-perm"
                data-testid="acp-permission"
              >
                <div class="acp-perm-label">Permission</div>
                <p class="acp-perm-title">{{ row.perm.title }}</p>
                <div
                  v-if="row.perm.outcome"
                  class="acp-perm-receipt"
                  data-testid="acp-permission-receipt"
                >
                  {{ row.perm.outcome.cancelled ? 'cancelled' : row.perm.outcome.option_id }} ·
                  {{ localTime(row.perm.outcome.at) }}
                </div>
                <div v-else class="acp-perm-options">
                  <button
                    v-for="opt in row.perm.options"
                    :key="opt.option_id"
                    type="button"
                    :class="isAllow(opt.kind) ? 'btn-primary' : 'btn-secondary'"
                    class="px-2.5 py-1 text-xs"
                    :disabled="answering.has(row.perm.request_id)"
                    data-testid="acp-permission-option"
                    @click="answer(row.perm, opt.option_id)"
                  >
                    {{ opt.name }}
                  </button>
                </div>
              </div>

              <!-- Mode change — a quiet centred marker. -->
              <div v-else-if="row.type === 'mode'" class="acp-mode-note">
                mode → {{ modeLabel(row.mode) }}
              </div>

              <!-- Provider boundary — the injected bootstrap stays hidden; this
                 compact receipt is the honest journal provenance. -->
              <div
                v-else-if="row.type === 'handoff'"
                class="acp-mode-note"
                data-testid="acp-handoff"
              >
                handoff · {{ row.handoff.from }} → {{ row.handoff.to
                }}<template v-if="row.handoff.model"> · {{ row.handoff.model }}</template>
              </div>
            </template>

            <section
              v-for="input in pendingInputs"
              :key="input.delivery_key"
              class="acp-speaker"
              :data-testid="input.editable ? 'acp-pending' : 'acp-session-update'"
            >
              <header class="acp-rule">
                <RouterLink
                  v-if="input.source_session_id"
                  :to="`/s/${input.source_session_id}`"
                  class="acp-label text-accent"
                >
                  Update from loom session {{ input.source_session_id }}
                </RouterLink>
                <span v-else class="acp-label text-accent">{{
                  input.editable ? 'You' : 'Channel update'
                }}</span>
                <span
                  class="acp-prompt-state"
                  :data-testid="input.editable ? 'acp-queued' : undefined"
                >
                  {{
                    input.state === 'delivering'
                      ? deliveringClass(input) === 'native-queue'
                        ? 'queueing in agent'
                        : deliveringClass(input) === 'steering'
                          ? 'steering'
                          : 'sending'
                      : input.editable
                        ? 'queued · agent hasn’t seen this yet'
                        : 'queued'
                  }}
                </span>
                <span class="acp-update-timeout" data-testid="acp-update-timeout">
                  {{ inputTimeoutLabel(input) }}
                </span>
                <button
                  v-if="input.state === 'queued' && turnLive && input.interrupt_at"
                  type="button"
                  class="acp-prompt-action"
                  data-testid="acp-cancel-auto-send"
                  :disabled="cancellingAutoSend"
                  title="Keep this queued until the running turn ends instead of interrupting it automatically"
                  @click="cancelAutoSend(input.delivery_key)"
                >
                  {{ cancellingAutoSend ? 'Cancelling…' : 'Cancel auto-send' }}
                </button>
                <RouterLink
                  v-if="input.source_channel_id"
                  :to="`/channels/${input.source_channel_id}#${input.source_message_id}`"
                  class="acp-prompt-action"
                  >Open source</RouterLink
                >
                <span class="acp-prompt-actions">
                  <button
                    v-if="input.editable && input.state === 'queued'"
                    type="button"
                    class="acp-prompt-action"
                    data-testid="acp-edit-queued"
                    :disabled="sending || sendingReplacement || editingQueued"
                    title="Move this unseen feedback back into the editor (ArrowUp from an empty editor)"
                    @click="editQueued(input.delivery_key)"
                  >
                    {{ editingQueued ? 'Moving…' : 'Edit' }}
                  </button>
                  <button
                    v-if="input.state === 'queued'"
                    type="button"
                    class="acp-prompt-action"
                    :data-testid="input.editable ? 'acp-force-queued' : 'acp-force-update'"
                    :disabled="sending || sendingReplacement || editingQueued"
                    :title="
                      turnLive
                        ? 'Stop the running turn and send this queued input as the next turn'
                        : 'Start a new turn with this queued input'
                    "
                    @click="forceQueued(input.delivery_key)"
                  >
                    {{ turnLive ? 'Stop & send' : 'Send now' }}
                  </button>
                </span>
              </header>
              <MarkdownView
                :id="id"
                path=""
                :work-dir="session.work_dir"
                :source="updateBody(input.text, input.source_session_id)"
              />
            </section>

            <!-- A local send remains unclassified only until the server answers. -->
            <section
              v-for="o in optimistic"
              :key="`opt-${o.key}`"
              class="acp-speaker"
              data-testid="acp-optimistic"
            >
              <header class="acp-rule">
                <span class="acp-label text-accent">You</span>
                <span class="acp-prompt-state" role="status">sending · waiting for Loom</span>
              </header>
              <MarkdownView :id="id" path="" :work-dir="session.work_dir" :source="o.text" />
            </section>

            <!-- Live status — what the agent is doing right now, at the tail. -->
            <div
              v-if="turnLive"
              class="acp-status"
              data-testid="acp-working"
              title="Update age measures visible agent output and tool activity; silence alone does not prove the agent is stuck."
            >
              <div class="acp-status-activity" role="status">
                <span
                  class="acp-live-label"
                  :class="{ 'text-block': currentTool?.status === 'failed' }"
                  >{{ statusLabel }}</span
                >
                <span
                  v-if="statusDetail"
                  class="acp-live-detail"
                  :class="{ 'font-mono': currentTool?.tool_kind === 'execute' }"
                  :title="statusDetail"
                  data-testid="acp-status-detail"
                  >{{ statusDetail }}</span
                >
              </div>
              <div class="acp-status-meta">
                <template
                  v-if="
                    activeToolCount > 1 ||
                    (activeToolCount === 1 && currentTool && !isActiveTool(currentTool))
                  "
                  >{{ activeToolCount }} {{ activeToolCount === 1 ? 'tool' : 'tools' }} active · </template
                >turn {{ (liveTurnNo ?? 0) + 1 }} · {{ elapsedLabel }} elapsed · {{ progressLabel }}
              </div>
            </div>
          </div>
          <ScrollToEndButton :visible="!pinned" @click="jumpToEnd" />
        </div>

        <!-- Optional context: turns, images, failures, and the current plan. -->
        <nav
          v-if="contextOpen && hasContext"
          id="acp-context-rail"
          ref="contextRail"
          class="absolute inset-y-0 right-0 z-20 flex w-[min(18rem,85%)] shrink-0 flex-col overflow-auto border-l border-line bg-surface px-3 py-2 shadow-lg lg:static lg:w-56 lg:bg-transparent lg:py-0 lg:pr-0 lg:shadow-none"
          data-testid="acp-rail"
          aria-label="Conversation context"
          tabindex="-1"
          @keydown.esc.stop.prevent="closeContext"
        >
          <template v-if="model.toc.length">
            <p class="acp-rail-head">Turns</p>
            <ul class="mb-4 space-y-0.5" data-testid="acp-turns">
              <li v-for="t in model.toc" :key="t.anchor">
                <button
                  type="button"
                  class="acp-toc-item"
                  :data-active="activeAnchor === t.anchor"
                  @click="goTo(t.anchor)"
                >
                  <span class="acp-toc-num">{{ t.n }}</span>
                  <span class="truncate">{{ t.title }}</span>
                </button>
              </li>
            </ul>
          </template>

          <template v-if="contextImages.length">
            <p class="acp-rail-head">Images · turn {{ contextTurn + 1 }}</p>
            <ul class="mb-4 space-y-0.5" data-testid="acp-context-images">
              <li v-for="image in contextImages" :key="image.key">
                <button
                  type="button"
                  class="acp-toc-item"
                  :title="image.label"
                  @click="goToActivity(image)"
                >
                  <span class="truncate">{{ image.label }}</span>
                </button>
              </li>
            </ul>
          </template>
          <template v-if="contextFailures.length">
            <p class="acp-rail-head">Failed actions · turn {{ contextTurn + 1 }}</p>
            <ul class="mb-4 space-y-0.5" data-testid="acp-context-failures">
              <li v-for="failure in contextFailures" :key="failure.key">
                <button type="button" class="acp-toc-item" @click="goToActivity(failure)">
                  <span class="text-block">{{ failure.label }}</span>
                </button>
              </li>
            </ul>
          </template>
          <template v-if="latestPlan.length">
            <p class="acp-rail-head">Plan</p>
            <ul class="space-y-1" data-testid="acp-plan">
              <li v-for="(e, i) in latestPlan" :key="i" class="acp-plan-item">
                <span class="acp-plan-glyph" :class="planTone(e.status)">{{
                  planGlyph(e.status)
                }}</span>
                <span class="text-muted">{{ e.content }}</span>
              </li>
            </ul>
          </template>
        </nav>
      </div>
    </template>

    <TransitionProgressStrip :session="session" />

    <!-- Composer. -->
    <form
      v-if="composerVisible"
      class="acp-composer"
      :class="{ 'acp-composer--drop': droppingFiles }"
      data-testid="acp-composer"
      @submit.prevent="submitPrompt()"
      @dragenter="onComposerDragEnter"
      @dragover="onComposerDragOver"
      @dragleave="onComposerDragLeave"
      @drop="onComposerDrop"
    >
      <div v-if="droppingFiles" class="acp-composer-drop" aria-hidden="true">
        Drop files to attach
      </div>
      <p
        v-if="sendError"
        class="acp-composer-error text-xs text-block"
        data-testid="acp-composer-error"
      >
        {{ sendError }}
      </p>
      <textarea
        ref="composerInput"
        v-model="draft"
        rows="2"
        :disabled="sending || sendingReplacement || editingQueued"
        :placeholder="commandHint || 'Message the agent…'"
        autocomplete="off"
        data-testid="acp-composer-input"
        class="acp-input"
        @keydown="onComposerKeydown"
      ></textarea>
      <ul v-if="selectedFiles.length" class="acp-attachments" data-testid="acp-attachments">
        <li
          v-for="path in selectedFiles"
          :key="path"
          class="acp-attachment-pill"
          data-testid="acp-attachment-pill"
        >
          <svg
            width="13"
            height="13"
            viewBox="0 0 24 24"
            fill="none"
            stroke="currentColor"
            stroke-width="1.7"
            aria-hidden="true"
          >
            <path d="M14 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V8z" />
            <path d="M14 2v6h6" />
          </svg>
          <span class="truncate">{{ path }}</span>
          <button
            type="button"
            :aria-label="`Remove ${path}`"
            :title="`Remove ${path}`"
            @click="removeSelectedFile(path)"
          >
            ×
          </button>
        </li>
      </ul>
      <ul
        v-if="fileMatches.length"
        class="acp-command-menu"
        data-testid="acp-file-menu"
        role="listbox"
        aria-label="Worktree files"
      >
        <li v-for="(path, index) in fileMatches" :key="path">
          <button
            type="button"
            class="acp-command-item"
            :data-active="index === fileIndex"
            :aria-selected="index === fileIndex"
            role="option"
            @click="chooseFile(path)"
          >
            <code>@{{ path }}</code>
          </button>
        </li>
      </ul>
      <ul
        v-if="commandMatches.length"
        class="acp-command-menu"
        data-testid="acp-command-menu"
        role="listbox"
        aria-label="Agent commands"
      >
        <li v-for="(command, index) in commandMatches" :key="command.name">
          <button
            type="button"
            class="acp-command-item"
            :data-active="index === commandIndex"
            :aria-selected="index === commandIndex"
            role="option"
            @click="chooseCommand(command)"
          >
            <code>/{{ command.name }}</code>
            <span>{{ command.description }}</span>
            <kbd v-if="command.input?.hint">{{ command.input.hint }}</kbd>
          </button>
        </li>
      </ul>
      <div class="acp-composer-actions">
        <!-- Attachments and agent settings stay beside the send controls. -->
        <div class="acp-composer-left">
          <button
            type="button"
            class="acp-attach-button"
            data-testid="acp-composer-attach"
            :disabled="uploadingAttachment"
            :title="uploadingAttachment ? 'Attaching…' : 'Attach files'"
            :aria-label="uploadingAttachment ? 'Attaching files' : 'Attach files'"
            @click="attachmentInput?.click()"
          >
            <svg
              width="15"
              height="15"
              viewBox="0 0 24 24"
              fill="none"
              stroke="currentColor"
              stroke-width="1.7"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path
                d="m21.4 11-9.2 9.2a6 6 0 0 1-8.5-8.5l8.6-8.6A4 4 0 1 1 18 8.8l-8.6 8.6a2 2 0 1 1-2.8-2.8l8.5-8.5"
              />
            </svg>
            <span>{{ uploadingAttachment ? 'Attaching…' : 'Attach' }}</span>
          </button>
          <input
            ref="attachmentInput"
            type="file"
            multiple
            class="hidden"
            data-testid="acp-composer-file-input"
            @change="onAttachmentPick"
          />
          <div ref="settingsRoot" class="acp-settings-wrap" @focusout="onSettingsFocusout">
            <button
              ref="settingsButton"
              type="button"
              class="acp-settings-button"
              data-testid="acp-settings-toggle"
              :aria-expanded="settingsOpen"
              :aria-controls="'acp-settings-' + id"
              aria-label="Agent settings"
              :title="settingsSummary"
              @click="toggleSettings"
            >
              Settings
              <span v-if="settingsModel" class="acp-settings-current">{{ settingsModel }}</span>
              <span v-if="settingsFullAccess" class="text-block">Full access</span>
              <span v-if="permissionModeAppliesNextTurn" class="text-attn">next turn</span>
              <span aria-hidden="true">▾</span>
            </button>
            <section
              v-if="settingsOpen"
              :id="'acp-settings-' + id"
              ref="settingsPanel"
              class="acp-settings-panel"
              data-testid="acp-settings-panel"
              role="dialog"
              aria-label="Agent settings"
            >
              <header class="acp-settings-heading">
                <span>Agent settings</span>
                <button type="button" aria-label="Close agent settings" @click="closeSettings()">
                  ×
                </button>
              </header>
              <label
                v-for="option in configOptions"
                :key="option.id"
                class="acp-setting-row"
                :class="configTone(option)"
                :data-testid="'acp-config-' + option.id"
              >
                <span>
                  {{ configName(option) }}
                  <small v-if="configAppliesNextTurn(option)" class="text-attn">next turn</small>
                </span>
                <select
                  v-if="option.type === 'select'"
                  :value="option.currentValue"
                  :aria-label="configName(option)"
                  :disabled="configBusy !== ''"
                  :title="option.description ?? option.name"
                  @change="pickConfig(option, $event)"
                >
                  <option
                    v-for="choice in configChoices(option)"
                    :key="choice.value"
                    :value="choice.value"
                  >
                    {{ choice.name }}
                  </option>
                </select>
                <span v-else class="acp-setting-toggle">
                  {{ option.currentValue ? 'On' : 'Off' }}
                  <input
                    type="checkbox"
                    :checked="Boolean(option.currentValue)"
                    :aria-label="configName(option)"
                    :disabled="configBusy !== ''"
                    @change="pickConfig(option, $event)"
                  />
                </span>
              </label>
              <label v-if="legacyModeVisible" class="acp-setting-row" data-testid="acp-mode-chip">
                <span
                  >Permissions
                  <small v-if="permissionModeAppliesNextTurn" class="text-attn"
                    >next turn</small
                  ></span
                >
                <select
                  :value="currentMode ?? ''"
                  :disabled="!modeInteractive"
                  aria-label="Permissions"
                  @change="pickMode(($event.target as HTMLSelectElement).value)"
                >
                  <option v-if="!currentMode" value="" disabled>Unknown</option>
                  <option v-for="mode in modeOptions" :key="mode" :value="mode">
                    {{ modeLabel(mode) }}
                  </option>
                </select>
              </label>
              <footer class="acp-settings-footer">
                <AgentUsage v-if="model.usage" :usage="model.usage" />
                <button
                  v-if="commands.length"
                  type="button"
                  class="acp-slash-hint"
                  data-testid="acp-command-hint"
                  @click="showCommands"
                >
                  Browse {{ commands.length }} commands
                </button>
              </footer>
            </section>
          </div>
        </div>
        <div class="acp-composer-right">
          <AgentUsage v-if="model.usage" :usage="model.usage" />
          <span class="acp-send-hint">Enter to send · Shift+Enter for a new line</span>
          <button
            v-if="turnLive"
            type="button"
            class="btn-secondary px-3 py-1 text-xs"
            data-testid="acp-composer-stop"
            :disabled="stopping"
            @click="stopTurn"
          >
            Stop
          </button>
          <button
            v-if="turnLive"
            type="button"
            class="btn-secondary px-3 py-1 text-xs"
            data-testid="acp-composer-stop-send"
            :disabled="
              sending ||
              sendingReplacement ||
              editingQueued ||
              uploadingAttachment ||
              !draft.trim() ||
              draftIsLocalCommand
            "
            :title="
              draftIsLocalCommand
                ? 'Local commands run without interrupting the agent'
                : 'Stop the running turn and send this message as a new turn'
            "
            @click="stopAndSendPrompt"
          >
            {{ sendingReplacement ? 'Sending…' : 'Stop & send' }}
          </button>
          <button
            type="submit"
            class="btn-primary px-3 py-1 text-sm"
            data-testid="acp-composer-send"
            title="Enter to send · Shift+Enter for a new line"
            :disabled="
              sending || sendingReplacement || editingQueued || uploadingAttachment || !draft.trim()
            "
          >
            {{ sending ? 'Sending…' : 'Send' }}
          </button>
        </div>
      </div>
    </form>
  </div>
</template>

<style scoped>
/* Flatten MarkdownView's card into tight, left-aligned serif prose on the
   canvas — the transcript reads as printed dialogue, not stacked cards. The
   denser chat rhythm (leading, block gaps, list indents) is the shared
   `chat-prose` layer in markdown.css; only this surface's geometry lives here. */
.acp-scroll :deep(div:has(> .markdown-body)) {
  background: transparent;
  overflow: visible;
}
.acp-scroll :deep(.markdown-body) {
  max-width: 46rem;
  margin: 0;
  padding: 0.125rem 0;
}

/* Only the first agent update in an exchange needs a speaker rule. */
.acp-speaker {
  scroll-margin-top: 0.5rem;
  margin-top: 1rem;
}
.acp-speaker-continued {
  margin-top: 0.45rem;
}
.acp-speaker:first-child {
  margin-top: 0.25rem;
}
.acp-rule {
  display: flex;
  align-items: center;
  gap: 0.625rem;
  border-top: 1px solid var(--line);
  padding-top: 0.375rem;
  margin-bottom: 0.375rem;
}
.acp-label {
  font-family: var(--font-sans);
  font-size: 0.6875rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.09em;
  color: var(--muted);
}
.acp-time {
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}
.acp-prompt-state {
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  color: var(--attn);
}
.acp-update-timeout {
  border: 1px solid var(--line);
  border-radius: 999px;
  padding: 0.125rem 0.375rem;
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  font-variant-numeric: tabular-nums;
  color: var(--muted);
}
.acp-prompt-actions {
  display: inline-flex;
  gap: 0.625rem;
}
.acp-prompt-action {
  border-bottom: 1px solid currentColor;
  color: var(--accent);
  font-family: var(--font-sans);
  font-size: 0.6875rem;
}
.acp-prompt-action:disabled {
  cursor: not-allowed;
  opacity: 0.45;
}

/* Empty state — a dashed card, not a bare void. */
.acp-empty {
  margin-top: 0.75rem;
  max-width: 46rem;
  border: 1px dashed var(--line);
  border-radius: 0.375rem;
  padding: 1.5rem 1.25rem;
  text-align: center;
}
.acp-empty-lede {
  font-family: var(--font-serif);
  font-size: 0.9375rem;
  color: var(--muted);
}
.acp-empty-hint {
  margin-top: 0.35rem;
  font-family: var(--font-sans);
  font-size: 0.75rem;
  color: var(--muted);
}

/* Fold heads — one quiet mono voice for thinking + activity. */
.acp-thought,
.acp-activity {
  margin-top: 0.5rem;
  max-width: 46rem;
}
.acp-fold-head {
  display: flex;
  align-items: center;
  gap: 0.45rem;
  min-width: 0;
  max-width: 100%;
  font-family: var(--font-mono);
  font-size: 0.75rem;
  color: var(--muted);
  cursor: pointer;
}
.acp-fold-head:hover {
  color: var(--fg);
}
.acp-fold-head:disabled {
  cursor: default;
}
.chev {
  display: inline-block;
  flex: none;
  transition: transform 0.12s ease;
}
.chev.open {
  transform: rotate(90deg);
}
.chev.sm {
  margin-left: auto;
  color: var(--muted);
}
.acp-thought-body {
  margin: 0.3rem 0 0 1.15rem;
  font-family: var(--font-serif);
  font-style: italic;
  font-size: 0.8125rem;
  line-height: 1.45;
  color: var(--muted);
  white-space: pre-wrap;
}

/* A streaming thought shows only its live tail, faded in at the top. */
.acp-thought-live-clip {
  display: flex;
  flex-direction: column;
  justify-content: flex-end;
  max-height: 7.5rem;
  overflow: hidden;
  mask-image: linear-gradient(to bottom, transparent 0, black 2.25rem);
  -webkit-mask-image: linear-gradient(to bottom, transparent 0, black 2.25rem);
}

/* Activity group — a run of tool calls folded to one line. */
.acp-activity-solo {
  display: inline-flex;
  align-items: center;
  gap: 0.45rem;
  min-width: 0;
}
.acp-activity-previews {
  display: flex;
  gap: 0.5rem;
  overflow-x: auto;
  margin: 0.25rem 0 0.25rem 1rem;
  padding: 0.15rem;
}
.acp-activity-previews > div {
  flex: none;
}
.acp-activity-breakdown {
  margin: 0.3rem 0 0.2rem 1.15rem;
  color: var(--muted);
  font-family: var(--font-sans);
  font-size: 0.75rem;
}
.acp-activity-error {
  border-left: 2px solid var(--block-line);
  padding-left: 0.5rem;
}
.acp-tool-error {
  margin: 0.25rem 0 0.4rem;
  color: var(--block);
  font-family: var(--font-sans);
  font-size: 0.8125rem;
  line-height: 1.4;
  overflow-wrap: anywhere;
}
.acp-command-detail h3 {
  margin: 0;
  padding: 0.25rem 0.5rem;
  color: var(--muted);
  font-family: var(--font-sans);
  font-size: 0.6875rem;
  font-weight: 600;
}
.acp-activity-failbadge {
  flex: none;
  color: var(--block);
}
.acp-activity-list {
  margin: 0.3rem 0 0 1.15rem;
  display: flex;
  flex-direction: column;
  gap: 0.15rem;
  border-left: 1px solid var(--line);
  padding-left: 0.6rem;
}
.acp-activity-line {
  display: flex;
  align-items: center;
  gap: 0.45rem;
  width: 100%;
  min-width: 0;
  padding: 0.1rem 0.25rem;
  border-radius: 0.2rem;
  font-family: var(--font-mono);
  font-size: 0.75rem;
  color: var(--muted);
  text-align: left;
}
.acp-activity-thought {
  margin: 0;
  padding: 0.25rem 0.625rem 0.25rem 1.65rem;
  color: var(--muted);
  font-family: var(--font-serif);
  font-size: 0.8125rem;
  font-style: italic;
  line-height: 1.45;
}
.acp-activity-line:not(:disabled) {
  cursor: pointer;
}
.acp-activity-line:not(:disabled):hover {
  background: color-mix(in srgb, var(--subtle) 55%, transparent);
  color: var(--fg);
}
.acp-activity-status {
  margin-left: auto;
  flex: none;
  font-family: var(--font-mono);
  font-size: 0.6875rem;
}
.acp-tool-glyph {
  flex: none;
  color: var(--muted);
}

/* Expanded call detail — recessed mono, clamped so output can't swallow the page. */
.acp-detail {
  margin: 0.2rem 0 0.35rem 0.25rem;
  border-radius: 0.25rem;
  overflow: hidden;
}
.acp-detail-solo {
  max-width: 46rem;
  margin-left: 1.15rem;
}
.acp-detail > * + * {
  border-top: 1px solid var(--line);
}

/* Permission card — ochre rule + attention wash; the interface asking (sans). */
.acp-perm {
  margin-top: 0.85rem;
  max-width: 46rem;
  border: 1px solid var(--line);
  border-left: 2px solid var(--attn-line);
  border-radius: 0.375rem;
  background: var(--attn-soft);
  padding: 0.65rem 0.8rem;
}
.acp-perm-label {
  font-family: var(--font-sans);
  font-size: 0.6875rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.09em;
  color: var(--attn);
}
.acp-perm-title {
  margin-top: 0.3rem;
  font-family: var(--font-serif);
  font-size: 0.9375rem;
  color: var(--fg);
}
.acp-perm-options {
  margin-top: 0.6rem;
  display: flex;
  flex-wrap: wrap;
  gap: 0.5rem;
}
.acp-perm-receipt {
  margin-top: 0.4rem;
  font-family: var(--font-mono);
  font-size: 0.75rem;
  color: var(--muted);
}

/* Mode-change marker. */
.acp-mode-note {
  margin: 0.65rem 0 0;
  text-align: center;
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  color: var(--muted);
}

/* Turn rule. */
.acp-turn-rule {
  display: flex;
  align-items: center;
  justify-content: center;
  gap: 0.35rem;
  margin: 1rem 0 0.25rem;
  max-width: 46rem;
  border-top: 1px dashed var(--line);
  padding-top: 0.55rem;
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}
.acp-turn-rule.loud {
  color: var(--block);
  border-top-color: var(--block-line);
}
.acp-turn-rule.error > span:first-child {
  border: 1px solid color-mix(in srgb, var(--block-line) 42%, transparent);
  border-radius: 999px;
  background: var(--block-soft);
  padding: 0.15rem 0.45rem;
  color: var(--block);
  font-weight: 700;
}
.acp-recover-action {
  border: 0;
  background: transparent;
  padding: 0;
  color: inherit;
  font: inherit;
  font-weight: 700;
  text-decoration: underline;
  text-underline-offset: 0.15rem;
  cursor: pointer;
}
.acp-recover-action:hover:not(:disabled) {
  color: color-mix(in srgb, var(--block) 72%, var(--fg));
}
.acp-recover-action:disabled {
  cursor: default;
  opacity: 0.7;
}
.acp-recover-error {
  max-width: 24rem;
  text-align: left;
}
.acp-turn-rule:first-child {
  margin-top: 0.25rem;
}

.acp-status {
  margin-top: 0.75rem;
  display: grid;
  gap: 0.15rem;
  font-size: 0.8125rem;
}
.acp-status-activity {
  display: flex;
  align-items: baseline;
  gap: 0.6rem;
  min-width: 0;
}
.acp-live-label {
  flex: none;
  font-weight: 600;
}
.acp-live-detail {
  display: -webkit-box;
  -webkit-box-orient: vertical;
  -webkit-line-clamp: 2;
  min-width: 0;
  overflow: hidden;
  overflow-wrap: anywhere;
  white-space: pre-wrap;
}
.acp-status-meta {
  font-family: var(--font-mono);
  font-size: 0.6875rem;
  color: var(--muted);
  font-variant-numeric: tabular-nums;
}

/* Composer. */
.acp-composer {
  position: relative;
  margin-top: 0.75rem;
  overflow: visible;
  border: 1px solid var(--line);
  border-radius: 0.625rem;
  background: var(--input);
  box-shadow: 0 7px 24px rgb(0 0 0 / 0.08);
  transition:
    border-color 120ms ease,
    box-shadow 120ms ease;
}
.acp-composer:focus-within {
  border-color: color-mix(in srgb, var(--accent) 70%, var(--line));
  box-shadow:
    0 7px 24px rgb(0 0 0 / 0.08),
    0 0 0 2px color-mix(in srgb, var(--accent) 13%, transparent);
}
.acp-composer--drop {
  border-color: var(--accent);
  box-shadow:
    0 7px 24px rgb(0 0 0 / 0.08),
    0 0 0 2px color-mix(in srgb, var(--accent) 20%, transparent);
}
.acp-composer-drop {
  position: absolute;
  inset: 0;
  z-index: 2;
  display: grid;
  place-items: center;
  border-radius: inherit;
  background: color-mix(in srgb, var(--accent) 12%, var(--surface));
  color: var(--accent);
  font-family: var(--font-mono);
  font-size: 0.75rem;
  pointer-events: none;
}
.acp-composer-error {
  margin: 0;
  border-bottom: 1px solid color-mix(in srgb, var(--block) 28%, var(--line));
  padding: 0.5rem 0.75rem;
}
.acp-input {
  display: block;
  width: 100%;
  min-height: 4.5rem;
  max-height: 16rem;
  resize: none;
  border: 0;
  border-radius: 0.625rem 0.625rem 0 0;
  background: transparent;
  padding: 0.8rem 0.9rem;
  font-family: var(--font-serif);
  font-size: 1rem;
  line-height: 1.55;
  outline: none;
}
.acp-input::placeholder {
  color: var(--muted);
  opacity: 1;
}
.acp-input:focus {
  box-shadow: none;
}
.acp-attachments {
  display: flex;
  flex-wrap: wrap;
  gap: 0.375rem;
  padding: 0 0.75rem 0.65rem;
}
.acp-attachment-pill {
  display: inline-flex;
  min-width: 0;
  max-width: min(22rem, 100%);
  align-items: center;
  gap: 0.375rem;
  border: 1px solid color-mix(in srgb, var(--accent) 30%, var(--line));
  border-radius: 999px;
  background: color-mix(in srgb, var(--accent) 7%, var(--surface));
  padding: 0.24rem 0.35rem 0.24rem 0.55rem;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.6875rem;
}
.acp-attachment-pill svg {
  flex: none;
  color: var(--accent);
}
.acp-attachment-pill button {
  display: grid;
  width: 1rem;
  height: 1rem;
  flex: none;
  place-items: center;
  border-radius: 999px;
  color: var(--muted);
}
.acp-attachment-pill button:hover {
  background: var(--subtle-hover);
  color: var(--block);
}
.acp-composer-actions {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: space-between;
  gap: 0.5rem 0.625rem;
  border-top: 1px solid var(--line);
  padding: 0.55rem 0.65rem;
}
.acp-composer-left {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  gap: 0.45rem;
  min-width: 0;
}
.acp-attach-button {
  display: inline-flex;
  align-items: center;
  gap: 0.3rem;
  border-radius: 0.25rem;
  padding: 0.2rem 0.35rem;
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.6875rem;
}
.acp-attach-button:hover:not(:disabled) {
  background: var(--subtle);
  color: var(--fg);
}
.acp-attach-button:disabled {
  cursor: wait;
  opacity: 0.6;
}

/* Slash-command autocomplete, populated by ACP `available_commands_update`. */
.acp-command-menu {
  max-height: 16rem;
  overflow: auto;
  border: 1px solid var(--line);
  border-top: 0;
  border-radius: 0 0 0.375rem 0.375rem;
  background: var(--surface);
  box-shadow: 0 8px 20px rgb(0 0 0 / 0.12);
  padding: 0.2rem;
}
.acp-command-item {
  display: grid;
  width: 100%;
  grid-template-columns: minmax(8rem, auto) minmax(10rem, 1fr) auto;
  align-items: baseline;
  gap: 0.75rem;
  border-radius: 0.25rem;
  padding: 0.4rem 0.55rem;
  text-align: left;
  color: var(--muted);
}
.acp-command-item[data-active='true'],
.acp-command-item:hover {
  background: var(--subtle);
  color: var(--fg);
}
.acp-command-item code,
.acp-command-item kbd {
  font-family: var(--font-mono);
  font-size: 0.75rem;
}
.acp-command-item code {
  color: var(--accent);
}
.acp-command-item kbd {
  color: var(--muted);
}
.acp-composer-right {
  display: flex;
  flex-wrap: wrap;
  align-items: center;
  justify-content: flex-end;
  gap: 0.5rem;
  min-width: 0;
  margin-left: auto;
}
.acp-send-hint {
  color: var(--muted);
  font-family: var(--font-mono);
  font-size: 0.625rem;
  white-space: nowrap;
}

/* Settings are secondary to composing and sending a message. */
.acp-settings-wrap {
  position: relative;
  min-width: 0;
}
.acp-settings-button {
  display: inline-flex;
  max-width: 100%;
  align-items: center;
  gap: 0.4rem;
  padding: 0.25rem 0.5rem;
  border: 1px solid var(--line);
  border-radius: 0.25rem;
  color: var(--muted);
  font-family: var(--font-sans);
  font-size: 0.75rem;
  cursor: pointer;
}
.acp-settings-button:hover {
  color: var(--fg);
  background: var(--subtle);
}
.acp-settings-current {
  max-width: 9rem;
  overflow: hidden;
  text-overflow: ellipsis;
  white-space: nowrap;
}
.acp-settings-panel {
  position: absolute;
  bottom: calc(100% + 0.6rem);
  left: 0;
  z-index: 30;
  width: min(25rem, calc(100vw - 3rem));
  max-height: min(26rem, 55dvh);
  overflow: auto;
  border: 1px solid var(--line);
  border-radius: 0.4rem;
  padding: 0.5rem 0.75rem;
  background: var(--surface);
  box-shadow: 0 0.5rem 1.5rem rgb(0 0 0 / 20%);
  color: var(--fg);
  font-family: var(--font-sans);
  font-size: 0.8125rem;
}
.acp-settings-heading {
  display: flex;
  align-items: center;
  justify-content: space-between;
  font-weight: 600;
  margin-bottom: 0.25rem;
}
.acp-settings-heading button {
  min-width: 2rem;
  min-height: 2rem;
  font-size: 1.25rem;
  cursor: pointer;
}
.acp-setting-row {
  display: flex;
  align-items: center;
  justify-content: space-between;
  gap: 0.75rem;
  min-height: 2.75rem;
  border-top: 1px solid var(--line);
}
.acp-setting-row > span:first-child {
  flex: 1;
}
.acp-setting-row small {
  display: block;
}
.acp-setting-row select {
  max-width: 65%;
  min-height: 2rem;
  padding: 0.25rem 0.4rem;
  border: 1px solid var(--line);
  border-radius: 0.2rem;
  background: var(--input);
  color: var(--fg);
}
.acp-setting-toggle {
  display: flex;
  align-items: center;
  gap: 0.5rem;
  color: var(--muted);
}
.acp-setting-toggle input {
  accent-color: var(--accent);
  width: 1rem;
  height: 1rem;
}
.acp-config-danger select {
  border-color: var(--block-line);
}
.acp-config-permission select {
  border-color: color-mix(in srgb, var(--attn) 40%, var(--line));
}
.acp-settings-footer {
  display: flex;
  flex-wrap: wrap;
  justify-content: space-between;
  align-items: center;
  gap: 0.5rem;
  border-top: 1px solid var(--line);
  padding-top: 0.5rem;
}
.acp-slash-hint {
  color: var(--accent);
  font-size: 0.75rem;
  cursor: pointer;
}
@media (max-width: 900px) {
  .acp-send-hint,
  .acp-composer-right :deep(.agent-usage) {
    display: none;
  }
}
@media (max-width: 639px) {
  .acp-composer-actions {
    padding: 0.35rem 0.45rem;
    gap: 0.35rem;
  }
  .acp-composer-actions button {
    min-height: 2.75rem;
  }
  .acp-settings-current {
    display: none;
  }
  .acp-settings-panel {
    left: -2.5rem;
  }
  .acp-settings-heading button,
  .acp-setting-row select {
    min-height: 2.75rem;
  }
  .acp-attach-button > span {
    display: none;
  }
  .acp-attach-button {
    min-width: 2.75rem;
    justify-content: center;
  }
}

/* Right rail. */
.acp-rail-head {
  margin-bottom: 0.5rem;
  padding-left: 0.25rem;
  font-family: var(--font-sans);
  font-size: 0.6875rem;
  font-weight: 600;
  text-transform: uppercase;
  letter-spacing: 0.09em;
  color: var(--muted);
}
.acp-toc-item {
  display: flex;
  width: 100%;
  align-items: baseline;
  gap: 0.5rem;
  border-radius: 0.25rem;
  border-left: 2px solid transparent;
  padding: 0.19rem 0.5rem;
  text-align: left;
  font-size: 0.75rem;
  line-height: 1.15rem;
  color: var(--muted);
  cursor: pointer;
}
.acp-toc-item:hover {
  background: color-mix(in srgb, var(--subtle) 55%, transparent);
  color: var(--fg);
}
.acp-toc-item[data-active='true'] {
  background: var(--subtle);
  border-left-color: var(--accent);
  color: var(--fg);
}
.acp-toc-num {
  flex: none;
  font-family: var(--font-mono);
  font-size: 0.625rem;
  color: var(--muted);
}
.acp-plan-item {
  display: flex;
  align-items: baseline;
  gap: 0.5rem;
  padding: 0 0.5rem;
  font-size: 0.75rem;
  line-height: 1.2rem;
}
.acp-plan-glyph {
  flex: none;
  font-family: var(--font-mono);
  font-size: 0.6875rem;
}
</style>
