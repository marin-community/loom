import { test as base, expect } from '@playwright/test';
import { type ChildProcess, execFileSync, spawn } from 'child_process';
import { chmodSync, existsSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'fs';
import { tmpdir } from 'os';
import { delimiter, join, resolve } from 'path';

// Repo layout: this file lives at <weaver>/e2e/fixtures/weaver.ts
const WEAVER_ROOT = join(__dirname, '..', '..');
const CARGO_TARGET_DIR = resolve(WEAVER_ROOT, process.env.CARGO_TARGET_DIR ?? 'target');
const LOOM_BINARY = join(CARGO_TARGET_DIR, 'debug', 'loom');
const FRONTEND_DIR = join(WEAVER_ROOT, 'crates', 'loom', 'frontend');
const DIST_INDEX = join(WEAVER_ROOT, 'crates', 'loom', 'static', 'dist', 'index.html');

export function deferred() {
  let resolve!: () => void;
  const promise = new Promise<void>((done) => {
    resolve = done;
  });
  return { promise, resolve };
}

/** One (key, value) annotation on a branch. The well-known loud keys are
 *  `attention` (the agent) and `triage` (a watch / `manual`); any other
 *  key is a quiet pill. Absence is the calm state — there is no `ok` tag. */
export interface TagView {
  key: string;
  value: string;
  note: string;
  set_by: string;
  set_at: string;
}

/** The branch-level fields embedded in a SessionView. */
export interface Branch {
  id: string;
  name: string;
  title: string;
  title_provenance: string;
  goal: string;
  /** Current-state message, set with the `attention` tag via `loom status`. */
  description: string;
  /** Every tag on the branch (the agent's `attention`, a watch's
   *  `triage`, any free-form key). Empty when calm — absence is the default. */
  tags: TagView[];
  repo_root: string;
  branch: string;
  base_branch: string;
  created_at: string;
  updated_at: string;
  open_issue_count: number;
  github_pr: number | null;
  github: { pr_number: number; pr_url: string; pr_state: string } | null;
}

/** A session as returned by the `sessions.*` operations (`sessions.get`,
 *  `sessions.list`, `sessions.launch`, …). */
export interface Session {
  id: string;
  status: string;
  work_dir: string;
  term_session: string;
  agent_kind: string;
  profile: string;
  launch_mode: string;
  resolved_launch: {
    provenance: { mode: string };
  } | null;
  github_repo: string | null;
  github_issue: { repo: string; number: number } | null;
  last_activity_at: string;
  created_at: string;
  updated_at: string;
  /** Branch id of the session that launched this one, or null at the top level. */
  parent_id: string | null;
  /** Exact immutable session id of the launcher, when recorded. */
  parent_session_id: string | null;
  tracking_issue: number | null;
  /** The user-owned free-form memo, edited from the dashboard. */
  notes: string;
  branch: Branch;
}

export interface SeedOpts {
  goal: string;
  /** Title; defaults to `name` so the detail heading is predictable in tests. */
  title?: string;
  name?: string;
  base?: string;
  /** Branch id of the launching session — sets this session's tree parent. */
  parent?: string;
  /** Existing backlog issue this session should claim as its explicit work item. */
  claimIssue?: number;
}

/** A watch as returned by `watches.list`/`watches.get` (the fields the e2e
 *  tests read; the full DTO has more). */
export interface Watch {
  id: string;
  name: string;
  enabled: boolean;
  program: string;
  capabilities: string[];
  last_outcome: string | null;
}

/** An issue as returned by `issues.board` (the fields the e2e tests read). */
export interface Issue {
  id: number;
  repo_root: string;
  source_branch: string | null;
  claimed_branch: string | null;
  title: string;
  body: string;
  status: string;
  github_repo: string | null;
  github_issue: number | null;
  tags: TagView[];
}

export interface SeedWatchOpts {
  name: string;
  /** Trigger predicate; defaults to a manual `{}` (only fires on Run now). */
  trigger?: Record<string, unknown>;
  agent?: { profile: string; repo: string; prompt: string; slack_channels?: string[] };
  /** Fleet scope; defaults to `{}` (whole fleet). */
  scope?: Record<string, unknown>;
  program?: string;
  params?: Record<string, unknown>;
  capabilities?: string[];
}

export interface WeaverFixture {
  /** Base URL of the running loom server, e.g. http://127.0.0.1:NNNN */
  baseUrl: string;
  /** Path to the throwaway git repo (one commit on `main`) used as `cwd`. */
  repoPath: string;
  /** Create a session directly via the API using the `shell` agent. */
  seedSession(opts: SeedOpts): Promise<Session>;
  /** Populate the worker's archive without starting runtimes or worktrees. */
  seedArchivedSessions(count: number): void;
  /** Register a watch directly via the API. */
  seedWatch(opts: SeedWatchOpts): Promise<Watch>;
  /** Create an issue claimed by a seeded session's branch (so it shares the
   *  session's canonical repo_root and resolves back to it in the Issues pane). */
  seedIssue(session: Session, title: string, body?: string): Promise<Issue>;
  /** Create an *unclaimed* backlog issue via `POST /api/issues/backlog/create`
   *  — the kind the Issues pane offers a Launch button for. */
  seedBacklogIssue(repoRoot: string, title: string, body?: string): Promise<Issue>;
  /** Plant a normalized conversation log for a session so the Conversation
   *  tab has something to render. Points `session.log_dir` at a temp folder and
   *  writes the log where the endpoint's capture fallback reads it
   *  (`<log_dir>/<branch-slug>/chat.json`). `log` is a normalized `Log` shape. */
  seedConversation(session: Session, log: unknown): Promise<void>;
  /** Seed protected input in the worker-private database for queue UI coverage. */
  seedSessionUpdate(
    target: Session,
    source: Session,
    text: string,
  ): Promise<void>;
  /** Write an artifact via `loom artifacts write` — creates it on first call,
   *  appends an immutable revision after. Content is piped on stdin; `--repo`
   *  publishes it repo-shared instead of scoping it to the branch. A `Buffer`
   *  exercises the binary path — an image is sniffed from its magic bytes and
   *  stored as an `image` artifact backed by a base64 data URI. */
  writeArtifact(
    session: Session,
    name: string,
    content: string | Buffer,
    opts?: { title?: string; repo?: boolean; kind?: string },
  ): Promise<void>;
  /** Remove an artifact via `loom artifacts delete` — drops it and its whole
   *  history. `--repo` targets the repo-shared row when a branch copy shadows it. */
  removeArtifact(session: Session, name: string, opts?: { repo?: boolean }): Promise<void>;
  /** Retire an artifact via `loom artifacts archive` — hides it from listings
   *  without deleting anything. `--repo` targets the repo-shared row. */
  archiveArtifact(session: Session, name: string, opts?: { repo?: boolean }): Promise<void>;
  /** Put an archived artifact back in the listings via `loom artifacts restore`. */
  restoreArtifact(session: Session, name: string, opts?: { repo?: boolean }): Promise<void>;
  /** Set (upsert) a free-form label on an issue via `issues.tags.set`. */
  tagIssue(id: number, key: string, value: string): Promise<Issue>;
  /** `issues.board` (cross-repo board). */
  listIssues(all?: boolean): Promise<Issue[]>;
  /** `sessions.get`. */
  getSession(id: string): Promise<Session>;
  /** `sessions.list`. */
  listSessions(): Promise<Session[]>;
  /** `sessions.archive` — tear the session down (branch kept), so a
   *  test can set up the archived state it wants to act on. */
  archiveSession(id: string): Promise<void>;
  /** Mark a seeded session as engine-managed infrastructure in the worker's
   *  private database. Normal fleet inventory must hide it. */
  setManaged(id: string, managedBy?: string): Promise<void>;
  /** Change creator attribution in the worker-private database so team-view
   *  filters can be exercised without a second browser login flow. */
  setCreator(id: string, username: string): Promise<void>;
  /** Flip a session's status by writing a hook event row via `loom hook`. */
  hook(session: Session, event: 'working' | 'waiting' | 'idle'): Promise<void>;
  /** Declare the agent's status (level + message) via `loom status`. It
   *  writes the branch's `attention` tag (clearing it on `ok`) and the
   *  current-state message, appends a typed channel item, and records a `tag`
   *  event the monitor re-broadcasts. */
  setStatus(
    session: Session,
    level: 'ok' | 'attention' | 'blocked',
    message?: string,
  ): Promise<void>;
  /** Set (upsert) one tag on a session's branch via `sessions.tags.set`. */
  setTag(
    session: Session,
    key: string,
    value: string,
    opts?: { note?: string; by?: string },
  ): Promise<void>;
  /** Clear one tag via `sessions.tags.delete`. */
  clearTag(session: Session, key: string): Promise<void>;
  /** Stamp a watch's `triage` mark — sugar over `setTag(triage, …)`. */
  mark(
    session: Session,
    level: 'attention' | 'blocked',
    opts?: { note?: string; by?: string },
  ): Promise<void>;
}

/**
 * Ensure the Loom binary and the Vue SPA bundle both exist. Called once
 * from `globalSetup` (see playwright.config.ts) — before any worker spawns — so
 * parallel workers never race on a concurrent `cargo build` / rspack write.
 */
export function ensureBuilt() {
  // Always run an incremental `cargo build` (it builds Loom and the SPA
  // into static/dist via build.rs). `rerun-if-changed` makes it a fast no-op when
  // nothing changed, but it rebuilds a stale bundle after a backend *or* frontend
  // edit — so the suite never tests an out-of-date or placeholder UI.
  execFileSync('cargo', ['build'], {
    cwd: WEAVER_ROOT,
    stdio: 'inherit',
    env: process.env,
  });
  if (!existsSync(LOOM_BINARY)) {
    throw new Error(`loom binary missing after build: ${LOOM_BINARY}`);
  }
  if (!existsSync(DIST_INDEX)) {
    // build.rs writes a placeholder when Node is unavailable; build the SPA
    // directly so the UI under test is the real one.
    execFileSync('npx', ['rspack', 'build'], {
      cwd: FRONTEND_DIR,
      stdio: 'inherit',
      env: process.env,
    });
  }
}

/** Create a throwaway git repo with a single commit on `main`. */
function makeRepo(dir: string) {
  mkdirSync(dir, { recursive: true });
  const git = (args: string[]) => execFileSync('git', args, { cwd: dir, stdio: 'pipe' });
  git(['init', '-b', 'main']);
  git(['config', 'user.name', 'Loom E2E']);
  git(['config', 'user.email', 'e2e@weaver.test']);
  writeFileSync(join(dir, 'README.md'), '# weaver e2e fixture repo\n');
  git(['add', '-A']);
  git(['commit', '-m', 'initial commit']);
}

async function fetchJson(url: string, init?: RequestInit): Promise<unknown> {
  const res = await fetch(url, {
    headers: { 'content-type': 'application/json' },
    ...init,
  });
  if (!res.ok) {
    throw new Error(`${init?.method ?? 'GET'} ${url} → ${res.status}: ${await res.text()}`);
  }
  const text = await res.text();
  return text ? JSON.parse(text) : null;
}

/** Delete every session on a server (and its branch/worktree), best-effort.
 *  Uses the explicit operator inventory so archived, automation-class, and
 *  engine-managed rows cannot survive the per-test wipe and leak into later
 *  count-based assertions. */
async function deleteAllSessions(baseUrl: string) {
  try {
    const all = (await fetchJson(`${baseUrl}/api/sessions/list`, {
      method: 'POST',
      body: JSON.stringify({ history: true, automation: true, managed: true }),
    })) as Session[];
    for (const s of all) {
      try {
        await fetchJson(`${baseUrl}/api/sessions/delete`, {
          method: 'POST',
          body: JSON.stringify({ session: s.id, keep_branch: false }),
        });
      } catch {
        /* best effort */
      }
    }
  } catch {
    /* server may already be gone */
  }
}

function quoteSqlite(value: string) {
  return `'${value.replaceAll("'", "''")}'`;
}

function runPrivateSql(dbPath: string, sql: string) {
  execFileSync('sqlite3', [dbPath, `PRAGMA busy_timeout=5000; ${sql}`], {
    stdio: 'pipe',
  });
}

/** Automation launch reservations are durable and intentionally have no
 *  product delete endpoint. Test workers own a private sqlite database, so
 *  clear that audit table directly between tests to keep run-only failures
 *  from leaking into later count assertions. */
function deleteAllAutomationRuns(dbPath: string) {
  runPrivateSql(dbPath, 'DELETE FROM automation_runs;');
}

/** Per-operator UI preferences persist server-side, so a test that changes a
 *  workbench filter or sort order would otherwise leak into every later test's
 *  bare session-list visit. Clear the table between tests to keep ordering
 *  irrelevant. */
function deleteUserPreferences(dbPath: string) {
  runPrivateSql(dbPath, 'DELETE FROM user_preferences;');
}

/** Delete every watch on a server, best-effort — watches aren't tied
 *  to a session, so the per-test wipe clears them explicitly. */
async function deleteAllWatches(baseUrl: string) {
  try {
    const all = (await fetchJson(`${baseUrl}/api/watches/list`, {
      method: 'POST',
      body: JSON.stringify({}),
    })) as { id: string }[];
    for (const o of all) {
      try {
        await fetchJson(`${baseUrl}/api/watches/delete`, {
          method: 'POST',
          body: JSON.stringify({ key: o.id }),
        });
      } catch {
        /* best effort */
      }
    }
  } catch {
    /* server may already be gone */
  }
}

/** Delete every issue on a server, best-effort. Explicit issues are repo-owned
 *  and survive session teardown (claims are released to the backlog), so the
 *  per-test wipe keeps count-based assertions order-independent. */
async function deleteAllIssues(baseUrl: string) {
  try {
    const all = (await fetchJson(`${baseUrl}/api/issues/board`, {
      method: 'POST',
      body: JSON.stringify({ all: true }),
    })) as {
      id: number;
    }[];
    for (const i of all) {
      try {
        await fetchJson(`${baseUrl}/api/issues/delete`, {
          method: 'POST',
          body: JSON.stringify({ ids: [i.id] }),
        });
      } catch {
        /* best effort */
      }
    }
  } catch {
    /* server may already be gone */
  }
}

/** A loom server shared by every test in one Playwright worker. */
interface ServerHandle {
  baseUrl: string;
  repoPath: string;
  /** Env for spawning `weaver` against this server (WEAVER_HOME/DB). */
  childEnv: NodeJS.ProcessEnv;
}

interface WorkerFixtures {
  server: ServerHandle;
  catalogServer: ServerHandle;
}

/** A booted server: the handle a test uses plus what teardown needs. */
interface BootedServer extends ServerHandle {
  server: ChildProcess;
  tmpDir: string;
}

/** Boot one isolated loom server for a worker. `configure` may mutate the env
 *  before the process spawns — a fixture flips catalogue behaviour there;
 *  `bootTimeoutMs` bounds the wait for the listening line, because a boot that
 *  runs the first-boot catalogue gate needs a budget past the gate's own cap. */
async function bootLoomServer(
  configure: (env: NodeJS.ProcessEnv, tmpDir: string) => void,
  bootTimeoutMs = 20_000,
): Promise<BootedServer> {
  const tmpDir = mkdtempSync(join(tmpdir(), 'weaver-e2e-'));
  const weaverHome = join(tmpDir, 'home');
  const dbPath = join(tmpDir, 'db.sqlite');
  const repoPath = join(tmpDir, 'repo');
  mkdirSync(weaverHome, { recursive: true });
  makeRepo(repoPath);

  // Per-worker env: every spawned Loom process sees the same
  // WEAVER_HOME / WEAVER_DB so they share one database. The private WEAVER_HOME
  // also scopes the Tapestry control sockets, so a worker's terminals never
  // collide with another worker's or the user's real sessions. Set both the
  // socket directory and local runner explicitly because a suite launched
  // inside Loom inherits the production container's placement variables.
  // WEAVER_TAPESTRY_BIN points loom at the sibling supervisor binary built
  // alongside it.
  const childEnv: NodeJS.ProcessEnv = {
    ...process.env,
    WEAVER_HOME: weaverHome,
    WEAVER_DB: dbPath,
    WEAVER_TAPESTRY_DIR: join(weaverHome, 'sock'),
    WEAVER_TAPESTRY_BIN: join(CARGO_TARGET_DIR, 'debug', 'tapestry'),
    LOOM_RUNNER: 'local',
    RUST_LOG: 'loom=warn,weaver_core=warn',
    // Seed an operator: loom refuses to boot with no owner configured, and
    // loopback trust authenticates every test request as this primary user
    // (so the page is signed in without an OAuth round-trip).
    LOOM_OWNER_GITHUB: 'loom-e2e-owner',
  };
  // A suite launched from inside a real Loom session inherits that
  // session's scoped bearer. It belongs to another database and explicit
  // invalid credentials correctly cannot fall through to loopback trust.
  delete childEnv.LOOM_TOKEN;
  // Same leak, other direction: the production container points loom at
  // the deployed SPA bundle, which would shadow the freshly built bundle
  // this suite exists to exercise.
  delete childEnv.WEAVER_STATIC_DIR;
  configure(childEnv, tmpDir);

  // Bind to a random free port (0) and parse the actual port from stdout.
  const server: ChildProcess = spawn(LOOM_BINARY, ['server', 'run', '--addr', '127.0.0.1:0'], {
    env: childEnv,
    stdio: ['ignore', 'pipe', 'pipe'],
  });

  let baseUrl = '';
  let serverLog = '';
  await new Promise<void>((resolve, reject) => {
    const timer = setTimeout(
      () =>
        reject(
          new Error(`loom did not start in ${bootTimeoutMs / 1000}s. Output:\n${serverLog}`),
        ),
      bootTimeoutMs,
    );
    const onData = (chunk: Buffer) => {
      serverLog += chunk.toString();
      const m = serverLog.match(/listening on (http:\/\/[\d.]+:\d+)/);
      if (m && !baseUrl) {
        baseUrl = m[1];
        clearTimeout(timer);
        resolve();
      }
    };
    server.stdout!.on('data', onData);
    server.stderr!.on('data', onData);
    server.on('error', (err) => {
      clearTimeout(timer);
      reject(err);
    });
    server.on('exit', (code) => {
      if (!baseUrl) {
        clearTimeout(timer);
        reject(new Error(`loom exited with code ${code} before listening:\n${serverLog}`));
      }
    });
  });

  // Wait for the API to actually answer.
  let healthy = false;
  for (let i = 0; i < 50; i++) {
    try {
      const res = await fetch(`${baseUrl}/api/health`);
      if (res.ok) {
        healthy = true;
        break;
      }
    } catch {
      /* not ready */
    }
    await new Promise((r) => setTimeout(r, 100));
  }
  if (!healthy) throw new Error(`loom /api/health never returned ok:\n${serverLog}`);

  // Pin the Loom CLI subprocesses (setStatus, seedConversation, the
  // artifact helpers) at THIS server. `childEnv` spreads `process.env`, so
  // without this override they inherit any ambient `WEAVER_API` — e.g. when the
  // suite runs from inside a Loom session — and hit the wrong server, 404ing on
  // this server's branches.
  childEnv.WEAVER_API = baseUrl;

  // `shell` is no longer a builtin agent: define it as a command-less custom
  // agent (execs a bare login shell, hookless → `running` immediately). This
  // gives every test its cheap, deterministic no-op agent and must exist
  // before the `agent.default` patch below validates against it.
  await fetchJson(`${baseUrl}/api/agents/custom/create`, {
    method: 'POST',
    body: JSON.stringify({ name: 'shell', label: 'Shell' }),
  });

  // UI-created sessions should use a plain shell, never the real claude CLI.
  await fetchJson(`${baseUrl}/api/settings/patch`, {
    method: 'POST',
    body: JSON.stringify({ changes: { 'agent.default': 'shell' } }),
  });

  return { baseUrl, repoPath, childEnv, server, tmpDir };
}

/** Worker teardown for a booted server: delete every session (which kills its
 *  tapestry supervisor), stop the server, and remove temp dirs. Everything
 *  here is scoped to this worker's private WEAVER_HOME, so the user's real
 *  sessions are never touched. */
async function stopLoomServer(booted: BootedServer): Promise<void> {
  await deleteAllSessions(booted.baseUrl);
  await new Promise<void>((resolve) => {
    let done = false;
    const finish = () => {
      if (!done) {
        done = true;
        resolve();
      }
    };
    const force = setTimeout(() => {
      booted.server.kill('SIGKILL');
      finish();
    }, 5_000);
    booted.server.on('exit', () => {
      clearTimeout(force);
      finish();
    });
    booted.server.kill('SIGTERM');
  });
  rmSync(booted.tmpDir, { recursive: true, force: true });
}

export const test = base.extend<{ weaver: WeaverFixture }, WorkerFixtures>({
  // One loom server per worker, reused across all of that worker's tests. Booting
  // a server (build a throwaway repo, spawn `loom server run`) is the expensive part;
  // the per-test `weaver` fixture below just wipes sessions between tests so each
  // starts from a clean slate. Workers are fully isolated (own WEAVER_HOME/db and
  // port — the home also scopes the tapestry terminal sockets), so they run in
  // parallel safely — see playwright.config.ts.
  server: [
    async ({}, use) => {
      const booted = await bootLoomServer((env) => {
        // Keep the model lists deterministic: a background probe landing
        // mid-test would swap the catalogue a spec just read. The catalogue
        // has its own Rust coverage, plus the `catalogServer` fixture below
        // for the browser journey against a live probe.
        env.LOOM_CATALOG_DISABLED = '1';
      });
      await use(booted);
      await stopLoomServer(booted);
    },
    { scope: 'worker' },
  ],

  // A server with the catalogue enabled and every ACP harness pointed at the
  // `acp-catalog-fixture` adapter: stub `claude` and `cursor-agent` binaries
  // on PATH make those harnesses read as installed, and the per-harness ACP
  // command overrides make even a host's real CLIs probe the controlled
  // fixture, so the first-boot gate fills the catalogue hermetically before
  // the port opens. The model-picker spec drives the whole gate → probe →
  // picker → launch journey against it, through the cursor harness so the
  // probe's `parameterizedModelPicker` opt-in is exercised exactly as it is
  // live. The boot budget sits past the gate's 60s cap because a fall-through
  // opens the port that late.
  catalogServer: [
    async ({}, use) => {
      const adapter = join(CARGO_TARGET_DIR, 'debug', 'acp-catalog-fixture');
      const booted = await bootLoomServer((env, tmpDir) => {
        const stubDir = join(tmpDir, 'claude-stub');
        mkdirSync(stubDir, { recursive: true });
        for (const name of ['claude', 'cursor-agent']) {
          const stub = join(stubDir, name);
          writeFileSync(stub, '#!/bin/sh\nexec sleep 3600\n');
          chmodSync(stub, 0o755);
        }
        env.PATH = `${stubDir}${delimiter}${process.env.PATH}`;
        env.WEAVER_CLAUDE_ACP_CMD = adapter;
        env.WEAVER_CODEX_ACP_CMD = adapter;
        env.WEAVER_OPENCODE_ACP_CMD = adapter;
        env.WEAVER_CURSOR_ACP_CMD = adapter;
        env.WEAVER_ANTIGRAVITY_ACP_CMD = adapter;
      }, 90_000);
      await use(booted);
      await stopLoomServer(booted);
    },
    { scope: 'worker' },
  ],

  // Per-test handle on the worker's server. The server is reused; this fixture
  // just resets it to a clean slate after each test by deleting every session
  // (and its branch + worktree), so count-based assertions like "0 sessions" or
  // "exactly 2 cards" hold regardless of test order.
  weaver: async ({ server }, use) => {
    const { baseUrl, repoPath, childEnv } = server;
    let archiveSeeded = false;

    const fixture: WeaverFixture = {
      baseUrl,
      repoPath,

      async seedSession(opts) {
        return (await fetchJson(`${baseUrl}/api/sessions/launch`, {
          method: 'POST',
          body: JSON.stringify({
            goal: opts.goal,
            title: opts.title ?? opts.name,
            cwd: repoPath,
            agent: 'shell',
            name: opts.name,
            base: opts.base,
            parent_branch: opts.parent,
            claim_issue: opts.claimIssue,
          }),
        })) as Session;
      },

      seedArchivedSessions(count) {
        const sequence = `WITH RECURSIVE numbers(n) AS (
          SELECT 0 UNION ALL SELECT n + 1 FROM numbers WHERE n + 1 < ${count}
        )`;
        runPrivateSql(childEnv.WEAVER_DB!, `
          PRAGMA foreign_keys = ON;
          BEGIN;
          ${sequence}
          INSERT INTO branches (id, repo_root, branch, title, goal)
          SELECT 'archive-fixture-' || n, ${quoteSqlite(repoPath)}, 'archive-fixture-' || n,
                 'Task ' || (n - n % 2) || CASE WHEN n % 2 = 1 THEN ' / Follow-up' ELSE '' END,
                 'Archived goal ' || n || ' end'
          FROM numbers;
          ${sequence}
          INSERT INTO sessions (id, branch_id, work_dir, term_session, status, created_at)
          SELECT 'archive-fixture-' || n, 'archive-fixture-' || n, ${quoteSqlite(repoPath)}, '',
                 'archived', strftime('%Y-%m-%dT%H:%M:%SZ', '2024-01-01', n || ' seconds')
          FROM numbers;
          COMMIT;
        `);
        archiveSeeded = true;
      },

      async seedWatch(opts) {
        return (await fetchJson(`${baseUrl}/api/watches/create`, {
          method: 'POST',
          body: JSON.stringify({
            name: opts.name,
            agent: opts.agent,
            trigger: opts.trigger ?? {},
            scope: opts.scope ?? {},
            program: opts.program ?? 'builtin:status',
            params: opts.params ?? {},
            capabilities: opts.capabilities ?? ['observe', 'mark', 'escalate'],
          }),
        })) as Watch;
      },

      async seedIssue(session, title, body) {
        return (await fetchJson(`${baseUrl}/api/issues/create`, {
          method: 'POST',
          body: JSON.stringify({
            branch: session.branch.id,
            title,
            body: body ?? '',
          }),
        })) as Issue;
      },

      async seedBacklogIssue(repoRoot, title, body) {
        return (await fetchJson(`${baseUrl}/api/issues/backlog/create`, {
          method: 'POST',
          body: JSON.stringify({
            repo_root: repoRoot,
            title,
            body: body ?? '',
          }),
        })) as Issue;
      },

      async seedConversation(session, log) {
        // The conversation endpoint prefers a live agent transcript, but a
        // seeded `shell` session has none — so it falls back to the captured
        // `chat.json` under the configured log dir. Point that at a folder under
        // this worker's WEAVER_HOME (reaped in worker teardown, so no stray
        // /tmp/weaver-conv-* dirs leak across runs) and drop the log there,
        // slugging the branch the same way the server does.
        const logRoot = mkdtempSync(join(childEnv.WEAVER_HOME!, 'conv-'));
        await fetchJson(`${baseUrl}/api/settings/patch`, {
          method: 'POST',
          body: JSON.stringify({ changes: { 'session.log_dir': logRoot } }),
        });
        const slug = session.branch.branch.replace(/[^A-Za-z0-9._-]/g, '-');
        mkdirSync(join(logRoot, slug), { recursive: true });
        writeFileSync(join(logRoot, slug, 'chat.json'), JSON.stringify(log));
      },

      async seedSessionUpdate(target, source, text) {
        runPrivateSql(
          childEnv.WEAVER_DB!,
          `
          INSERT INTO conversation_inbox
            (delivery_key, branch_id, preferred_session_id, payload, source_session_id, interrupt_at)
          VALUES (${quoteSqlite(`e2e:${source.id}:${target.id}`)}, ${quoteSqlite(target.branch.id)},
            ${quoteSqlite(target.id)}, ${quoteSqlite(`Update from loom session ${source.id}\n\n${text}`)},
            ${quoteSqlite(source.id)}, strftime('%Y-%m-%dT%H:%M:%fZ', 'now', '+60 seconds'));`,
        );
      },

      async writeArtifact(session, name, content, opts) {
        // `loom artifacts write <name> -` reads content from stdin and appends
        // a revision to the branch resolved from $WEAVER_BRANCH (`--repo` makes
        // it repo-shared). The first write creates the envelope.
        const args = ['artifacts', 'write', name, '-'];
        if (opts?.title) args.push('--title', opts.title);
        if (opts?.kind) args.push('--kind', opts.kind);
        if (opts?.repo) args.push('--repo');
        execFileSync(LOOM_BINARY, args, {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          input: content,
          stdio: ['pipe', 'pipe', 'pipe'],
        });
      },

      async removeArtifact(session, name, opts) {
        const args = ['artifacts', 'delete', name];
        if (opts?.repo) args.push('--repo');
        execFileSync(LOOM_BINARY, args, {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          stdio: ['pipe', 'pipe', 'pipe'],
        });
      },

      async archiveArtifact(session, name, opts) {
        const args = ['artifacts', 'archive', name];
        if (opts?.repo) args.push('--repo');
        execFileSync(LOOM_BINARY, args, {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          stdio: ['pipe', 'pipe', 'pipe'],
        });
      },

      async restoreArtifact(session, name, opts) {
        const args = ['artifacts', 'restore', name];
        if (opts?.repo) args.push('--repo');
        execFileSync(LOOM_BINARY, args, {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          stdio: ['pipe', 'pipe', 'pipe'],
        });
      },

      async tagIssue(id, key, value) {
        return (await fetchJson(`${baseUrl}/api/issues/tags/set`, {
          method: 'POST',
          body: JSON.stringify({ id, key, value }),
        })) as Issue;
      },

      async listIssues(all = false) {
        return (await fetchJson(`${baseUrl}/api/issues/board`, {
          method: 'POST',
          body: JSON.stringify({ all }),
        })) as Issue[];
      },

      async getSession(id) {
        return (await fetchJson(`${baseUrl}/api/sessions/get`, {
          method: 'POST',
          body: JSON.stringify({ session: id }),
        })) as Session;
      },

      async listSessions() {
        return (await fetchJson(`${baseUrl}/api/sessions/list`, {
          method: 'POST',
          body: JSON.stringify({}),
        })) as Session[];
      },

      async archiveSession(id) {
        await fetchJson(`${baseUrl}/api/sessions/archive`, {
          method: 'POST',
          body: JSON.stringify({ session: id }),
        });
      },

      async setManaged(id, managedBy = 'watch-e2e') {
        runPrivateSql(
          childEnv.WEAVER_DB!,
          `UPDATE sessions SET managed_by = ${quoteSqlite(managedBy)} WHERE id = ${quoteSqlite(id)};`,
        );
      },

      async setCreator(id, username) {
        runPrivateSql(
          childEnv.WEAVER_DB!,
          `UPDATE sessions SET created_by = ${quoteSqlite(username)}, creator_kind = 'user', creator_subject = ${quoteSqlite(username)} WHERE id = ${quoteSqlite(id)};`,
        );
      },

      async hook(session, event) {
        // `loom hook` writes an `events` row keyed on the branch resolved
        // from $WEAVER_BRANCH; the loom monitor consumes it on its next tick.
        execFileSync(LOOM_BINARY, ['hook', '--event', event], {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          stdio: 'pipe',
        });
      },

      async setStatus(session, level, message) {
        // `loom status set` writes the branch's `attention` tag (clearing it
        // on `ok`) and current-state message, appending a typed channel item and
        // recording a `tag` event.
        const args = ['status', 'set', '--tag', level, ...(message ? ['--message', message] : [])];
        execFileSync(LOOM_BINARY, args, {
          env: { ...childEnv, WEAVER_BRANCH: session.branch.id },
          stdio: 'pipe',
        });
      },

      async setTag(session, key, value, opts) {
        await fetchJson(`${baseUrl}/api/sessions/tags/set`, {
          method: 'POST',
          body: JSON.stringify({
            key,
            value,
            note: opts?.note,
            by: opts?.by,
            session: session.id,
          }),
        });
      },

      async clearTag(session, key) {
        await fetchJson(`${baseUrl}/api/sessions/tags/delete`, {
          method: 'POST',
          body: JSON.stringify({ key, session: session.id }),
        });
      },

      async mark(session, level, opts) {
        await fixture.setTag(session, 'triage', level, {
          note: opts?.note,
          by: opts?.by ?? 'manual',
        });
      },
    };

    // The daemon seeds the builtin watches at boot; clear them (and anything a
    // crashed prior test left) so every test starts from a deterministic empty
    // panel regardless of ordering.
    await deleteAllWatches(baseUrl);
    deleteAllAutomationRuns(childEnv.WEAVER_DB!);
    deleteUserPreferences(childEnv.WEAVER_DB!);

    await use(fixture);

    // Reset for the next test in this worker.
    if (archiveSeeded) {
      runPrivateSql(childEnv.WEAVER_DB!, `
        PRAGMA foreign_keys = ON;
        DELETE FROM branches WHERE id GLOB 'archive-fixture-*';
      `);
    }
    await deleteAllSessions(baseUrl);
    deleteAllAutomationRuns(childEnv.WEAVER_DB!);
    deleteUserPreferences(childEnv.WEAVER_DB!);
    await deleteAllWatches(baseUrl);
    await deleteAllIssues(baseUrl);
  },
});

export { expect };
