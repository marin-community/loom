import type { Page } from '@playwright/test';
import { expect, test, deferred } from '../fixtures/weaver';

interface Group {
  id: string;
  name: string;
  session_ids: string[];
}

interface Layout {
  revision: number;
  spaces: {
    id: string;
    system_key: string | null;
    groups: Group[];
  }[];
}

async function getLayout(baseUrl: string): Promise<Layout> {
  const response = await fetch(`${baseUrl}/api/session_layout/get`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({}),
  });
  expect(response.ok).toBe(true);
  return (await response.json()) as Layout;
}

async function move(baseUrl: string, sessionId: string, groupId: string, beforeSessionId?: string) {
  const current = await getLayout(baseUrl);
  const response = await fetch(`${baseUrl}/api/session_layout/move`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      session_ids: [sessionId],
      destination_group_id: groupId,
      before_session_id: beforeSessionId,
      expected_revision: current.revision,
    }),
  });
  const body = await response.text();
  expect(response.ok, body).toBe(true);
}

async function pointerDragToGroup(page: Page, sessionId: string, groupId: string) {
  const grip = page.locator(`[data-session-id="${sessionId}"] [data-testid="session-drag"]`);
  const target = page.locator(`[data-group-id="${groupId}"]`);
  const sourceBox = await grip.boundingBox();
  const targetBox = await target.boundingBox();
  expect(sourceBox).not.toBeNull();
  expect(targetBox).not.toBeNull();
  await page.mouse.move(sourceBox!.x + sourceBox!.width / 2, sourceBox!.y + sourceBox!.height / 2);
  await page.mouse.down();
  await page.mouse.move(targetBox!.x + targetBox!.width / 2, targetBox!.y + targetBox!.height - 8, {
    steps: 16,
  });
  await page.mouse.up();
}

async function seedAutomationSession(baseUrl: string, repoPath: string): Promise<{ id: string }> {
  const response = await fetch(`${baseUrl}/api/sessions/launch`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      goal: 'Automation fleet task',
      title: 'automation-task',
      cwd: repoPath,
      agent: 'shell',
      name: 'automation-task',
      class: 'automation',
    }),
  });
  expect(response.ok).toBe(true);
  const created = (await response.json()) as { id: string };
  // A launch returns while provisioning still runs in the background; the
  // layout fixtures below assume the live worktree.
  const deadline = Date.now() + 15_000;
  for (;;) {
    const settled = (await fetch(`${baseUrl}/api/sessions/get`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session: created.id }),
    }).then((r) => r.json())) as { status: string };
    if (settled.status !== 'launching') return created;
    if (Date.now() > deadline) throw new Error('seedAutomationSession: stuck launching');
    await new Promise((resolve) => setTimeout(resolve, 50));
  }
}

// A waiter for the preferences patch that saves one workbench key, so a test
// can observe the save itself rather than racing the server round trip.
function savedPreferenceResponse(page: Page, key: string, value: string | null) {
  return page.waitForResponse(
    (response) =>
      response.ok() &&
      new URL(response.url()).pathname === '/api/preferences/patch' &&
      (response.request().postDataJSON() as { changes?: Record<string, unknown> })?.changes?.[
        key
      ] === value,
  );
}

let failedRunProfileSequence = 0;

async function createFailedRun(baseUrl: string) {
  const profile = `failed-run-${++failedRunProfileSequence}`;
  const profileResponse = await fetch(`${baseUrl}/api/profiles/create`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      name: profile,
      description: 'Playwright failed automation run',
      agent_kind: 'shell',
      model: '',
      effort: '',
      protocol: 'terminal',
      mode: 'auto',
      class: 'automation',
      strict: true,
      env_clear: true,
      ambient_allowlist: [],
      max_concurrent: 0,
      prelude: 'none',
      restricted: false,
      runtime_permissions: [],
      mcp_access: { mode: 'none', groups: [] },
    }),
  });
  expect(profileResponse.ok, await profileResponse.text()).toBe(true);

  const response = await fetch(`${baseUrl}/api/runs/create`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({
      profile,
      idempotency_key: `failed-workbench-${Date.now()}`,
      source: 'ops',
      session: {
        cwd: '/definitely/missing/automation-repo',
        title: 'failed-automation-task',
        goal: 'Exercise launch failure visibility',
      },
    }),
  });
  expect(response.ok).toBe(false);
  await expect
    .poll(async () => {
      const runs = (await (
        await fetch(`${baseUrl}/api/runs/list`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({}),
        })
      ).json()) as {
        status: string;
      }[];
      return runs[0]?.status;
    })
    .toBe('failed');
}

test.describe('durable session workbench', () => {
  test.afterEach(async ({ page }) => {
    await page.unrouteAll({ behavior: 'ignoreErrors' });
  });

  test('session rows render while automation runs are loading', async ({ page, weaver }) => {
    const session = await weaver.seedSession({ goal: 'Show a session', name: 'visible-task' });
    const { promise: pending, resolve: release } = deferred();
    await page.route('**/api/runs/list', async (route) => {
      await pending;
      await route.continue();
    });

    try {
      const runsRequest = page.waitForRequest('**/api/runs/list');
      await page.goto(weaver.baseUrl);
      expect((await runsRequest).postDataJSON()).toEqual({ scope: 'active', unmatched: true });
      await expect(page.locator(`[data-session-id="${session.id}"]`)).toBeVisible();
    } finally {
      release();
    }
  });

  test('loads automation history only on the history view', async ({ page, weaver }) => {
    const session = await weaver.seedSession({ goal: 'Open detail', name: 'detail-task' });
    const runsRequests: unknown[] = [];
    page.on('request', (request) => {
      if (request.url().endsWith('/api/runs/list')) runsRequests.push(request.postDataJSON());
    });
    await page.goto(`${weaver.baseUrl}/s/${session.id}`);
    await expect(page.getByRole('heading', { name: 'detail-task' })).toBeVisible();
    expect(runsRequests).toEqual([]);

    const historyRequest = page.waitForRequest('**/api/runs/list');
    await page.goto(`${weaver.baseUrl}/?history=true`);
    expect((await historyRequest).postDataJSON()).toEqual({ scope: 'history', unmatched: true });
  });

  test('creator scope keeps mine and Ops while hiding other users', async ({ page, weaver }) => {
    const mine = await weaver.seedSession({
      goal: 'My interactive work',
      name: 'mine-task',
    });
    const other = await weaver.seedSession({
      goal: "Another operator's work",
      name: 'other-task',
    });
    await weaver.setCreator(other.id, 'other-operator');
    const ops = await seedAutomationSession(weaver.baseUrl, weaver.repoPath);
    await createFailedRun(weaver.baseUrl);

    await page.goto(weaver.baseUrl);
    const spaces = page.locator('[data-testid="space-tabs-scroll"] [data-space-id]');
    await expect(spaces.first()).toContainText('Later');

    await page.getByTestId('creator-filter').selectOption('mine-and-ops');
    await expect(page).toHaveURL(/creator=mine-and-ops/);
    await expect(page.locator(`[data-session-id="${mine.id}"]`)).toBeVisible();
    await expect(page.locator(`[data-session-id="${ops.id}"]`)).toBeVisible();
    await expect(page.locator(`[data-session-id="${other.id}"]`)).toHaveCount(0);

    await page.reload();
    await expect(page.getByTestId('creator-filter')).toHaveValue('mine-and-ops');
    await page.getByTestId('creator-filter').selectOption('mine');
    await page.getByTestId('attention-view').click();
    await expect(page.getByTestId('automation-run-only')).toContainText('Launch failed');
    await page.getByTestId('creator-filter').selectOption('other-users');
    await expect(page.getByTestId('automation-run-only')).toHaveCount(0);
    await page.getByTestId('all-view').click();
    await expect(page.locator(`[data-session-id="${mine.id}"]`)).toHaveCount(0);
    await expect(page.locator(`[data-session-id="${ops.id}"]`)).toHaveCount(0);
    await expect(page.locator(`[data-session-id="${other.id}"]`)).toBeVisible();
  });

  test('terminal mailbox commands navigate rows without stealing text input', async ({
    page,
    weaver,
  }) => {
    const firstSession = await weaver.seedSession({
      goal: 'First keyboard-operated task',
      name: 'keyboard-mailbox-one',
    });
    const secondSession = await weaver.seedSession({
      goal: 'Second keyboard-operated task',
      name: 'keyboard-mailbox-two',
    });
    await weaver.seedSession({
      goal: 'Third keyboard-operated task',
      name: 'keyboard-mailbox-three',
    });
    await page.route('**/api/sessions/summary/list', async (route) => {
      const response = await route.fetch();
      const summaries = (await response.json()) as Array<{
        id: string;
        github_repo: string | null;
        github_issue: { repo: string; number: number } | null;
        branch: Record<string, unknown>;
      }>;
      await route.fulfill({
        response,
        json: summaries.map((summary) => {
          const number =
            summary.id === firstSession.id ? 238 : summary.id === secondSession.id ? 239 : null;
          if (!number) return summary;
          const needsAction = number === 239;
          return {
            ...summary,
            github_repo: 'marin-community/loom',
            github_issue: {
              repo: 'marin-community/loom',
              number: number === 238 ? 670 : 671,
            },
            branch: {
              ...summary.branch,
              github: {
                pr_number: number,
                pr_url: `https://github.com/marin-community/loom/pull/${number}`,
                pr_state: 'OPEN',
                pr_title: `Mailbox PR ${number}`,
                is_draft: false,
                review_decision: needsAction ? 'CHANGES_REQUESTED' : 'APPROVED',
                checks: needsAction ? 'failing' : 'passing',
                mergeable: needsAction ? 'CONFLICTING' : 'MERGEABLE',
                merged_at: null,
                head_sha: `head-${number}`,
                head_updated_at: new Date(
                  Date.now() - (needsAction ? 2 * 60 * 60 * 1000 : 10 * 60 * 1000),
                ).toISOString(),
                fetched_at: new Date().toISOString(),
              },
            },
          };
        }),
      });
    });

    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(weaver.baseUrl);
    const rows = page.locator('[data-testid="session-card"]');
    await expect(rows).toHaveCount(3);
    const firstPr = rows.nth(0).getByRole('link', { name: 'PR #238' });
    await expect(firstPr).toBeVisible();
    await expect(firstPr).toHaveAttribute(
      'href',
      'https://github.com/marin-community/loom/pull/238',
    );
    await expect(rows.nth(0).getByTestId('github-compact')).toContainText('OK');
    await expect(rows.nth(0).getByTestId('github-head-age')).toHaveText('10m');
    await expect(rows.nth(2).getByTestId('github-compact')).toHaveCount(0);
    await expect(page.locator('html')).toHaveClass(/dark/);
    await expect(page.locator('[data-cursor="true"]')).toHaveCount(1);
    const preview = page.getByTestId('session-mailbox-preview');
    await expect(preview).toBeVisible();
    await expect(preview).toContainText('keyboard-mailbox-one');
    await expect(preview).toContainText('First keyboard-operated task');
    await expect(preview.getByTestId('session-mailbox-task')).not.toHaveAttribute('open');
    await preview.getByTestId('session-mailbox-task').click();
    await expect(preview.getByTestId('session-mailbox-task')).toHaveAttribute('open');
    const githubStatus = page.getByTestId('status-bar-github');
    await expect(githubStatus).toContainText('PR #238');
    await expect(githubStatus).toContainText('Issue #670');
    await expect(githubStatus.getByTestId('status-bar-pr-signal')).toHaveCount(0);

    // Leave any browser-restored form focus before exercising application
    // commands; character shortcuts deliberately never steal input.
    await rows.nth(0).locator('[data-session-primary]').focus();
    await page.keyboard.press('Shift+/');
    const help = page.getByTestId('shortcut-help');
    await expect(help).toBeVisible();
    await expect(help.locator('[data-command-id="sessions.cursor-down"]')).toBeVisible();
    await expect(help.locator('[data-command-id="global.sessions"]')).toBeVisible();
    await page.keyboard.press('Tab');
    await expect(help.getByRole('button', { name: 'Close' })).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(help).toHaveCount(0);

    const firstId = await rows.nth(0).getAttribute('data-session-id');
    const secondId = await rows.nth(1).getAttribute('data-session-id');
    await page.keyboard.press('j');
    await expect(page.locator('[data-cursor="true"]')).toHaveAttribute(
      'data-session-id',
      secondId!,
    );
    await expect(
      page.locator(`[data-session-id="${secondId}"] [data-session-primary]`),
    ).toBeFocused();
    await expect(preview).toContainText('keyboard-mailbox-two');
    await expect(preview).toContainText('Second keyboard-operated task');
    await expect(githubStatus).toContainText('PR #239');
    await expect(githubStatus).toContainText('Issue #671');
    await expect(githubStatus).toContainText('changes');
    await expect(githubStatus).toContainText('CI fail');
    await expect(githubStatus).toContainText('conflict');

    await page.keyboard.press('x');
    await expect(
      page.locator(`[data-session-id="${secondId}"]`).getByRole('checkbox'),
    ).toBeChecked();
    await page.keyboard.press('o');
    await expect(
      page.locator(`[data-session-id="${secondId}"]`).getByTestId('session-preview'),
    ).toBeVisible();

    await page.keyboard.press('g');
    await expect(page.getByTestId('command-chord')).toContainText('g');
    await page.keyboard.press('g');
    await expect(page.locator('[data-cursor="true"]')).toHaveAttribute('data-session-id', firstId!);

    await page.keyboard.press('/');
    const search = page.getByTestId('fleet-search');
    await expect(search).toBeFocused();
    await page.keyboard.type('j');
    await expect(search).toHaveValue('j');

    await search.fill('');
    await page.getByTestId('status-bar').click();
    await page.keyboard.press('g');
    await page.keyboard.press('i');
    await expect(page).toHaveURL(`${weaver.baseUrl}/issues`);
    await page.keyboard.press('g');
    await page.keyboard.press('s');
    await expect(page).toHaveURL(weaver.baseUrl + '/');
  });

  test('fleet polling stays compact and the cursor preview loads one detail', async ({
    page,
    weaver,
  }) => {
    const goal = 'Full operator context fetched only after disclosure';
    const session = await weaver.seedSession({
      goal,
      name: 'compact-fleet-row',
    });
    // The fleet poll's filters are operands now, so the assertion reads the
    // request body where it used to read the query string. `postDataJSON` only
    // after the path matches — it throws on a non-JSON body.
    const summaryResponse = page.waitForResponse((response) => {
      if (
        response.request().method() !== 'POST' ||
        new URL(response.url()).pathname !== '/api/sessions/summary/list'
      ) {
        return false;
      }
      const operands = (response.request().postDataJSON() ?? {}) as {
        archived?: boolean;
        automation?: boolean;
      };
      return operands.archived === false && operands.automation === true;
    });
    const detailRequests: string[] = [];
    page.on('request', (request) => {
      const url = new URL(request.url());
      if (request.method() !== 'POST' || url.pathname !== '/api/sessions/get') {
        return;
      }
      const operands = (request.postDataJSON() ?? {}) as { session?: string };
      if (operands.session === session.id) detailRequests.push(url.pathname);
    });

    await page.goto(weaver.baseUrl);
    const summary = (await (await summaryResponse).json()) as Array<
      Record<string, unknown> & { id: string; branch: Record<string, unknown> }
    >;
    const rowSummary = summary.find((candidate) => candidate.id === session.id)!;
    expect(rowSummary.branch.goal).toBeUndefined();
    expect(rowSummary.resolved_launch).toBeUndefined();

    const row = page.locator(`[data-session-id="${session.id}"]`);
    await expect(row).toBeVisible();
    await expect.poll(() => detailRequests).toEqual(['/api/sessions/get']);
    await expect(page.getByTestId('session-mailbox-preview')).toContainText(goal);

    await row.getByTestId('session-details-toggle').click();
    expect(detailRequests).toEqual(['/api/sessions/get']);
    await expect(row.getByTestId('session-preview')).toContainText(goal);
  });

  test('session notes ride the mailbox side pane', async ({ page, weaver }) => {
    const session = await weaver.seedSession({
      goal: 'Carry a user memo',
      name: 'pane-notes',
    });
    const setNotes = (notes: string) =>
      fetch(`${weaver.baseUrl}/api/sessions/update`, {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ session: session.id, notes }),
      });
    expect((await setNotes('deploy env: staging first')).ok).toBe(true);

    await page.goto(weaver.baseUrl);
    const preview = page.getByTestId('session-mailbox-preview');
    await expect(preview).toContainText('pane-notes');

    // The memo is an always-visible editable box under TASK — never a
    // placeholder for an unloaded detail, so an edit can't blind-save over
    // one. Edits autosave and the pane refreshes its cached detail in place.
    const field = preview.getByLabel('Session notes');
    const task = preview.getByRole('heading', { name: 'TASK' });
    await expect(field).toHaveValue('deploy env: staging first');
    expect((await field.boundingBox())!.y).toBeGreaterThan((await task.boundingBox())!.y);

    await field.fill('deploy env: prod only');
    await expect
      .poll(async () => (await weaver.getSession(session.id)).notes)
      .toBe('deploy env: prod only');
    await expect(field).toHaveValue('deploy env: prod only');
  });

  test('row actions menu paints above the rows it drops across', async ({ page, weaver }) => {
    await weaver.seedSession({ goal: 'Row hosting the open menu', name: 'menu-host' });
    await weaver.seedSession({ goal: 'Row the menu drops across', name: 'menu-neighbour' });

    await page.goto(weaver.baseUrl);
    const rows = page.locator('[data-testid="session-card"]');
    await expect(rows).toHaveCount(2);

    // Expand the first row's Details panel, then open its ⋯ menu. The panel
    // and the next row's Details button come later in the DOM, so the menu
    // must out-stack them, not hide behind them.
    await rows.nth(0).getByTestId('session-details-toggle').click();
    await expect(rows.nth(0).getByTestId('session-preview')).toBeVisible();
    await rows.nth(0).getByTestId('row-actions').click();
    const menu = page.getByTestId('row-actions-menu');
    await expect(menu).toBeVisible();

    const menuBox = await menu.boundingBox();
    expect(menuBox).not.toBeNull();
    for (const covered of [
      rows.nth(0).getByTestId('session-preview'),
      rows.nth(1).getByTestId('session-details-toggle'),
    ]) {
      const box = await covered.boundingBox();
      expect(box).not.toBeNull();
      const left = Math.max(box!.x, menuBox!.x);
      const right = Math.min(box!.x + box!.width, menuBox!.x + menuBox!.width);
      const top = Math.max(box!.y, menuBox!.y);
      const bottom = Math.min(box!.y + box!.height, menuBox!.y + menuBox!.height);
      expect(right - left).toBeGreaterThan(0);
      expect(bottom - top).toBeGreaterThan(0);
      const point = { x: (left + right) / 2, y: (top + bottom) / 2 };
      const topElementIsMenu = await page.evaluate(({ x, y }) => {
        const element = document.elementFromPoint(x, y);
        return element?.closest('[data-testid="row-actions-menu"]') != null;
      }, point);
      expect(topElementIsMenu).toBe(true);
    }
  });

  test('session details persist a GitHub access override', async ({ page, weaver }) => {
    const session = await weaver.seedSession({
      goal: 'Adjust repository access',
      name: 'github-access',
    });

    await page.goto(`${weaver.baseUrl}/s/${session.id}`);
    await page.getByRole('button', { name: 'Details ⋯' }).click();
    await page.getByLabel('GitHub repository').fill('marin-community/evalchemy');
    await page.getByRole('button', { name: 'Revoke' }).click();

    const access = page.getByText('marin-community/evalchemy');
    await expect(access).toBeVisible();
    await expect(access.locator('xpath=..')).toContainText('none');
    const response = await fetch(`${weaver.baseUrl}/api/sessions/github/access/list`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session: session.id }),
    });
    expect(response.ok).toBe(true);
    expect(await response.json()).toMatchObject([
      { repository: 'marin-community/evalchemy', mode: 'none' },
    ]);
  });

  test('session sorting keeps delegated work in a named tree', async ({ page, weaver }) => {
    const parent = await weaver.seedSession({
      goal: 'Parent work',
      title: 'Project / Parent',
      name: 'tree-parent',
    });
    const child = await weaver.seedSession({
      goal: 'Delegated work',
      title: 'Project / Child',
      name: 'tree-child',
      parent: parent.branch.id,
    });
    const alpha = await weaver.seedSession({
      goal: 'Alphabetical peer',
      name: 'Alpha',
    });
    const zulu = await weaver.seedSession({
      goal: 'Old peer',
      name: 'Zulu',
    });
    const namedRoot = await weaver.seedSession({
      goal: 'Implicit tree root',
      name: 'Area',
    });
    const namedChild = await weaver.seedSession({
      goal: 'Implicit tree child',
      title: 'Area / Task',
      name: 'area-task',
    });
    const namedGrandchild = await weaver.seedSession({
      goal: 'Implicit tree grandchild',
      title: 'Area / Task / Step',
      name: 'area-task-step',
    });
    const activity = new Map([
      [parent.id, '2026-01-01T00:00:00Z'],
      [child.id, '2026-04-01T00:00:00Z'],
      [alpha.id, '2026-03-01T00:00:00Z'],
      [zulu.id, '2026-02-01T00:00:00Z'],
      [namedRoot.id, '2025-01-01T00:00:00Z'],
      [namedChild.id, '2025-02-01T00:00:00Z'],
      [namedGrandchild.id, '2025-03-01T00:00:00Z'],
    ]);
    await page.route('**/api/sessions/summary/list', async (route) => {
      const response = await route.fetch();
      const summaries = (await response.json()) as Array<{
        id: string;
        last_activity_at: string;
      }>;
      await route.fulfill({
        response,
        json: summaries.map((summary) => ({
          ...summary,
          last_activity_at: activity.get(summary.id) ?? summary.last_activity_at,
        })),
      });
    });

    await page.goto(weaver.baseUrl);
    const rows = page.getByTestId('session-card');
    const ids = async () =>
      rows.evaluateAll((items) => items.map((item) => item.getAttribute('data-session-id')));
    await expect(rows).toHaveCount(7);
    await expect(page.locator(`[data-session-id="${child.id}"]`)).toHaveAttribute(
      'data-tree-depth',
      '1',
    );
    await expect(
      page.locator(`[data-session-id="${child.id}"] [data-session-primary]`).locator('.text-muted'),
    ).toContainText('Project');
    await expect(page.locator(`[data-session-id="${namedChild.id}"]`)).toHaveAttribute(
      'data-tree-depth',
      '1',
    );
    await expect(page.locator(`[data-session-id="${namedGrandchild.id}"]`)).toHaveAttribute(
      'data-tree-depth',
      '2',
    );

    await page.getByTestId('session-sort').selectOption('name');
    await expect(page).toHaveURL(/[?&]sort=name(?:&|$)/);
    await expect
      .poll(ids)
      .toEqual([
        alpha.id,
        namedRoot.id,
        namedChild.id,
        namedGrandchild.id,
        parent.id,
        child.id,
        zulu.id,
      ]);
    await expect(page.getByTestId('session-drag')).toHaveCount(0);

    await page.reload();
    await expect(page.getByTestId('session-sort')).toHaveValue('name');
    await page.getByTestId('session-sort').selectOption('activity');
    await expect
      .poll(ids)
      .toEqual([
        parent.id,
        child.id,
        alpha.id,
        zulu.id,
        namedRoot.id,
        namedChild.id,
        namedGrandchild.id,
      ]);
  });

  test('@workbench filter and sort selections persist across visits', async ({ page, weaver }) => {
    const calm = await weaver.seedSession({ goal: 'Calm work', name: 'calm-task' });
    const broken = await weaver.seedSession({ goal: 'Broken work', name: 'broken-task' });
    const update = await fetch(`${weaver.baseUrl}/api/sessions/update`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session: broken.id, status: 'error' }),
    });
    expect(update.ok).toBe(true);

    await page.goto(weaver.baseUrl);
    const savedStatus = savedPreferenceResponse(page, 'workbench.status_filter', 'error');
    await page.getByTestId('status-filter').selectOption('error');
    await savedStatus;
    const savedSort = savedPreferenceResponse(page, 'workbench.sort', 'name');
    await page.getByTestId('session-sort').selectOption('name');
    await savedSort;
    await expect(page.locator(`[data-session-id="${broken.id}"]`)).toBeVisible();
    await expect(page.locator(`[data-session-id="${calm.id}"]`)).toHaveCount(0);

    // The rail "Sessions" link targets the saved selections directly — the
    // href already carries them, so clicking lands without the bare-then-
    // rewritten bounce.
    const railSessions = page
      .getByRole('navigation', { name: 'Primary' })
      .getByRole('link', { name: 'Sessions', exact: true });
    await expect(railSessions).toHaveAttribute('href', /\?status=error/);
    await expect(page.getByTestId('status-bar-sessions')).toHaveAttribute(
      'href',
      /\?status=error/,
    );
    await railSessions.click();
    await expect(page).toHaveURL(/status=error/);
    await expect(page.getByTestId('status-filter')).toHaveValue('error');
    await expect(page.getByTestId('session-sort')).toHaveValue('name');

    // Opening a session and returning to the bare list rehydrates both from the
    // saved preferences, not from the URL.
    await page.locator(`[data-session-id="${broken.id}"]`).getByRole('link').first().click();
    await expect(page).toHaveURL(new RegExp(`/s/${broken.id}`));
    await page.goto(weaver.baseUrl);
    await expect(page.getByTestId('status-filter')).toHaveValue('error');
    await expect(page.getByTestId('session-sort')).toHaveValue('name');
    await expect(page.locator(`[data-session-id="${broken.id}"]`)).toBeVisible();
    await expect(page.locator(`[data-session-id="${calm.id}"]`)).toHaveCount(0);

    // So does a refresh of the bare list.
    await page.reload();
    await expect(page.getByTestId('status-filter')).toHaveValue('error');
    await expect(page.locator(`[data-session-id="${calm.id}"]`)).toHaveCount(0);

    // And clicking the rail link again while already on the filtered list is a
    // same-destination navigation — nothing bounces.
    await expect(railSessions).toHaveAttribute('href', /\?status=error/);
    await railSessions.click();
    await expect(page).toHaveURL(/status=error/);
    await expect(page.getByTestId('status-filter')).toHaveValue('error');
    await expect(page.getByTestId('session-sort')).toHaveValue('name');

    // Clearing a filter saves the cleared state, not the last non-empty one —
    // and the link drops the cleared param from its target.
    const clearedStatus = savedPreferenceResponse(page, 'workbench.status_filter', null);
    await page.getByTestId('status-filter').selectOption('');
    await clearedStatus;
    await expect(railSessions).toHaveAttribute('href', /\?sort=name$/);
    await expect(page.locator(`[data-session-id="${calm.id}"]`)).toBeVisible();
    await page.goto(weaver.baseUrl);
    await expect(page.getByTestId('status-filter')).toHaveValue('');
    await expect(page.locator(`[data-session-id="${calm.id}"]`)).toBeVisible();
    await expect(page.getByTestId('session-sort')).toHaveValue('name');

    // Manual sort is the no-selection default: choosing it clears the saved
    // override rather than pinning an explicit `manual` value.
    const clearedSort = savedPreferenceResponse(page, 'workbench.sort', null);
    await page.getByTestId('session-sort').selectOption('manual');
    await clearedSort;
    await expect(railSessions).toHaveAttribute('href', /^\/$/);
    await page.goto(weaver.baseUrl);
    await expect(page.getByTestId('session-sort')).toHaveValue('manual');
  });

  test('@workbench history badge tracks background archives', async ({ page, weaver }) => {
    const background = await weaver.seedSession({
      goal: 'Archived behind the UI',
      name: 'background-task',
    });

    await page.goto(weaver.baseUrl);
    const badge = page.getByTestId('history-view');
    await expect(badge).toContainText(/\s0\s*$/);

    // Archive out-of-band — no UI action triggers a refresh, so only the poll
    // noticing the session leave the active fleet can update the badge.
    await weaver.archiveSession(background.id);
    await expect(badge).toContainText(/\s1\s*$/);
  });

  test('@workbench browses and searches a large archive in bounded pages', async ({
    page,
    weaver,
  }) => {
    const archiveSize = 1_200;
    weaver.seedArchivedSessions(archiveSize);
    const fullArchiveRequests: unknown[] = [];
    page.on('request', (request) => {
      if (!request.url().endsWith('/api/sessions/summary/list')) return;
      const body = request.postDataJSON();
      if (body.archived && !body.q) fullArchiveRequests.push(body);
    });
    await page.goto(weaver.baseUrl);
    await expect(page.getByTestId('history-view')).toContainText(/\s1200\s*$/);
    await expect(page.getByTestId('status-bar-history')).toContainText(/\b1200\b/);

    const firstPage = page.waitForResponse('**/api/sessions/summary/archived_page');
    await page.getByTestId('history-view').click();
    const response = await firstPage;
    expect((await response.json()).length).toBeLessThan(archiveSize / 4);
    expect(fullArchiveRequests).toEqual([]);

    const pager = page.getByRole('navigation', { name: 'Session pages' });
    const previous = pager.getByRole('button', { name: 'Previous' });
    const next = pager.getByRole('button', { name: 'Next' });
    const rows = page.getByTestId('session-list').locator('[data-session-id]');
    const oldSession = page.locator('[data-session-id="archive-fixture-1"]');
    const firstLink = rows.first().getByRole('link');

    await expect(next).toBeEnabled();
    await expect(previous).toBeDisabled();
    await expect(firstLink).toBeVisible();
    // Mount only a small fraction of the archive, regardless of the page size.
    expect(await rows.count()).toBeLessThan(archiveSize / 4);
    await expect(oldSession).toBeHidden();
    const firstPageLink = (await firstLink.getAttribute('href')) ?? '';

    await next.click();
    await expect(previous).toBeEnabled();
    await expect(firstLink).not.toHaveAttribute('href', firstPageLink);
    const secondPageLink = (await firstLink.getAttribute('href')) ?? '';
    await firstLink.click();
    await expect(page).toHaveURL(`${weaver.baseUrl}${secondPageLink}`);
    await page.goBack();
    await expect(firstLink).toHaveAttribute('href', secondPageLink);

    const search = page.getByTestId('fleet-search');
    await search.fill('Archived goal 1 end');
    await expect(oldSession).toBeVisible();
    await expect(pager).toBeHidden();
    await search.clear();
    await expect(previous).toBeDisabled();

    await page.getByTestId('all-view').click();
    await page.getByTestId('search-history').check();
    await search.fill('Archived goal');
    await expect(next).toBeEnabled();
    expect(await rows.count()).toBeLessThan(archiveSize / 4);
  });

  test('@workbench pointer, keyboard, undo, preference, and SSE share one layout', async ({
    page,
    weaver,
  }) => {
    const pointer = await weaver.seedSession({
      goal: 'Pointer placement',
      name: 'pointer-task',
    });
    const keyboard = await weaver.seedSession({
      goal: 'Keyboard placement',
      name: 'keyboard-task',
    });

    await page.goto(weaver.baseUrl);
    await page.getByRole('button', { name: 'Organize' }).click();
    await page.getByPlaceholder('New group').fill('Journey Focus');
    await page.getByRole('button', { name: 'Add empty group' }).click();
    const target = page.getByTestId('session-group').filter({ hasText: 'Journey Focus' });
    await expect(target.getByTestId('empty-group')).toBeVisible();
    const group = (await getLayout(weaver.baseUrl)).spaces
      .flatMap((space) => space.groups)
      .find((candidate) => candidate.name === 'Journey Focus')!;

    await pointerDragToGroup(page, pointer.id, group.id);
    await expect(target.locator(`[data-session-id="${pointer.id}"]`)).toBeVisible();

    let keyboardRow = page.locator(`[data-session-id="${keyboard.id}"]`);
    await keyboardRow.getByTestId('session-details-toggle').click();
    await keyboardRow.getByTestId('move-session').click();
    await keyboardRow.getByRole('combobox', { name: 'Move to' }).selectOption(group.id);
    await keyboardRow.getByRole('combobox', { name: 'Position' }).selectOption(pointer.id);
    await keyboardRow
      .getByTestId('move-session-panel')
      .getByRole('button', { name: 'Move' })
      .click();
    await expect(target.getByTestId('session-card').first()).toHaveAttribute(
      'data-session-id',
      keyboard.id,
    );
    await page.getByTestId('move-undo').getByRole('button', { name: 'Undo' }).click();
    await expect(
      page
        .locator('[data-group-id="group-user-inbox"]')
        .locator(`[data-session-id="${keyboard.id}"]`),
    ).toBeVisible();
    await expect(target.locator(`[data-session-id="${pointer.id}"]`)).toBeVisible();

    await target.getByRole('button', { name: 'Collapse Journey Focus' }).click();
    await expect(target.getByRole('button', { name: 'Expand Journey Focus' })).toBeVisible();
    await page.reload();
    await expect(target.getByRole('button', { name: 'Expand Journey Focus' })).toBeVisible();
    await target.getByRole('button', { name: 'Expand Journey Focus' }).click();

    keyboardRow = page.locator(`[data-session-id="${keyboard.id}"]`);
    await keyboardRow.getByRole('checkbox', { name: 'Select keyboard-task' }).check();
    await keyboardRow.getByTestId('session-details-toggle').click();
    await expect(keyboardRow.getByTestId('session-preview')).toBeVisible();
    await move(weaver.baseUrl, keyboard.id, group.id, pointer.id);

    keyboardRow = target.locator(`[data-session-id="${keyboard.id}"]`);
    await expect(keyboardRow).toBeVisible();
    await expect(keyboardRow.getByRole('checkbox', { name: 'Select keyboard-task' })).toBeChecked();
    await expect(keyboardRow.getByTestId('session-preview')).toBeVisible();
    await target.getByRole('button', { name: 'Collapse Journey Focus' }).click();
    await expect(page.getByTestId('selection-toolbar')).toContainText('1 hidden by this view');
  });

  test('@workbench fleet search, Attention, History, recovery, and interventions', async ({
    page,
    weaver,
  }) => {
    const normal = await weaver.seedSession({
      goal: 'Normal searchable fleet task',
      name: 'normal-task',
    });
    const automation = await seedAutomationSession(weaver.baseUrl, weaver.repoPath);
    const automationView = await weaver.getSession(automation.id);
    await weaver.setStatus(automationView, 'blocked', 'automation needs an operator');
    const ops = (await getLayout(weaver.baseUrl)).spaces.find(
      (space) => space.system_key === 'ops',
    )!;
    await move(weaver.baseUrl, automation.id, ops.groups[0].id);
    await createFailedRun(weaver.baseUrl);

    await page.goto(`${weaver.baseUrl}/?view=attention`);
    const automationRow = page.locator(`[data-session-id="${automation.id}"]`);
    await expect(automationRow).toBeVisible();
    await expect(page.getByTestId('automation-run-only')).toContainText('Launch failed');
    await expect(page.getByTestId('status-bar-attention')).toContainText('need');

    await page.getByTestId('all-view').click();
    const search = page.getByTestId('fleet-search');
    await search.fill('Normal searchable');
    const normalRow = page.locator(`[data-session-id="${normal.id}"]`);
    await expect(normalRow).toBeVisible();
    await expect(normalRow.getByRole('link')).toContainText('Inbox / normal-task');
    await expect(normalRow.getByRole('link')).not.toContainText('User /');
    await search.fill('');
    await page.getByTestId('attention-filter').selectOption('blocked');
    await expect(automationRow).toBeVisible();
    await expect(normalRow).toHaveCount(0);
    await page.getByTestId('attention-filter').selectOption('');

    for (const session of [normal, automation]) {
      await page.locator(`[data-session-id="${session.id}"]`).getByRole('checkbox').check();
    }
    await page.getByTestId('selection-toolbar').getByRole('button', { name: 'Archive' }).click();
    await expect(normalRow).toHaveCount(0);
    await expect(automationRow).toHaveCount(0);
    await expect(page.getByTestId('confirm-dialog')).toHaveCount(0);

    // Archived summaries never ride the recurring snapshot, but widened
    // server search can still render a cold result.
    await search.fill('Normal searchable');
    await expect(normalRow).toHaveCount(0);
    await page.getByTestId('search-history').check();
    await expect(normalRow).toBeVisible();
    await search.fill('');

    // The History badge counts archived work without the view being opened.
    await expect(page.getByTestId('history-view')).toContainText(/\s2\s*$/);

    await page.getByTestId('history-view').click();
    const archivedNormal = page.locator(`[data-session-id="${normal.id}"]`);
    const archivedAutomation = page.locator(`[data-session-id="${automation.id}"]`);
    await expect(archivedNormal.getByRole('link')).toContainText('Inbox / normal-task');
    await expect(archivedAutomation.getByRole('link')).toContainText('Inbox / automation-task');
    await archivedNormal.getByTestId('remedy-recover').click();
    await expect(archivedNormal).toHaveCount(0);
    await expect.poll(async () => (await weaver.getSession(normal.id)).status).not.toBe('archived');

    await page.getByTestId('attention-view').click();
    const intervention = page.getByTestId('automation-run-only');
    await expect(intervention).toContainText('is not inside a git repository');
    await intervention.getByTestId('run-action-clear').click();
    await expect(intervention).toHaveCount(0);
    await expect(page.getByTestId('confirm-dialog')).toHaveCount(0);
    await page.getByTestId('history-view').click();
    const cancelled = page.getByTestId('automation-run-history').getByTestId('automation-run-only');
    await expect(cancelled).toContainText('Run cancelled');
    await cancelled.hover();
    await cancelled.getByTestId('run-actions').click();
    await cancelled.getByTestId('run-action-remove').click();
    await page.getByTestId('confirm-dialog').getByTestId('confirm-dialog-confirm').click();
    await expect(cancelled).toHaveCount(0);
  });

  test('clear all launch attempts keeps history and live sessions', async ({ page, weaver }) => {
    const live = await weaver.seedSession({ goal: 'Keep running', name: 'keep-running' });
    await createFailedRun(weaver.baseUrl);
    await createFailedRun(weaver.baseUrl);
    await page.goto(`${weaver.baseUrl}/?view=attention`);
    await expect(page.getByTestId('automation-run-only')).toHaveCount(2);
    await page.getByTestId('clear-launch-attempts').click();
    await expect(page.getByTestId('automation-run-only')).toHaveCount(0);
    await expect(page.getByTestId('clear-launch-attempts')).toHaveCount(0);
    await page.reload();
    await expect(page.getByTestId('automation-run-only')).toHaveCount(0);
    await page.getByTestId('history-view').click();
    const history = page.getByTestId('automation-run-history').getByTestId('automation-run-only');
    await expect(history).toHaveCount(2);
    await expect(history.first()).toContainText('Run cancelled');
    expect((await weaver.getSession(live.id)).status).toBe('running');
  });
});
