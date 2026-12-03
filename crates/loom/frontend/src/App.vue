<script setup lang="ts">
import { computed, provide, ref, watch } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import AppRail from './components/AppRail.vue';
import ConfirmDialog from './components/ConfirmDialog.vue';
import ShortcutHelp from './components/ShortcutHelp.vue';
import StatusBar from './components/StatusBar.vue';
import { me } from './auth';
import {
  useCommandRegistry,
  useCommandDispatcher,
  useCommandScope,
  type Command,
} from './lib/commands';
import { acceptConfirmation, cancelConfirmation, confirmation } from './lib/confirmation';
import { sessionChromeKey, useFleet, type SessionChrome } from './lib/sessionsStore';
import { clearFleetLink, primeFleetLink } from './lib/fleetLink';

// The workbench shell (docs/loom-ui.md): nav rail on the left, a thin status
// bar pinned to the bottom, and the view filling everything between — no top
// app bar. `main` is a flex column so a full-height view (session detail,
// file browser) can `flex-1 min-h-0` to fill it exactly, while list views
// simply grow and let `main` scroll. It is also the containing block for the
// view's absolutely positioned descendants: Tailwind's `sr-only` labels are
// absolute with no positioned ancestor, so without this they extend the
// document's scroll height and let the shell scroll away behind the status bar.
//
// Until the caller is authenticated we render the view bare (no rail/status
// bar) — the router guard keeps that view on the login screen.
const authed = computed(() => me.authenticated);

// One fleet poll for the whole app, owned here at the shell. The session list,
// the status bar, and the detail page all read the same shared snapshot
// (lib/sessionsStore) instead of each polling /api/sessions on their own — so a
// view paints from cache the instant it mounts (no empty-state flash, no
// refetch round-trip) and there is exactly one request per tick. Start it once
// authenticated; stop on sign-out so the login screen never polls.
const { startFleetPoll, findSessionChrome } = useFleet();
const route = useRoute();
const router = useRouter();
const onActiveSessionList = () =>
  route.matched.length > 0 && route.path === '/' && route.query.history !== 'true';

// The fleet-link snapshot (lib/fleetLink) primes alongside: the shell's
// "Sessions" links target the operator's saved selections, so it must be
// loaded before the session list is ever opened, and dropped on sign-out so a
// different operator's links never inherit it.
watch(
  authed,
  (ok, _, onCleanup) => {
    if (ok) {
      onCleanup(startFleetPoll(onActiveSessionList));
      primeFleetLink();
    } else {
      clearFleetLink();
    }
  },
  { immediate: true },
);

// The browser tab title tracks what you're looking at, composed here in one
// place so every route reads "Loom - <Section>" consistently and several open
// loom tabs are tellable apart at a glance. The section comes from (in priority
// order): the live session name on a `/s/:id` page (falling back to its branch
// name), else the route's declared `meta.title`. The session name is read from the shared fleet
// snapshot — the same source the page header uses — so a rename reflects on the
// next poll and a deep link shows the base title only until that row arrives (no
// wrong-name flash, just a late refine).
const commands = useCommandRegistry();
const globalCommands = computed<Command[]>(() =>
  [
    {
      id: 'global.help',
      label: 'Show keyboard shortcuts',
      keys: ['?'],
      hint: true,
      run: commands.toggleHelp,
    },
    {
      id: 'global.sessions',
      label: 'Go to Sessions',
      keys: ['g s'],
      run: () => void router.push('/'),
    },
    {
      id: 'global.channels',
      label: 'Go to Channels',
      keys: ['g c'],
      run: () => void router.push('/channels'),
    },
    {
      id: 'global.issues',
      label: 'Go to backlog',
      keys: ['g i'],
      run: () => void router.push('/issues'),
    },
    {
      id: 'global.watches',
      label: 'Go to Watches',
      keys: ['g w'],
      run: () => void router.push('/watches'),
    },
    {
      id: 'global.shell',
      label: 'Go to Shell',
      keys: ['g h'],
      run: () => void router.push('/shell'),
    },
    {
      id: 'global.settings',
      label: 'Go to Settings',
      keys: ['g ,'],
      run: () => void router.push('/settings'),
    },
    {
      id: 'global.new-session',
      label: 'New session',
      keys: ['n'],
      run: () => void router.push('/sessions/new'),
    },
  ].filter((command) => command.id !== 'global.shell' || me.role === 'admin'),
);
useCommandScope('global', 'Global', globalCommands, -100);
useCommandDispatcher();
const sessionChrome = ref<SessionChrome | null>(null);
provide(sessionChromeKey, sessionChrome);

const BASE_TITLE = 'Loom';
function withSection(section?: string | null): string {
  return section ? `${BASE_TITLE} - ${section}` : BASE_TITLE;
}
const docTitle = computed(() => {
  const id = route.params.id;
  if (typeof route.params.path === 'string') return withSection(route.params.path);
  if (typeof id === 'string' && route.path.startsWith(`/s/${id}`)) {
    const session = findSessionChrome(id, sessionChrome.value);
    return withSection(session?.branch.title || session?.branch.name);
  }
  return withSection(route.meta.title as string | undefined);
});
watch(docTitle, (t) => (document.title = t), { immediate: true });
watch(
  () => route.fullPath,
  () => cancelConfirmation(),
);

// Views kept alive across navigation so returning is instant — no remount, no
// refetch flash, no entrance-animation replay. The list views return exactly as
// left (scroll, filter, the open create form); the session detail page returns
// to its warm terminal (scrollback intact, no reconnect).
const CACHED_VIEWS = [
  'SessionList',
  'Channels',
  'Issues',
  'Watches',
  'SessionDetail',
  'SessionLaunch',
];

// Cache key per cached instance. List views are singletons (keyed by their
// stable path); the session detail is keyed per session id so each session gets
// its own instance — flipping to a *different* session never reuses the wrong
// terminal. `:max` (below) bounds the LRU. What a cached detail holds open while
// off-screen is its terminal *WebSocket* (kept warm on purpose — that's the
// snappiness win, and WebSockets ride a separate connection pool from HTTP); its
// status SSEs are paused on deactivate (see SessionDetail/SessionConversation),
// so idle EventSources don't accumulate against the browser's ~6 per-origin
// HTTP/1.1 cap. max=4 therefore bounds warm terminals — memory, the xterm WebGL
// contexts (browsers cap those too), and server-side PTYs — keeping the common
// set warm (the fleet plus the current session, with headroom) while older
// details evict and tear down their socket. The fourth slot keeps an in-progress
// launch draft alive while its profile is edited in Settings. An evicted list
// remounts instantly from the store cache, so list eviction is invisible — the
// cap is really there to bound the detail terminals.
const KEEP_ALIVE_MAX = 4;
function cacheKey(route: { path: string; params: Record<string, string | string[]> }): string {
  if (typeof route.params.path === 'string') return `file:${route.params.id}`;
  // Every `/s/:id…` path (the work tabs and the Artifacts deep-links) is the
  // same SessionDetail instance, so they share one cache key — switching to
  // artifacts and back is a tab flip on the warm page, never a remount.
  const id = route.params.id;
  if (typeof id === 'string' && route.path.startsWith(`/s/${id}`)) return `s:${id}`;
  // A watch id selects the right pane of one master/detail workbench. Keep the
  // list instance stable while its route-backed cursor moves.
  if (route.path === '/watches' || route.path.startsWith('/watches/')) return '/watches';
  if (route.path === '/channels' || route.path.startsWith('/channels/')) return '/channels';
  return route.path;
}
</script>

<template>
  <router-view v-if="!authed" />
  <div
    v-else
    data-ui="terminal"
    class="flex h-dvh flex-col overflow-hidden bg-canvas font-sans text-fg sm:flex-row"
  >
    <AppRail />
    <div class="flex min-h-0 min-w-0 flex-1 flex-col">
      <main class="relative flex min-h-0 flex-1 flex-col overflow-auto">
        <router-view v-slot="{ Component, route }">
          <keep-alive :include="CACHED_VIEWS" :max="KEEP_ALIVE_MAX">
            <component :is="Component" :key="cacheKey(route)" />
          </keep-alive>
        </router-view>
      </main>
      <StatusBar />
    </div>
  </div>
  <ConfirmDialog
    :open="confirmation.open"
    :title="confirmation.title"
    :description="confirmation.description"
    :confirm-label="confirmation.confirmLabel"
    :danger="confirmation.danger"
    :busy="confirmation.busy"
    :error="confirmation.error"
    @confirm="acceptConfirmation"
    @cancel="cancelConfirmation"
  >
    <label
      v-if="confirmation.optionLabel"
      class="flex items-center gap-2 text-sm text-muted"
      data-testid="confirm-dialog-option"
    >
      <input v-model="confirmation.optionChecked" type="checkbox" />
      {{ confirmation.optionLabel }}
    </label>
  </ConfirmDialog>
  <ShortcutHelp />
</template>
