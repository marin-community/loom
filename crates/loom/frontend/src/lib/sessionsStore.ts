import { computed, ref, watch, type InjectionKey, type Ref } from 'vue';
import {
  getArchivedSessionCounts,
  getSessionLayout,
  listSessionSummaries,
  listUnmatchedRuns,
} from '../api';
import { openTopic } from './eventStream';
import type { ArchivedSessionCounts } from '../api/generated';
import type { AutomationRun, Session, SessionLayout, SessionSummary } from '../types';

// One shared snapshot of the fleet. The session list, the status bar, and the
// detail-page tab title all read from here instead of each polling the fleet on
// their own. This store intentionally holds SessionSummary rows, not full
// Session resources: opening a page or row disclosure fetches its detail on
// demand, so the three-second poll never transfers goals, launch snapshots, MCP
// policy, runtime identifiers, or other detail-only fields.
//
// This is the thin-client pattern the rest of loom follows (docs/loom-ui.md):
// the view is a projection of REST state, never a separate browser-local truth.

const activeSessions = ref<SessionSummary[]>([]);
const archivedCounts = ref<ArchivedSessionCounts | null>(null);
const runs = ref<AutomationRun[]>([]);
const layout = ref<SessionLayout | null>(null);
const resourceErrors = ref<Partial<Record<'sessions' | 'history' | 'runs' | 'layout', string>>>({});
// Last fetch reached the server? Drives the status bar's online dot; the cached
// counts dim rather than vanish while the server is briefly unreachable.
const online = ref(true);
// The mailbox cursor is view state, but the persistent status line also needs
// to describe the row under that cursor. Session detail routes use their own
// route id; this value is consulted only while the Sessions route is active.
const focusedSessionId = ref('');

let inflight: Promise<void> | null = null;
let refreshRequested = false;

// Coalesce fleet refreshes. A request arriving mid-refresh queues one more
// snapshot so mutations made during the read still reach the view.
async function refreshActive(): Promise<void> {
  refreshRequested = true;
  if (inflight) return inflight;
  inflight = (async () => {
    while (refreshRequested) {
      refreshRequested = false;
      const requests = [
        listSessionSummaries({ automation: true }).then((next) => {
          const previousIds = new Set(activeSessions.value.map(({ id }) => id));
          activeSessions.value = next;
          if (previousIds.size !== next.length || next.some(({ id }) => !previousIds.has(id))) {
            void loadArchivedCounts();
          }
        }),
        getSessionLayout().then((next) => {
          layout.value = next;
        }),
      ];
      const resources = ['sessions', 'layout'] as const;
      const results = await Promise.allSettled(requests);
      const nextErrors = { ...resourceErrors.value };
      results.forEach((result, index) => {
        const resource = resources[index];
        if (result.status === 'rejected') {
          nextErrors[resource] = (result.reason as Error).message;
        } else {
          delete nextErrors[resource];
        }
      });
      resourceErrors.value = nextErrors;
      // One auxiliary projection can fail without declaring the server offline.
      online.value = results.some((result) => result.status === 'fulfilled');
    }
  })().finally(() => {
    inflight = null;
    // Cover the promise-resolution microtask gap between the loop's final
    // condition check and this cleanup.
    if (refreshRequested) void refreshActive();
  });
  return inflight;
}

function fleetResource(request: () => Promise<void>) {
  const loading = ref(false);
  const error = ref('');
  let inflight: Promise<void> | null = null;
  function load(): Promise<void> {
    if (inflight) return inflight;
    loading.value = true;
    inflight = request()
      .then(() => {
        error.value = '';
      })
      .catch((cause) => {
        error.value = (cause as Error).message;
      })
      .finally(() => {
        inflight = null;
        loading.value = false;
      });
    return inflight;
  }
  return { loading, error, load };
}

const { error: historyError, load: loadArchivedCounts } = fleetResource(async () => {
  archivedCounts.value = await getArchivedSessionCounts();
});
const { error: runsError, load: loadRuns } = fleetResource(async () => {
  runs.value = await listUnmatchedRuns('active');
});
const fleetErrors = computed(() => ({
  ...resourceErrors.value,
  ...(historyError.value ? { history: historyError.value } : {}),
  ...(runsError.value ? { runs: runsError.value } : {}),
}));

export function useRunHistory() {
  const runs = ref<AutomationRun[]>([]);
  const { loading, error, load } = fleetResource(async () => {
    runs.value = await listUnmatchedRuns('history');
  });
  return { runs, loading, error, load };
}

async function refresh(): Promise<void> {
  await refreshActive();
  await loadArchivedCounts();
}

export type SessionChrome = Pick<Session, 'id' | 'github_issue'> & {
  branch: Pick<Session['branch'], 'title' | 'name' | 'github'>;
};

export const sessionChromeKey: InjectionKey<Ref<SessionChrome | null>> = Symbol('session chrome');

function findSessionChrome(
  id: string,
  detail: SessionChrome | null | undefined,
): SessionChrome | undefined {
  return (
    activeSessions.value.find((session) => session.id === id) ??
    (detail?.id === id ? detail : undefined)
  );
}

function focusSession(id: string): void {
  focusedSessionId.value = id;
}

const POLL_MS = 3000;

function startFleetPoll(includeRuns: () => boolean): () => void {
  function refreshVisibleFleet(): void {
    if (document.hidden) return;
    void refreshActive();
    if (!archivedCounts.value) void loadArchivedCounts();
    if (includeRuns()) void loadRuns();
  }
  refreshVisibleFleet();
  const stopRouteWatch = watch(includeRuns, (enabled) => {
    if (enabled && !document.hidden) void loadRuns();
  });
  const timer = window.setInterval(refreshVisibleFleet, POLL_MS);
  document.addEventListener('visibilitychange', refreshVisibleFleet);
  const layoutEvents = openTopic('layout');
  layoutEvents.on('session_layout', refreshVisibleFleet);
  return () => {
    clearInterval(timer);
    stopRouteWatch();
    document.removeEventListener('visibilitychange', refreshVisibleFleet);
    layoutEvents.close();
  };
}

export function useFleet() {
  return {
    sessions: activeSessions,
    activeSessions,
    archivedCounts,
    runs,
    loadRuns,
    layout,
    resourceErrors: fleetErrors,
    online,
    focusedSessionId,
    focusSession,
    refresh,
    findSessionChrome,
    startFleetPoll,
  };
}
