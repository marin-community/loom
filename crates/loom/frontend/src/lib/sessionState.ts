import type { SessionSummary, Tag } from '../types';

export type Attention = 'ok' | 'attention' | 'blocked';

// Loudness lives in the tag VALUE, not the key. Any tag whose value is on this
// ladder raises a badge — regardless of key — so agents and watches both add
// loud tags without a hardcoded key registry. A tag's KEY is its type (the chip
// label); its VALUE is the severity. Every other value is a quiet, free-form
// pill. Mirrors weaver-core's `ATTENTION_VALUES`.
const SEVERITY: Record<string, number> = { attention: 1, blocked: 2 };

// The soothing, quiet `idle` mark loom stamps when an agent goes quiet (a
// finished turn or a `waiting` lull): the calm "resting, no one needed" state.
// It carries the quiet value `idle`, so it is never loud — an idle agent no
// longer reads as needing the user. The status watch may replace it with a real
// loud status. Mirrors weaver-core's `IDLE_KEY`.
export const IDLE_KEY = 'idle';
export const ACP_RUNTIME_KEY = 'runtime';
export const AUTO_ARCHIVE_KEY = 'auto-archive';
export const AUTO_ARCHIVE_DISABLED_VALUE = 'disabled';

/** Whether this session carries the exact user-controlled retention opt-out. */
export function autoArchiveDisabled(s: SessionSummary): boolean {
  return (s.branch.tags ?? []).some(
    (t) => t.key === AUTO_ARCHIVE_KEY && t.value === AUTO_ARCHIVE_DISABLED_VALUE,
  );
}

// Loom's machine bookkeeping for its GitHub/Slack side-effects (the PR
// back-link mark, the status-card comment/message id). Not user-meaningful,
// so the pill row hides them; the `github`/`slack` wiring tags themselves
// stay visible.
const BOOKKEEPING_KEYS = ['github.linked', 'github.status_comment', 'slack.status_message'];

// Severity of a tag value: 0 is quiet (a pill), >0 is loud (a badge).
function severityOf(value: string | undefined): number {
  return (value && SEVERITY[value]) || 0;
}

// A loud tag's value, narrowed to the ladder (loud tags only — callers guard
// with severityOf first).
function levelValue(value: string): Exclude<Attention, 'ok'> {
  return value === 'blocked' ? 'blocked' : 'attention';
}

// An agent's own self-report vs an outside mark (a watch/watch, or a
// manual mark). The agent authors the well-known `attention` key; anything else
// loud is an outside assessment, rendered with the ⊙ "watched" treatment.
function isAgentTag(tag: Tag): boolean {
  return tag.key === 'attention' || tag.set_by === 'agent';
}

// The current-state message (Branch.description). Suppressed for archived
// sessions so torn-down workstreams don't show stale chatter.
export function messageOf(s: SessionSummary): string {
  if (s.status === 'archived') return '';
  if (s.status === 'error' || s.status === 'orphaned') {
    const runtime = (s.branch.tags ?? []).find(
      (tag) => tag.key === ACP_RUNTIME_KEY && tag.set_by === 'loom',
    );
    if (runtime?.note) return runtime.note;
  }
  return s.branch.description ?? '';
}

// Whether a tag predates the session's latest activity — the session has "moved
// on" since the tag was set, so an outside mark may no longer hold. The badge
// renders this faded with a stale hint. No tag, or no activity timestamp, is
// never stale.
export function tagStale(tag: Tag | undefined, lastActivityAt: string): boolean {
  if (!tag || !tag.set_at || !lastActivityAt) return false;
  return lastActivityAt > tag.set_at;
}

// The loud tags on a session (value on the ladder), archived shown none.
function loudTags(s: SessionSummary): Tag[] {
  if (s.status === 'archived') return [];
  return (s.branch.tags ?? []).filter((t) => severityOf(t.value) > 0);
}

// Who raised the resolved attention signal: the agent's own self-report, or an
// outside assessment. The pages render the agent's signal as the plain loud
// badge and an outside mark with the ⊙ "watched" treatment.
export interface EffectiveAttention {
  level: Attention;
  /** Which axis is loudest: 'agent' (its own loud tag) or 'watch' (an
   *  outside mark). 'none' when calm. */
  raisedBy: 'none' | 'agent' | 'watch';
  /** The `set_by` of the loudest tag (the watch name, or 'agent'). */
  by: string;
  /** The key of the loudest tag — its type, e.g. 'attention', 'review'. */
  key: string;
  /** One-line reason from the loudest tag. */
  note: string;
  /** True when an outside mark is the loudest signal but the session has moved
   *  on since it was set, so it should fade. */
  stale: boolean;
}

// Severity-then-agent ordering: the louder tag wins; on a tie the agent's own
// self-report leads (its self-report is the primary signal).
function louder(a: Tag, b: Tag): number {
  const d = severityOf(b.value) - severityOf(a.value);
  if (d !== 0) return d;
  return Number(isAgentTag(b)) - Number(isAgentTag(a));
}

// The attribution a loud tag carries: its type (key), severity (level), author
// (by/raisedBy) and reason (note, with the agent's message as fallback).
// effectiveAttention and signalChips both build on this so the rules stay in one
// place; they differ only in how each treats staleness.
function markOf(s: SessionSummary, tag: Tag): Omit<SignalChip, 'stale'> {
  const agent = isAgentTag(tag);
  return {
    key: tag.key,
    level: levelValue(tag.value),
    by: tag.set_by || (agent ? 'agent' : 'watch'),
    raisedBy: agent ? 'agent' : 'watch',
    note: tag.note || (tag.key === 'attention' ? messageOf(s) : ''),
  };
}

// The single resolved attention signal the dashboard renders: the loudest of a
// session's loud tags. A *non-stale* mark always beats a stale one (the session
// has moved on past a stale mark); a stale mark surfaces, faded, only when it is
// the lone signal — so an hour-old "looks stuck" fades rather than lies.
export function effectiveAttention(s: SessionSummary): EffectiveAttention {
  const calm: EffectiveAttention = {
    level: 'ok',
    raisedBy: 'none',
    by: '',
    key: '',
    note: '',
    stale: false,
  };
  if (s.status === 'archived') return calm;
  const tags = loudTags(s);
  const live = tags.filter((t) => !tagStale(t, s.last_activity_at));
  const pool = live.length ? live : tags;
  const stale = tags.length > 0 && live.length === 0;
  const top = [...pool].sort(louder)[0];
  if (top?.value === 'blocked') return { ...markOf(s, top), stale };
  if (s.status === 'error' || s.status === 'orphaned') {
    if (top) return { ...markOf(s, top), stale };
    return {
      level: 'attention',
      raisedBy: 'watch',
      by: 'loom',
      key: 'lifecycle',
      note: s.status === 'error' ? 'Session failed' : 'Session is detached',
      stale: false,
    };
  }
  if (!tags.length) return calm;
  return { ...markOf(s, top), stale };
}

// One loud tag surfaced as an individually-dismissable chip. Unlike
// effectiveAttention (which resolves the single loudest level for filtering,
// sorting and counts), this surfaces EACH loud tag so a human can clear them
// independently: the agent's own `attention` and a watch's typed marks are
// separate rows, each gets its own × . Clearing a chip DELETEs that tag — the
// calm state is its absence, so there is no "Mark OK" verb, just the same
// chip-delete gesture as any quiet tag.
export interface SignalChip {
  /** The tag key to DELETE when the chip is cleared, and the chip's type label. */
  key: string;
  level: Exclude<Attention, 'ok'>;
  /** Who set it: 'agent', or the watch's / mark's name. */
  by: string;
  /** Which axis: 'agent' (its own loud tag) or 'watch' (an outside mark). */
  raisedBy: 'agent' | 'watch';
  /** One-line reason from the tag. */
  note: string;
  /** An outside mark the session has moved on past — shown faded, still clearable. */
  stale: boolean;
}

// The loud signals on a session as dismissable chips, in severity-then-agent
// order. Each loud tag renders as its own chip so any one can be cleared on its
// own — which is the whole point: a stale mark is no longer a thing you "can't
// resolve", it's just a chip with an × . Archived sessions show none.
export function signalChips(s: SessionSummary): SignalChip[] {
  return loudTags(s)
    .slice()
    .sort(louder)
    .map((t) => ({ ...markOf(s, t), stale: tagStale(t, s.last_activity_at) }));
}

// The session's quiet tags: every tag whose value is not loud, for the pill row.
// These are free-form, deletable annotations (priority, needs-rebase, …). The
// soothing `idle` mark is excluded — it is a lifecycle signal surfaced calmly by
// idleTag/conversationState, not a free-form pill. Archived sessions show none.
export function quietTags(s: SessionSummary): Tag[] {
  if (s.status === 'archived') return [];
  return (s.branch.tags ?? []).filter(
    (t) => severityOf(t.value) === 0 && t.key !== IDLE_KEY && !BOOKKEEPING_KEYS.includes(t.key),
  );
}

// The soothing `idle` mark to surface, or null. Present only when the session is
// a *live* agent resting between turns: a terminal/detached lifecycle (done,
// error, archived, orphaned) reads through its own badge, not "resting". And
// only when genuinely calm — any loud signal (the agent's own or an outside
// mark) supersedes the resting state. Drives the calm "Idle" presentation in
// the list and header.
//
// Unlike a loud outside mark, the idle mark is deliberately NOT subject to
// activity-staleness: it is the agent's own lifecycle self-report, retracted
// event-driven by the `working` hook (monitor `apply_hook` clears IDLE_KEY when
// a prompt is submitted), not by `last_activity_at` advancing. Comparing it
// against activity would misfire two ways: (1) the very turn-ending output that
// triggers the `waiting`/`idle` hook also changes the pane, and the monitor's
// pane-hash touch bumps `last_activity_at` a millisecond *after* the mark's
// `set_at` — so the mark would be born stale and a finished turn would never read
// "Idle"; and (2) sub-agent or shell pane activity under an idle mark is, by
// design, still "resting" (see monitor `apply_hook`), not a reason to retract it.
const LIVE_STATUSES = new Set(['running']);

// Whether the session still has a live agent pane to type into — the gate for
// the conversation composer. `POST /sessions/{id}/send` 409s once the terminal
// is gone (orphaned / done / error / archived), so the composer only shows
// while the agent is running. A suspended ACP session is included: sending
// to it is one of its wake signals — the server restarts the runtime
// first, then delivers the message (the request just takes those few
// seconds). A suspended terminal session is excluded: the terminal lane
// has no queue and no auto-wake, so a send would refuse — the row must be
// woken first, and the Wake action is right there.
export function canSend(s: SessionSummary): boolean {
  if (s.transition) return false;
  if (LIVE_STATUSES.has(s.status)) return true;
  return s.status === 'suspended' && s.protocol === 'acp';
}

// Whether an agent terminal or debug shell may (re)attach right now. A debug
// shell derives from the agent supervisor, so reconnecting while the row is
// dormant or moving would either race the teardown or wake a parked session.
// Only a cleanly running row is safe; the caller can retry once it settles.
export function runtimeAttachable(s: Pick<SessionSummary, 'status' | 'transition'>): boolean {
  return s.status === 'running' && !s.transition;
}

export function idleTag(s: SessionSummary): Tag | null {
  if (s.transition) return null;
  if (!LIVE_STATUSES.has(s.status)) return null;
  if (loudTags(s).length > 0) return null;
  return (s.branch.tags ?? []).find((t) => t.key === IDLE_KEY) ?? null;
}

// Compact conversation-state line for the detail header (#5): a derived
// STATE, not verbatim agent chatter. Drives the line that replaces the old
// "Waiting for input" slab. Returns a glyph + short label; glyphs are plain
// unicode (offline-safe, no icon dependency).
export interface ConvState {
  glyph: string; // ● / ▶ / ✓ / ◦ — BMP geometric chars only (emoji like the
  // hourglass render as tofu in the system sans/mono stacks)
  label: string; // e.g. "Blocked — needs input"
  tone: 'block' | 'attn' | 'ok' | 'info' | 'muted'; // which token family colors it
}

export function conversationState(s: SessionSummary): ConvState {
  // Lifecycle first for the unambiguous mechanical states.
  if (s.transition) {
    const label =
      s.transition.kind === 'archiving'
        ? 'Archiving'
        : s.transition.kind === 'handoff'
          ? 'Handing off'
          : s.transition.kind === 'suspending'
            ? 'Suspending'
            : s.transition.kind === 'waking'
              ? 'Waking'
              : 'Adopting';
    return {
      glyph: '▶',
      label: s.transition.step ? `${label} — ${s.transition.step}` : label,
      tone: 'info',
    };
  }
  if (s.status === 'archived') return { glyph: '◦', label: 'Archived', tone: 'muted' };
  if (s.status === 'suspended') return { glyph: '◦', label: 'Suspended', tone: 'muted' };
  if (s.status === 'orphaned') return { glyph: '●', label: 'Orphaned — detached', tone: 'attn' };
  if (s.status === 'error') return { glyph: '●', label: 'Error', tone: 'attn' };

  // Then the resolved attention signal (the loudest live loud tag — the agent's
  // own, or an outside mark).
  const level = effectiveAttention(s).level;
  if (level === 'blocked') return { glyph: '●', label: 'Blocked', tone: 'block' };
  if (level === 'attention') return { glyph: '●', label: 'Needs attention', tone: 'attn' };

  // Calm: an explicit `idle` mark means the agent is resting — surface it even
  // while the lifecycle is still `running` between turns (a finished turn leaves
  // the session running but quiet). Working gets a calm green, resting a calm
  // cyan — quiet hues well below the loud amber/red, which stays the sole signal
  // that something needs a human.
  if (idleTag(s)) return { glyph: '✓', label: 'Idle', tone: 'info' };
  if (s.status === 'running') return { glyph: '▶', label: 'Working', tone: 'ok' };
  return { glyph: '✓', label: 'Idle', tone: 'info' };
}

// Map ConvState.tone to a text-color token. Pages apply this; keeps motion/
// color tokens out of the deriver. `ok`/`info` give the calm states a quiet
// hue (working = green, resting = cyan) so the line reads as alive, not gray —
// still well below the loud amber/red of a raised signal.
export const TONE_TEXT: Record<ConvState['tone'], string> = {
  block: 'text-block',
  attn: 'text-attn',
  ok: 'text-ok',
  info: 'text-info',
  muted: 'text-muted',
};

// A small per-row status dot for the fleet list — a calm splash of scannable
// color so a long fleet reads at a glance instead of as a wall of gray. The hue
// follows the resolved state: blocked/attention reuse the loud axis (red/amber)
// so the dot agrees with the row's signal chip; a resting agent is cyan; a
// live, calm agent is green; anything terminal/detached (done, orphaned, error,
// archived) recedes to faint. The dot is a quiet hairline tone, never the loud
// chip fill, so it adds rhythm without competing with a real raised signal.
export function lifecycleDot(s: SessionSummary): string {
  const level = effectiveAttention(s).level;
  if (level === 'blocked') return 'bg-block-line';
  if (level === 'attention') return 'bg-attn-line';
  if (idleTag(s)) return 'bg-info-line';
  if (s.status === 'running') return 'bg-ok-line';
  return 'bg-faint/50';
}

// ---------------------------------------------------------------------------
// Lifecycle actions — which verbs apply to a session, in one place
// ---------------------------------------------------------------------------

export type LifecycleVerb = 'adopt' | 'recover' | 'suspend' | 'wake' | 'archive' | 'remove';

export interface LifecycleAction {
  verb: LifecycleVerb;
  /** Imperative label, as it appears on the button or menu item. */
  label: string;
  /** Present participle shown while the action is in flight. */
  busyLabel: string;
  /** What it does, for the menu item's second line and the button's tooltip. */
  hint: string;
  /** Destructive — rendered in the block (danger) tone, last. */
  danger?: boolean;
}

const ADOPT: LifecycleAction = {
  verb: 'adopt',
  label: 'Adopt',
  busyLabel: 'Adopting…',
  hint: 'Recreate the terminal and resume the agent',
};
const RECOVER: LifecycleAction = {
  verb: 'recover',
  label: 'Recover',
  busyLabel: 'Recovering…',
  hint: 'Rebuild the worktree and resume the agent',
};
const SUSPEND: LifecycleAction = {
  verb: 'suspend',
  label: 'Suspend',
  busyLabel: 'Suspending…',
  hint: 'Stop the runtime to free memory; wake it to continue',
};
const WAKE: LifecycleAction = {
  verb: 'wake',
  label: 'Wake',
  busyLabel: 'Waking…',
  hint: 'Restart the stopped runtime and resume the agent',
};
const ARCHIVE: LifecycleAction = {
  verb: 'archive',
  label: 'Archive',
  busyLabel: 'Archiving…',
  hint: 'Tear down the terminal and worktree, keep the branch',
};
const REMOVE: LifecycleAction = {
  verb: 'remove',
  label: 'Remove',
  busyLabel: 'Removing…',
  hint: 'Delete the session, its worktree and terminal',
  danger: true,
};

// The one action that gets a session unstuck, when it is stuck: an orphaned
// session (terminal gone, worktree intact) is adopted; an archived one (torn
// down, branch kept) is recovered; a suspended one (runtime deliberately
// stopped) is woken. Surfaced next to the status badge that announces the
// state, so the cure sits with the diagnosis rather than behind a menu.
// Null for every healthy session — there is nothing to fix.
export function remedyAction(s: SessionSummary): LifecycleAction | null {
  if (s.transition) return null;
  if (s.status === 'orphaned') return ADOPT;
  if (s.status === 'archived') return RECOVER;
  if (s.status === 'suspended') return WAKE;
  return null;
}

// What the standalone remedy *button* (the chip parked against the status
// badge) surfaces: a session that is stuck, not merely parked. Orphaned and
// archived sessions are faults with a cure to promote; a suspended one is calm
// dormancy — its Wake stays in the ⋯/Details action menus beside Suspend,
// and any wake signal (a sent message, a trigger) brings it back anyway.
export function remedyButtonAction(s: SessionSummary): LifecycleAction | null {
  const remedy = remedyAction(s);
  return remedy?.verb === 'wake' ? null : remedy;
}

// Every lifecycle action available on a session, in menu order: its remedy (if
// stuck), then suspend (a running session can always park), then archive
// (unless it already is), then the destructive remove.
export function lifecycleActions(s: SessionSummary): LifecycleAction[] {
  if (s.transition) return [];
  const actions: LifecycleAction[] = [];
  const remedy = remedyAction(s);
  if (remedy) actions.push(remedy);
  if (s.status === 'running') actions.push(SUSPEND);
  if (s.status !== 'archived') actions.push(ARCHIVE);
  actions.push(REMOVE);
  return actions;
}

// The count phrase every archive confirmation option shares, so the singular
// and plural read the same wherever children can ride along.
export const childSessionsPhrase = (count: number): string =>
  `${count} child session${count === 1 ? '' : 's'}`;

// One index of session parentage, shared by every surface that asks "who
// launched this session": the fleet tree (SessionList) and any other
// ancestry read. Parentage is the persisted `parent_session_id`, else the
// legacy branch-id `parent_id` when it names exactly one row.
export interface SessionAncestry {
  parentOf(session: SessionSummary): SessionSummary | undefined;
  childrenOf(id: string): SessionSummary[];
}

export function sessionAncestry(sessions: SessionSummary[]): SessionAncestry {
  const byId = new Map(sessions.map((session) => [session.id, session]));
  const byBranch = new Map<string, SessionSummary[]>();
  for (const session of sessions) {
    const candidates = byBranch.get(session.branch.id) ?? [];
    candidates.push(session);
    byBranch.set(session.branch.id, candidates);
  }
  const parentOf = (session: SessionSummary): SessionSummary | undefined => {
    if (session.parent_session_id) return byId.get(session.parent_session_id);
    const legacy = session.parent_id ? (byBranch.get(session.parent_id) ?? []) : [];
    return legacy.length === 1 ? legacy[0] : undefined;
  };
  const children = new Map<string, SessionSummary[]>();
  for (const session of sessions) {
    const parent = parentOf(session);
    if (!parent || parent.id === session.id) continue;
    const siblings = children.get(parent.id) ?? [];
    siblings.push(session);
    children.set(parent.id, siblings);
  }
  return { parentOf, childrenOf: (id) => children.get(id) ?? [] };
}

// Whether any live session sits directly under `id` in the delegation tree.
export function hasChildSessions(sessions: SessionSummary[], id: string): boolean {
  const live = sessions.filter((session) => session.status !== 'archived');
  return sessionAncestry(live).childrenOf(id).length > 0;
}

// ---------------------------------------------------------------------------
// Transition progress strip — the pulsing banner pinned to a conversation's
// foot while a lifecycle transition runs. Handoff introduced it; waking and
// suspending (the runtime coming back / being parked — often triggered by the
// very send sitting in it) reuse the same surface. Other transitions read
// through the header's state line instead.
// ---------------------------------------------------------------------------

export interface TransitionProgress {
  /** The strip's `data-testid`, stable per transition kind. */
  testid: string;
  /** Lead line, e.g. "Handoff in progress". */
  title: string;
  /** Second line: the transition's live step, or the kind's default. */
  detail: string;
  /** Whether input is deliberately held — rendered as "· Session paused". */
  paused: boolean;
}

export function transitionProgress(s: SessionSummary): TransitionProgress | null {
  switch (s.transition?.kind) {
    case 'handoff':
      return {
        testid: 'handoff-progress',
        title: 'Handoff in progress',
        detail: s.transition.step || 'Transferring session context',
        paused: true,
      };
    case 'waking':
      return {
        testid: 'waking-progress',
        title: 'Waking session',
        detail: s.transition.step || 'Restarting the session runtime',
        paused: false,
      };
    case 'suspending':
      return {
        testid: 'suspending-progress',
        title: 'Suspending session',
        detail: s.transition.step || 'Stopping the session runtime',
        paused: false,
      };
    default:
      return null;
  }
}
