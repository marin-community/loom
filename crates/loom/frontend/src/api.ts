import {
  OPERATION_ROUTES,
  type ArchivedSessionOrder,
  type CommentTarget,
  type OperationId,
  type OperationInput,
  type OperationOutput,
  type RunListScope,
  type SessionCreatorFilter,
  type SessionSearchAttention,
  type SessionSearchStatus,
} from './api/generated';
import type { WatchTrigger } from './types';

// A 401 on any non-auth route means the session lapsed (or was never there);
// the app registers a handler that bounces to the login screen. Auth routes
// (`/auth/...`) are exempt: a bad-password 401 must surface in the form, not
// redirect.
let onUnauthorized: (() => void) | null = null;
export function setUnauthorizedHandler(fn: () => void): void {
  onUnauthorized = fn;
}

/** HTTP failure with the server's structured body preserved. Create failures
 * use `body.session_id` to route the browser to the durable error session. */
export class ApiError extends Error {
  constructor(
    message: string,
    public readonly status: number,
    public readonly body: Record<string, unknown>,
  ) {
    super(message);
    Object.setPrototypeOf(this, new.target.prototype);
    this.name = 'ApiError';
  }
}

async function responseError(res: Response): Promise<ApiError> {
  let message = res.statusText;
  let body: Record<string, unknown> = {};
  try {
    const parsed: unknown = await res.json();
    if (parsed && typeof parsed === 'object') body = parsed as Record<string, unknown>;
    if (typeof body.error === 'string') message = body.error;
  } catch {
    /* keep statusText */
  }
  return new ApiError(message, res.status, body);
}

async function request(path: string, opts: RequestInit = {}): Promise<unknown> {
  const res = await fetch(path, {
    headers: { 'content-type': 'application/json' },
    ...opts,
  });
  if (res.status === 401 && !path.startsWith('/api/auth/')) {
    onUnauthorized?.();
  }
  if (!res.ok) {
    throw await responseError(res);
  }
  if (res.status === 204) return null;
  const text = await res.text();
  return text ? JSON.parse(text) : null;
}

// Send a raw (not JSON-encoded) body — for scratch-file uploads. The server
// reads the bytes straight off the request body.
async function rawBody(method: string, path: string, body: BodyInit): Promise<unknown> {
  const res = await fetch(path, { method, body });
  if (!res.ok) {
    throw await responseError(res);
  }
  if (res.status === 204) return null;
  const text = await res.text();
  return text ? JSON.parse(text) : null;
}

// Every operation is a `POST` of a JSON operand envelope, or — for the byte
// encodings — a `GET`/`POST` whose operands are in the query string. There is
// no other verb left to reach the server with, so these two are the whole
// transport and stay module-private: a call goes through `invokeOperation`.
const upload = (path: string, body: BodyInit) => rawBody('POST', path, body);
const post = (path: string, body?: unknown, opts: RequestInit = {}) =>
  request(path, { ...opts, method: 'POST', body: JSON.stringify(body ?? {}) });

/** One operation's canonical route. Rust derives it from the operation's
 * identity and the generated table carries it here, so the browser reads the
 * route rather than deriving it a second time. The `io = Upload`/`Download`
 * operations need the path without the JSON envelope, which is why this is
 * separate from `invokeOperation`. */
export const operationPath = (operation: OperationId): string => OPERATION_ROUTES[operation].path;

/** Invoke a code-registered operation. The id is checked against the registry,
 * the input against that operation's declared operands, and the result is the
 * operation's declared output — no cast at the call site. Exported so a
 * component with no api.ts wrapper of its own for an operation (a handful of
 * direct callers still exist — see each call site) can reach it. `opts` carries
 * an `AbortSignal` for the poll/search loops that supersede their own in-flight
 * request. */
export const invokeOperation = <K extends OperationId>(
  operation: K,
  input: OperationInput<K>,
  opts: RequestInit = {},
): Promise<OperationOutput<K>> =>
  post(operationPath(operation), input, opts) as Promise<OperationOutput<K>>;

/** Upload one prompt/reference attachment into the session-owned scratch dir.
 *  `sessions.scratch.write` is `io = Upload`: the body is the file's bytes, so
 *  its operands travel in the query string. */
export const uploadSessionScratch = (id: string, file: File) =>
  upload(
    `${operationPath('sessions.scratch.write')}?session=${encodeURIComponent(id)}&name=${encodeURIComponent(file.name)}`,
    file,
  ) as Promise<OperationOutput<'sessions.scratch.write'>>;

/** Server-owned attachment limits shared by launch staging and live Scratch. */
export const getScratchLimits = () => invokeOperation('sessions.scratch.limits', {});

/** Every scratch attachment a session currently holds. */
export const listSessionScratch = (id: string) =>
  invokeOperation('sessions.scratch.list', { session: id });

/** Remove one scratch attachment by name. */
export const deleteSessionScratch = (id: string, name: string) =>
  invokeOperation('sessions.scratch.delete', { name, session: id });

// --- Sessions ----------------------------------------------------------------

/** Compact fleet inventory/search. Full session context is fetched from the
 * item endpoint only when a row or session page discloses it. `signal` lets a
 * superseded search or poll abandon its request. */
export const listSessionSummaries = (
  opts: {
    archived?: boolean;
    archivedOnly?: boolean;
    automation?: boolean;
    query?: string;
    status?: SessionSearchStatus;
    attention?: SessionSearchAttention;
    creator?: SessionCreatorFilter;
  } = {},
  signal?: AbortSignal,
) =>
  invokeOperation(
    'sessions.summary.list',
    {
      archived: opts.archived ?? false,
      archived_only: opts.archivedOnly ?? false,
      automation: opts.automation ?? false,
      q: opts.query ?? '',
      status: opts.status ?? null,
      attention: opts.attention ?? null,
      creator: opts.creator ?? null,
    },
    { signal },
  );

export const getArchivedSessionCounts = () =>
  invokeOperation('sessions.summary.archived_counts', {});

export const listArchivedSessionPage = (
  offset: number,
  limit: number,
  order: ArchivedSessionOrder,
  creator: SessionCreatorFilter | null,
  signal: AbortSignal,
) =>
  invokeOperation('sessions.summary.archived_page', { offset, limit, order, creator }, { signal });

export const getSession = (id: string) => invokeOperation('sessions.get', { session: id });

export const getSessionConversation = (id: string) =>
  invokeOperation(
    'sessions.conversation',
    { session: id },
    { signal: AbortSignal.timeout(15_000) },
  );

export const getSessionFile = (id: string, path: string) =>
  invokeOperation('sessions.file', { session: id, path });

export const sessionFileRawUrl = (id: string, path: string) =>
  `${operationPath('sessions.raw')}?${new URLSearchParams({ session: id, path })}`;

export const getSessionGithubAccess = (id: string) =>
  invokeOperation('sessions.github.access.list', { session: id });
/** The write half is the two operations `permissions.github.grant` (mode
 *  `write`) and `.revoke` (mode `none`). */
export const setSessionGithubAccess = (
  id: string,
  repository: string,
  mode: SessionGithubAccess['mode'],
) =>
  invokeOperation(mode === 'write' ? 'permissions.github.grant' : 'permissions.github.revoke', {
    repository,
    session: id,
  });
export const listPermissionRequests = (
  id: string,
  state?: OperationInput<'permissions.requests.list'>['state'],
) => invokeOperation('permissions.requests.list', { session: id, state });
export const createPermissionRequest = (id: string, repository: string, reason: string) =>
  invokeOperation('permissions.requests.create', {
    session: id,
    repository,
    reason,
    mode: 'write',
  });
/** `/permission-requests/{id}/decision` is now the two operations
 *  `permissions.requests.approve` and `permissions.requests.deny`. */
export const decidePermissionRequest = (
  requestId: string,
  decision: 'approve' | 'deny',
  reason = '',
) =>
  invokeOperation(
    decision === 'approve' ? 'permissions.requests.approve' : 'permissions.requests.deny',
    { request: requestId, reason },
  );

/** Durable automation launch reservations, including failures that never
 *  produced a usable session. */
export const listUnmatchedRuns = (scope: RunListScope) =>
  invokeOperation('runs.list', { scope, unmatched: true });
export const clearRuns = (ids: string[]) => invokeOperation('runs.clear', { ids });
/** Archive a session (tear down runtime, keep history). `children` also
 * archives its live descendants; omitted follows the setting. */
export const archiveSession = (id: string, children?: boolean) =>
  invokeOperation('sessions.archive', { children, session: id });
/** The server's default for archiving children alongside a session
 * (`session.archive_children`), fetched fresh each call — a dialog opens
 * rarely, and a stale tick would ride along as an explicit override. */
export async function fetchArchiveChildrenDefault(): Promise<boolean> {
  try {
    const settings = await invokeOperation('settings.get', {});
    const value = settings.settings.find((s) => s.key === 'session.archive_children')?.value;
    return value === 'true';
  } catch {
    // A failed read unticks the dialog; the checkbox still carries the choice.
    return false;
  }
}
/** Suspend a session: stop its runtime to free memory, keeping the session,
 *  worktree, and branch in place. */
export const suspendSession = (id: string) => invokeOperation('sessions.suspend', { session: id });
/** Wake a suspended session: restart its runtime and resume the agent. */
export const wakeSession = (id: string) => invokeOperation('sessions.wake', { session: id });
/** Delete a session outright (the irreversible counterpart of `archiveSession`).
 *  `sessions.delete` answers `200` with a `{ deleted, kind, warnings }` result
 *  where the legacy `DELETE` answered `204` with an empty body; no caller reads
 *  the value, so it stays unannotated here rather than adding a response type. */
export const removeSession = (id: string) => invokeOperation('sessions.delete', { session: id });
export const clearSessionTag = (id: string, key: string) =>
  invokeOperation('sessions.tags.delete', { key, session: id });
export const regenerateSessionTitle = (id: string) =>
  invokeOperation('sessions.title.regenerate', { session: id });
export const setSessionTitleGeneration = (id: string, enabled: boolean) =>
  invokeOperation('sessions.title.generation.set', { enabled, session: id });
/** Replace the session's user-authored notes memo. Empty clears it. */
export const saveSessionNotes = (id: string, notes: string) =>
  invokeOperation('sessions.update', { notes, session: id });
/** Read the cached session update. */
export const getResumptionCue = (id: string) =>
  invokeOperation('sessions.resumption_cue.get', { session: id });
/** Request a session update once the inactivity threshold has elapsed. */
export const ensureResumptionCue = (id: string) =>
  invokeOperation('sessions.resumption_cue.ensure', { force: false, session: id });

// --- Session layout ---------------------------------------------------------

export const getSessionLayout = () => invokeOperation('session_layout.get', {});
export const createSessionSpace = (name: string, expectedRevision: number) =>
  invokeOperation('session_layout.spaces.create', {
    name,
    expected_revision: expectedRevision,
  });
export const updateSessionSpace = (id: string, name: string, expectedRevision: number) =>
  invokeOperation('session_layout.spaces.update', {
    id,
    name,
    expected_revision: expectedRevision,
  });
export const deleteSessionSpace = (
  id: string,
  destinationGroupId: string | null,
  expectedRevision: number,
) =>
  invokeOperation('session_layout.spaces.delete', {
    id,
    destination_group_id: destinationGroupId,
    expected_revision: expectedRevision,
  });
export const createSessionGroup = (spaceId: string, name: string, expectedRevision: number) =>
  invokeOperation('session_layout.groups.create', {
    space_id: spaceId,
    name,
    expected_revision: expectedRevision,
  });
export const updateSessionGroup = (id: string, name: string, expectedRevision: number) =>
  invokeOperation('session_layout.groups.update', {
    id,
    name,
    expected_revision: expectedRevision,
  });
export const deleteSessionGroup = (
  id: string,
  destinationGroupId: string | null,
  expectedRevision: number,
) =>
  invokeOperation('session_layout.groups.delete', {
    id,
    destination_group_id: destinationGroupId,
    expected_revision: expectedRevision,
  });
export const reorderSessionLayout = (body: {
  kind: SessionLayoutItemKind;
  id: string;
  before_id?: string | null;
  destination_space_id?: string | null;
  expected_revision: number;
}) => invokeOperation('session_layout.reorder', body);
export const moveSessions = (body: {
  session_ids: string[];
  destination_group_id: string;
  before_session_id?: string | null;
  expected_revision: number;
}) => invokeOperation('session_layout.move', body);
export const restoreSessionGroups = (body: {
  groups: SessionGroupOrder[];
  expected_revision: number;
}) => invokeOperation('session_layout.restore', body);
export const setSessionGroupPreference = (groupId: string, collapsed: boolean) =>
  invokeOperation('session_layout.groups.preference.set', {
    id: groupId,
    collapsed,
  });

// --- Issues ----------------------------------------------------------------

import type {
  Issue,
  IssueAction,
  IssueActionsResult,
  IssueTagInput,
  Session,
  PermissionRequest,
  SessionGithubAccess,
  SessionSummary,
  AutomationRun,
  SessionGroupOrder,
  SessionLayoutItemKind,
  SessionLayout,
  ArtifactMeta,
  ArtifactView,
  Review,
  ReviewComment,
  ChangeSet,
  IdeInfo,
  AgentMetadata,
  CustomAgent,
  CustomAgentInput,
  ManagedRepo,
  RepoRevisionValidation,
  Thread,
  Comment,
  RepoEnvVar,
  ScratchFile,
  ScratchLimits,
  Watch,
  WatchCreateInput,
  WatchRun,
  WatchRunResult,
  WatchUpdateInput,
  ProgramView,
  Channel,
  ChannelMessage,
  ChannelSubscription,
} from './types';

// --- Channels --------------------------------------------------------------

// `branch` is `[context]` on every channels.* operation, but the dispatcher
// can only auto-fill it for a session credential; the dashboard is a human
// (`User`) caller with no branch of its own, and every handler here ignores
// `branch` for anything but the (no-op, for a human) scope check, so it is
// safely omitted throughout this section.
export const listChannels = (archived = false) => invokeOperation('channels.list', { archived });

export const getChannel = (id: string) => invokeOperation('channels.get', { channel: id });

export const createChannel = (name: string, topic: string, repoRoot: string) =>
  invokeOperation('channels.create', { name, topic, repo_root: repoRoot });

// `peek: true` preserves the old route's behavior: listing never advanced the
// read marker on its own (`markChannelRead` below is the explicit, separate
// call sites already use for that) — `channels.messages.list` would otherwise
// mark-read automatically.
export const listChannelMessages = (id: string, after = 0) =>
  invokeOperation('channels.messages.list', {
    channel: id,
    after: Math.max(0, after),
    peek: true,
  });

export const sendChannelMessage = (
  id: string,
  body: string,
  kind: OperationInput<'channels.messages.create'>['kind'] = 'message',
  urgency: OperationInput<'channels.messages.create'>['urgency'] = 'normal',
) =>
  invokeOperation('channels.messages.create', {
    channel: id,
    body,
    kind,
    urgency,
    payload: {},
  });

export const markChannelRead = (id: string, seq?: number) =>
  invokeOperation('channels.read_marker.set', {
    channel: id,
    seq,
  });

// --- Managed repos ---------------------------------------------------------

/** Every registered managed repo — the clone allowlist (`repos.list`). */
export const listRepos = () => invokeOperation('repos.list', {});

/** Register a repo (a GitHub `owner/name` slug or clone URL) in the managed
 *  store / allowlist (`repos.register`). Returns the stored mapping. */
export const registerRepo = (repo: string) => invokeOperation('repos.register', { repo });

/** Check that a proposed worktree base resolves to a commit in a local repo. */
export const validateRepoRevision = (cwd: string, revision: string) =>
  invokeOperation('repos.revisions.validate', { cwd, revision });

// --- Your GitHub token (per-user) ------------------------------------------

/** Status of the signed-in user's Loom-stored GitHub credential, including its last8. */
export interface GithubTokenStatus {
  set: boolean;
  updated_at: string | null;
  last8: string | null;
  /** A GitHub sign-in that Loom renews, rather than a pasted PAT. */
  signed_in: boolean;
  sign_in_available: boolean;
}

export const getMyGithubToken = () => invokeOperation('auth.github_token.get', {});

/** Store the PAT Loom will inject into this user's ordinary interactive sessions. */
export const setMyGithubToken = (token: string) =>
  invokeOperation('auth.github_token.set', { token });

/** Start a GitHub sign-in; the status reports it once the user enters the code. */
export const signInToGithub = () => invokeOperation('auth.github_token.sign_in', {});

/** Remove the GitHub credential; new sessions fall back to profile-approved GitHub App access. */
export const deleteMyGithubToken = () => invokeOperation('auth.github_token.remove', {});

interface RepoEnvEnvelope {
  repo_root: string;
  env: RepoEnvVar[];
}

/** The per-repo env vars' metadata for a repo (`repos.env.get`). Names and
 *  timestamps only — values are write-only and never returned. */
export const listRepoEnv = (repoRoot: string) =>
  invokeOperation('repos.env.get', { repo_root: repoRoot }).then((r) => (r as RepoEnvEnvelope).env);

/** Upsert one per-repo variable (`repos.env.set`); returns the refreshed
 *  metadata list (no values). */
export const setRepoEnv = (repoRoot: string, name: string, value: string) =>
  invokeOperation('repos.env.set', { repo_root: repoRoot, name, value }).then(
    (r) => (r as RepoEnvEnvelope).env,
  );

/** Delete one per-repo variable (`repos.env.delete`); returns the refreshed
 *  metadata list. */
export const deleteRepoEnv = (repoRoot: string, name: string) =>
  invokeOperation('repos.env.delete', { repo_root: repoRoot, name }).then(
    (r) => (r as RepoEnvEnvelope).env,
  );

interface AgentsEnvelope {
  agents: AgentMetadata[];
  custom: CustomAgent[];
  default_agent: string;
}

export const listAgents = () => invokeOperation('agents.list', {});

interface CustomAgentsEnvelope {
  custom: CustomAgent[];
}

/** Define a new custom agent (`agents.custom.create`). Returns the refreshed
 *  custom-agent list. */
export const createCustomAgent = (body: CustomAgentInput) =>
  invokeOperation('agents.custom.create', body).then((r) => r.custom);

/** Replace an existing custom agent's definition (`agents.custom.update`; the
 *  name is immutable). Returns the refreshed list. */
export const updateCustomAgent = (name: string, body: CustomAgentInput) =>
  invokeOperation('agents.custom.update', { ...body, name }).then((r) => r.custom);

/** Delete a custom agent (`agents.custom.delete`). Returns the refreshed list. */
export const deleteCustomAgent = (name: string) =>
  invokeOperation('agents.custom.delete', { name }).then((r) => r.custom);

/** Every issue across every repo — the Issues pane's cross-repo board. Pass
 *  `all` to include closed issues, `automation` to include issues claimed by an
 *  automation-class session (the issue board retains this policy filter even
 *  though the session fleet is unified). */
export const listIssues = (opts: { all?: boolean; automation?: boolean } = {}) =>
  invokeOperation('issues.board', {
    all: opts.all ?? false,
    automation: opts.automation ?? false,
  });

/** Launch a new Loom session that picks up (claims) an existing Loom issue:
 *  the issue's repo is the new session's cwd, and the backend seeds the branch's
 *  title/goal from the issue and stamps it as the tracking (claimed) issue.
 *  No `title` — a claiming launch derives it from the issue.
 *  Returns the created session view, whose `id` deep-links to its detail page. */
export const launchSessionForIssue = (repoRoot: string, issueId: number) =>
  invokeOperation('sessions.launch', { cwd: repoRoot, claim_issue: issueId });

/** Create an unclaimed repo-level backlog issue and its initial tags atomically. */
export const createRepoIssue = (
  repoRoot: string,
  title: string,
  body = '',
  tags: IssueTagInput[] = [],
) =>
  invokeOperation('issues.backlog.create', {
    repo_root: repoRoot,
    title,
    body,
    tags,
  });

/** Patch an issue's editable fields. Blank `github` unlinks it; `unclaim`
 *  returns it to the unclaimed backlog. Claiming is not expressible here — an
 *  issue is claimed by launching a session against it. */
export const patchIssue = (id: number, body: Omit<OperationInput<'issues.update'>, 'id'>) =>
  invokeOperation('issues.update', { id, ...body });

/** Refresh, pin, or clear a session's PR association. */
export const refreshSessionGithub = (id: string) =>
  invokeOperation('sessions.github.refresh', { session: id });
export const setSessionGithub = (id: string, prNumber: number) =>
  invokeOperation('sessions.github.set', { pr_number: prNumber, session: id });
export const clearSessionGithub = (id: string) =>
  invokeOperation('sessions.github.clear', { session: id });

/** Delete an issue outright. */
export const deleteIssue = (id: number) => invokeOperation('issues.delete', { ids: [id] });

/** Apply one action atomically to every issue id. */
export const issueActions = (ids: number[], action: IssueAction) =>
  invokeOperation('issues.actions', { ids, action });

/** Set (upsert) a free-form label on an issue. */
export const setIssueTag = (id: number, key: string, value: string, note = '') =>
  invokeOperation('issues.tags.set', { id, key, value, note });

/** Clear a label on an issue. */
export const clearIssueTag = (id: number, key: string) =>
  invokeOperation('issues.tags.delete', { id, key });

// --- Artifacts -------------------------------------------------------------

/** A session's artifacts: its branch-scoped documents plus the repo-shared ones
 *  (a branch-scoped name shadows a shared one). Archived documents are hidden
 *  unless `all` is set. */
export const getArtifacts = (id: string, all = false) =>
  invokeOperation('artifacts.list', { branch: id, all });

/** One artifact — content plus the projected ref map. `rev` selects a revision;
 *  omit it for the latest. */
export const getArtifact = (id: string, name: string, rev?: number) =>
  invokeOperation('artifacts.get', { name, rev, branch: id });

/** Write a new revision of an artifact (a user edit, `author: user`), returning
 *  the refreshed view at the new latest revision. */
export const putArtifact = (
  id: string,
  name: string,
  body: Omit<OperationInput<'artifacts.write'>, 'name' | 'branch'>,
) => invokeOperation('artifacts.write', { name, ...body, branch: id });

/** Delete an artifact and its whole revision history — the row the session sees
 *  for that name (its branch-scoped one, else the repo-shared). */
export const deleteArtifact = (id: string, name: string) =>
  invokeOperation('artifacts.delete', { name, branch: id });

/** Hide an artifact from listings without removing it. `repo` targets the
 *  repo-shared row when a branch copy shadows it. */
export const archiveArtifact = (id: string, name: string, repo = false) =>
  invokeOperation('artifacts.archive', { name, repo, branch: id });

/** Put an archived artifact back in the listings. Lossless: its revisions and
 *  reviews were never removed. */
export const restoreArtifact = (id: string, name: string, repo = false) =>
  invokeOperation('artifacts.restore', { name, repo, branch: id });

/** Availability of the session's embedded editor (code-server). This is
 *  host-level configuration, not session state — `sessions.ide_info` takes no
 *  session id at all, so `id` is unused below. */
export const ideInfo = (_id: string) => invokeOperation('sessions.ide_info', {});

// --- Discussion (margin comments) -------------------------------------------

/** Every thread on an artifact — open, resolved, and orphaned alike. */
export const listThreads = (id: string, name: string) =>
  invokeOperation('artifacts.threads.list', { name, branch: id });

/** Open a new thread anchored to a quoted span, seeded with its first comment. */
export const createThread = (
  id: string,
  name: string,
  body: Omit<Extract<CommentTarget, { kind: 'new' }>, 'kind'> & { body: string },
) =>
  invokeOperation('artifacts.threads.comment', {
    name,
    body: body.body,
    target: { kind: 'new', base_rev: body.base_rev, anchor: body.anchor },
    branch: id,
  });

/** Append a reply to an existing thread.
 *
 *  Note: `artifacts.threads.comment` covers both starting a thread and
 *  replying to one through its `target` union, and its declared `Output` is
 *  the full `Thread` for both — the old branch-scoped reply route used to
 *  return just the new `Comment`. This function is not currently called from
 *  any component, so the widened return type has no caller to update. */
export const addComment = (id: string, name: string, tid: number, body: { body: string }) =>
  invokeOperation('artifacts.threads.comment', {
    name,
    body: body.body,
    target: { kind: 'reply', thread_id: tid },
    branch: id,
  });

/** Mark a thread resolved. */
export const resolveThread = (id: string, name: string, tid: number) =>
  invokeOperation('artifacts.threads.resolve', {
    name,
    thread_id: tid,
    branch: id,
  });

// --- Staged reviews --------------------------------------------------------

// `reviews.list` is one operation for both reads below, discriminated by the
// `subject_kind`/`subject_key` pair exactly as the legacy query string was.
export const listArtifactReviews = (id: string, name: string) =>
  invokeOperation('reviews.list', {
    subject_kind: 'artifact',
    subject_key: name,
    session: id,
  });

export const getChanges = (id: string) => invokeOperation('sessions.changes', { session: id });

export const listChangesReviews = (id: string) =>
  invokeOperation('reviews.list', {
    subject_kind: 'changes',
    subject_key: 'changes',
    session: id,
  });

// `reviews.create` takes the reviewed session as an ordinary operand (not a
// context field): the caller here is always a human operator, who has no
// session of their own for the dispatcher to fall back to.
export const createReview = (id: string, body: Omit<OperationInput<'reviews.create'>, 'session'>) =>
  invokeOperation('reviews.create', { session: id, ...body });

export const addReviewComment = (
  reviewId: number,
  body: Omit<OperationInput<'reviews.comments.create'>, 'id'>,
) => invokeOperation('reviews.comments.create', { id: reviewId, ...body });

export const updateReviewComment = (
  reviewId: number,
  commentId: number,
  body: Omit<OperationInput<'reviews.comments.update'>, 'id' | 'comment_id'>,
) =>
  invokeOperation('reviews.comments.update', {
    id: reviewId,
    comment_id: commentId,
    ...body,
  });

export const updateReview = (
  reviewId: number,
  body: Omit<OperationInput<'reviews.update'>, 'id'>,
) => invokeOperation('reviews.update', { id: reviewId, ...body });

export const deleteReviewComment = (
  reviewId: number,
  commentId: number,
  expectedRevision: number,
) =>
  invokeOperation('reviews.comments.delete', {
    id: reviewId,
    comment_id: commentId,
    expected_revision: expectedRevision,
  });

/** `reviews.discard` answers `200` with `{ discarded: true }` where the legacy
 *  `DELETE` answered `204` with an empty body. No caller reads the value. */
export const discardReview = (reviewId: number, expectedRevision: number) =>
  invokeOperation('reviews.discard', { id: reviewId, expected_revision: expectedRevision });

/** Send one anchored comment on an artifact to the agent at once, as a review
 *  of its own. Refused (409) while the caller has a review of it in progress. */
export const sendReviewComment = (
  id: string,
  body: Omit<OperationInput<'reviews.send'>, 'session'>,
) => invokeOperation('reviews.send', { session: id, ...body });

export const submitReview = (
  reviewId: number,
  body: { expected_revision: number; acknowledge_outdated: boolean },
) => invokeOperation('reviews.submit', { id: reviewId, ...body });

export const retargetReviewToCurrent = (reviewId: number, expectedRevision: number) =>
  invokeOperation('reviews.retarget', {
    id: reviewId,
    expected_revision: expectedRevision,
  });

export const retryReviewDelivery = (reviewId: number) =>
  invokeOperation('reviews.retry_delivery', { id: reviewId });

export const setReviewCommentResolution = (
  reviewId: number,
  commentId: number,
  resolved: boolean,
) =>
  invokeOperation('reviews.comments.resolve', {
    id: reviewId,
    comment_id: commentId,
    resolved,
  });

/** Type a message into the session's agent pane and, by default, submit it with
 *  Enter to trigger a round (the same primitive the `loom` CLI's `send` wraps).
 *  Requires a live terminal — a torn-down or orphaned session 409s. */
export const sendMessage = (id: string, text: string, submit = true) =>
  invokeOperation('sessions.send', { text, submit, session: id });

/** Replace the provider behind an idle ACP session while preserving its stable
 * loom session, worktree, branch, and canonical conversation journal. */
export const handoffSession = (id: string, body: import('./types').HandoffInput) =>
  invokeOperation('sessions.handoff', { ...body, session: id });
/** Recover a session: restart a failed live ACP runtime while preserving its
 * worktree/journal, or rebuild and resume an archived session. */
export const recoverSession = (id: string) => invokeOperation('sessions.recover', { session: id });
/** Resolve a profile-first handoff against an existing session's class and
 * capacity slot before sending its optimistic revisions. */
export const resolveSessionHandoff = (id: string, selection: LaunchSelection) =>
  invokeOperation('sessions.handoff.resolve', {
    selection,
    session: id,
  });

// --- ACP conversation (protocol='acp' sessions) ----------------------------

import type { AcpMetadata, ChatSnapshot, PromptAck } from './types';

/** A newest-first page of the journaled ACP conversation. The response is in
 * display order and carries an exclusive cursor for the next older page. */
export const getSessionChat = (id: string, before?: { turn: number; seq: number } | null) =>
  invokeOperation(
    'sessions.chat',
    {
      before_turn: before?.turn,
      before_seq: before?.seq,
      session: id,
    },
    { signal: AbortSignal.timeout(15_000) },
  );

// `sessions.prompt.create` serves both ACP prompt paths. It takes no `by`: the
// legacy body's caller-supplied author is gone, and provenance is derived from
// the credential instead (a dashboard call is a human, so it records `manual`).
/** Send through the adapter's native queue or steering, with Loom queueing as fallback. */
export const promptSession = (id: string, text: string, files: string[] = []) =>
  invokeOperation('sessions.prompt.create', {
    text,
    send_now: false,
    files,
    session: id,
  });

/** Explicitly stop the active turn and send a replacement prompt. */
export const stopAndSendSession = (id: string, text: string, files: string[] = []) =>
  invokeOperation('sessions.prompt.create', {
    text,
    send_now: true,
    files,
    session: id,
  });

/** Send a queued input now, stopping a live turn first. Omit the key for the oldest input. */
export const forceQueuedSession = (id: string, deliveryKey?: string) =>
  invokeOperation('sessions.prompt.create', {
    text: '',
    force_queued: true,
    delivery_key: deliveryKey,
    files: [],
    session: id,
  });

/** Atomically pull unseen next-turn feedback out of the server queue so it can
 * be edited in the composer. A 409 means the current ACP state has no queue
 * available to retract. */
export const retractQueuedSession = (id: string, deliveryKey?: string) =>
  invokeOperation('sessions.prompt.retract', { session: id, delivery_key: deliveryKey });

/** Cancel a queued input's auto-send deadline: it waits for the running turn to
 * end instead of interrupting it. A 409 means it is no longer queued. */
export const deferQueuedSession = (id: string, deliveryKey: string) =>
  invokeOperation('sessions.prompt.defer', { session: id, delivery_key: deliveryKey });

/** Worktree-backed completion for `@file` mentions in the ACP composer. */
export const listSessionFiles = (id: string, query: string) =>
  invokeOperation('sessions.files', { q: query, session: id });

/** Interrupt the in-flight turn: `session/cancel` for an ACP session, an Escape
 *  keystroke for a terminal one. */
export const interruptSession = (id: string) =>
  invokeOperation('sessions.interrupt', { session: id });

/** Answer a pending permission request (`{option_id}`). 404 for an unknown id,
 *  409 when it was already resolved. `sessions.permissions.answer` — distinct
 *  from `permissions.requests.approve`/`.deny`, which decide a human-approved
 *  GitHub-access request rather than an agent runtime's tool-call prompt — does
 *  still accept `by` (a watch name, blank for `manual`), unlike
 *  `sessions.prompt.create`, so the parameter stays. */
export const answerPermission = (id: string, requestId: string, optionId: string, by?: string) =>
  invokeOperation('sessions.permissions.answer', {
    request_id: requestId,
    option_id: optionId,
    by,
    session: id,
  });

/** Change an ACP session's mode (`session/set_mode`). */
export const setSessionMode = (id: string, modeId: string, by?: string) =>
  invokeOperation('sessions.mode', { mode_id: modeId, by, session: id });

/** Change an agent-owned ACP session configuration selector (model, reasoning
 * effort, or an adapter-specific option). */
export const setSessionConfigOption = (id: string, configId: string, value: string | boolean) =>
  invokeOperation('sessions.config.set', {
    config_id: configId,
    value,
    session: id,
  });

// --- Agent environment variables -------------------------------------------

import type { EnvVar } from './types';

/** The operator-managed env vars exported into every agent session.
 *  `settings.env.list`/`.set`/`.delete` return the list directly now — no
 *  envelope to unwrap. */
export const listEnv = () => invokeOperation('settings.env.list', {});

/** Upsert a variable by name; returns the refreshed list. */
export const setEnv = (name: string, value: string) =>
  invokeOperation('settings.env.set', { name, value });

/** Delete a variable by name; returns the refreshed list. */
export const deleteEnv = (name: string) => invokeOperation('settings.env.delete', { name });

// --- Launch profiles -------------------------------------------------------

import type {
  CloneProfileInput,
  CustomMcp,
  CustomMcpInput,
  LaunchSelection,
  Profile,
  ProfileInput,
  ResolvedLaunch,
} from './types';

export const listProfiles = () => invokeOperation('profiles.list', {});
export const resolveSessionLaunch = (selection: LaunchSelection) =>
  invokeOperation('sessions.launches.resolve', { selection });
export const getMcpRegistry = () => invokeOperation('mcps.get', {});
export const createCustomMcp = (input: CustomMcpInput) =>
  invokeOperation('mcps.custom.create', input);
export const updateCustomMcp = (identity: string, input: CustomMcpInput) =>
  invokeOperation('mcps.custom.update', {
    ...input,
    identity: identity.replace(/^\/+/, ''),
  });
export const deleteCustomMcp = (identity: string) =>
  invokeOperation('mcps.custom.delete', { identity: identity.replace(/^\/+/, '') });
export const createProfile = (profile: ProfileInput) => invokeOperation('profiles.create', profile);
export const updateProfile = (name: string, profile: ProfileInput) =>
  invokeOperation('profiles.update', { ...profile, name });
export const cloneProfile = (source: string, input: CloneProfileInput) =>
  invokeOperation('profiles.clone', { ...input, source });
export const deleteProfile = (name: string) => invokeOperation('profiles.delete', { name });
export const setProfileEnv = (profile: string, name: string, value: string) =>
  invokeOperation('profiles.env.set', { profile, name, value });
export const deleteProfileEnv = (profile: string, name: string) =>
  invokeOperation('profiles.env.delete', { profile, name });

/** Reset the operator scratch shell — kill it and spawn a fresh login shell. */
export const restartShell = () => invokeOperation('shell.restart', {});

// --- Authentication --------------------------------------------------------

import type {
  Me,
  Token,
  CreatedToken,
  User,
  UserRole,
  UserPreferencesEnvelope,
  GithubConfig,
  SlackStatus,
} from './types';

/** Who the caller is + which sign-in methods to offer. Never 401s.
 *  `auth.me` answers an unauthenticated caller too, so the login screen keeps
 *  working — only the method changed, `GET` to `POST`. */
export const getMe = () => invokeOperation('auth.me', {});

/** Username/password login; sets the session cookie on success. */
export const login = (username: string, password: string) =>
  invokeOperation('auth.login', { username, password });

/** Drop the session and clear the cookie. */
export const logout = () => invokeOperation('auth.logout', {});

/** Begin GitHub OAuth — a full-page navigation (the server 302s to GitHub). */
export const githubLoginUrl = '/api/auth/github/login';

/** The user-managed API tokens. */
export const listTokens = () => invokeOperation('auth.tokens.list', {});

/** Mint a token; the plaintext is in the reply once and never again. */
export const createToken = (name: string, expiresInDays?: number | null) =>
  invokeOperation('auth.tokens.create', {
    name,
    expires_in_days: expiresInDays ?? null,
  });

/** Revoke a token by id. */
export const revokeToken = (id: string) => invokeOperation('auth.tokens.revoke', { id });

/** Set/change the caller's own password. */
export const setPassword = (newPassword: string) =>
  invokeOperation('auth.set_password', { new_password: newPassword });

/** The approved-operator allowlist. */
export const listUsers = () => invokeOperation('auth.users.list', {});

/** Approve a new operator (GitHub login and/or password). */
export const addUser = (
  username: string,
  githubLogin: string | undefined,
  githubUserId: number | undefined,
  password: string | undefined,
  role: UserRole,
) =>
  invokeOperation('auth.users.create', {
    username,
    github_login: githubLogin || null,
    github_user_id: githubUserId ?? null,
    password: password || null,
    role,
  });

/** Change an approved user's role. */
export const setUserRole = (username: string, role: UserRole) =>
  invokeOperation('auth.users.set_role', { username, role });

/** Convert an organization-derived user to durable manual approval. */
export const approveUserManually = (username: string) =>
  invokeOperation('auth.users.approve_manually', { username });

/** Bind an administrator-verified numeric GitHub identity to a manual user. */
export const setUserGithubIdentity = (
  username: string,
  githubLogin: string,
  githubUserId: number,
) =>
  invokeOperation('auth.users.set_github_identity', {
    username,
    github_login: githubLogin,
    github_user_id: githubUserId,
  });

/** Remove an approved operator. */
export const removeUser = (username: string) => invokeOperation('auth.users.remove', { username });

/** Effective preferences for the signed-in user. */
export const getPreferences = () => invokeOperation('preferences.get', {});

/** Set personal overrides; null clears a key back to its deployment value. */
export const patchPreferences = (changes: Record<string, string | null>) =>
  invokeOperation('preferences.patch', { changes });

/** The GitHub App / sign-in config (secret withheld). */
export const getGithubConfig = () => invokeOperation('auth.github_config.get', {});

/** Set the sign-in OAuth client id, and optionally the secret (omit to leave it). */
export const setGithubConfig = (clientId: string, clientSecret?: string) =>
  invokeOperation('auth.github_config.set', {
    client_id: clientId,
    ...(clientSecret !== undefined ? { client_secret: clientSecret } : {}),
  });

// --- Watches ---------------------------------------------------------------

export const listWatches = () => invokeOperation('watches.list', {});
export const getWatch = (id: string) => invokeOperation('watches.get', { key: id });
export const createWatch = (body: WatchCreateInput) => invokeOperation('watches.create', body);
export const updateWatch = (id: string, body: WatchUpdateInput) =>
  invokeOperation('watches.update', { ...body, key: id });
export const deleteWatch = (id: string) => invokeOperation('watches.delete', { key: id });
export const listWatchPrograms = () => invokeOperation('watches.programs', {});
export const listWatchRuns = (id: string, limit = 50) =>
  invokeOperation('watches.runs', { key: id, limit });
export const runWatch = (id: string, dryRun = false) =>
  invokeOperation('watches.run', { key: id, dry_run: dryRun });

// --- Slack -------------------------------------------------------------

/** Read-only Slack connection state — configured/connected plus the bot
 *  identity or error (`slack.connection_status`). */
export const getSlackStatus = () => invokeOperation('slack.connection_status', {});

// --- Server logs / debug ---------------------------------------------------

/** A snapshot of the most recent server log lines (oldest first). The live tail
 *  is an EventSource on `logs.stream`, opened directly by the Logs panel. */
export const getLogs = (limit = 500) => invokeOperation('logs.list', { limit });

/** Build version, pid, and start time of the running server. */
export const getServerStatus = () => invokeOperation('diagnostics.status', {});

/** Redacted durable-state and capacity snapshot for approved operators. */
export const getDiagnostics = () => invokeOperation('diagnostics.get', {});

/** Recent detached background tasks (the `@loom` webhook launches that run off the
 *  request), newest first. Operator-only, like the log endpoints. */
export const getTasks = () => invokeOperation('tasks.list', {});

export const previewWatchSchedule = (trigger: WatchTrigger) =>
  invokeOperation('watches.preview', { trigger });
