import type { Page } from '@playwright/test';
import { test, expect } from '../fixtures/weaver';
import type { WeaverFixture } from '../fixtures/weaver';

// The Conversation tab renders a session's normalized log as a *skimmable*
// review surface: prose stays in view, the agent's machinery (tool calls +
// outputs, thinking, context) folds away collapsed, runs of the same tool call
// are run-length collapsed, and a right-hand prompt index jumps between turns.

/** A small normalized transcript: three user turns, a thinking block, a folded context
 *  block, a single Bash call, and a burst of ten identical TaskCreate calls. */
function demoLog() {
  const tasks: unknown[] = [];
  for (let i = 0; i < 10; i++) {
    tasks.push({
      kind: 'tool_use',
      name: 'TaskCreate',
      input: { title: `subtask ${i + 1}` },
    });
    tasks.push({
      kind: 'tool_result',
      output: `Created #${100 + i}`,
      is_error: false,
    });
  }
  return {
    source: 'claude',
    model: 'claude-opus-4-8',
    messages: [
      {
        role: 'context',
        blocks: [{ kind: 'text', text: 'Session primer — follow AGENTS.md.' }],
      },
      {
        role: 'user',
        timestamp: '2026-06-21T10:00:00.000Z',
        blocks: [{ kind: 'text', text: 'Add a dark-mode toggle.' }],
      },
      {
        role: 'assistant',
        timestamp: '2026-06-21T10:00:01.000Z',
        blocks: [
          { kind: 'thinking', text: 'Let me find the theme store first.' },
          { kind: 'text', text: 'Looking at the settings view.' },
          {
            kind: 'tool_use',
            name: 'Bash',
            input: { command: 'rg -n theme src/' },
          },
          { kind: 'tool_result', output: 'src/theme.ts:12', is_error: false },
          { kind: 'text', text: 'Filing tasks for the work.' },
          ...tasks,
        ],
      },
      {
        role: 'user',
        timestamp: '2026-06-21T10:05:00.000Z',
        blocks: [{ kind: 'text', text: 'Make it persist.' }],
      },
      {
        role: 'assistant',
        timestamp: '2026-06-21T10:05:01.000Z',
        blocks: [{ kind: 'text', text: 'It persists via the store.' }],
      },
      {
        role: 'user',
        timestamp: '2026-06-21T10:09:00.000Z',
        blocks: [{ kind: 'text', text: 'Ship it.' }],
      },
      {
        role: 'assistant',
        timestamp: '2026-06-21T10:09:01.000Z',
        blocks: [{ kind: 'text', text: 'Opening the PR.' }],
      },
    ],
  };
}

/** demoLog grown past a 900px viewport: forty extra assistant paragraphs, so
 *  scroll behaviour (open-at-the-foot, pin release) has real overflow to bite. */
function longLog() {
  const base = demoLog();
  const notes = Array.from({ length: 40 }, (_, i) => ({
    role: 'assistant',
    timestamp: `2026-06-21T10:${String(10 + Math.floor(i / 10)).padStart(2, '0')}:00.000Z`,
    blocks: [
      {
        kind: 'text',
        text: `Progress note ${i + 1}: the change builds and the suite stays green.`,
      },
    ],
  }));
  return { ...base, messages: [...base.messages, ...notes] };
}

/** A long transcript with an artifact link partway down and plenty of prose
 *  after it, so opening the link leaves real content below the reader. */
function linkedLog(sessionId: string) {
  const paragraph = (i: number) => ({
    role: 'assistant',
    timestamp: `2026-06-21T11:${String(i).padStart(2, '0')}:00.000Z`,
    blocks: [
      {
        kind: 'text',
        text: `Filler paragraph ${i + 1}: enough prose to keep the transcript scrolling.`,
      },
    ],
  });
  return {
    source: 'claude',
    model: 'claude-opus-4-8',
    messages: [
      {
        role: 'user',
        timestamp: '2026-06-21T10:00:00.000Z',
        blocks: [{ kind: 'text', text: 'Review the plan while you work.' }],
      },
      ...Array.from({ length: 12 }, (_, i) => paragraph(i)),
      {
        role: 'user',
        timestamp: '2026-06-21T10:30:00.000Z',
        blocks: [
          {
            kind: 'text',
            text: `Details are in the [plan](/s/${sessionId}/artifacts/plan).`,
          },
        ],
      },
      ...Array.from({ length: 30 }, (_, i) => paragraph(i + 12)),
    ],
  };
}

async function openConversation(
  page: Page,
  weaver: WeaverFixture,
  opts?: { name: string; log?: unknown },
) {
  const s = await weaver.seedSession({
    goal: 'demo',
    name: opts?.name ?? 'conv',
  });
  await weaver.seedConversation(s, opts?.log ?? demoLog());
  await page.setViewportSize({ width: 1440, height: 900 });
  await page.goto(`${weaver.baseUrl}/s/${s.id}`);
  await page.locator('[data-tab="conversation"]').click();
  await expect(page.getByTestId('conversation')).toBeVisible();
  return s;
}

/** px between the scroll position and the transcript's foot. */
function footDistance(conv: ReturnType<Page['getByTestId']>) {
  return conv.evaluate((el) => el.scrollHeight - el.scrollTop - el.clientHeight);
}

/** Emulate the display-toggle reset some browsers (notably Safari) apply to a
 *  scroll container hidden by `v-show`. The real hidden ancestor is the work-area
 *  wrapper, not the scroller's direct parent: lay that pane out invisibly, zero
 *  the offset so the browser's saved position is genuinely lost, let the scroll
 *  event dispatch while the app still treats the pane as inactive, then hide it
 *  again. The return path must restore the reader's place itself. */
async function dropHiddenScrollOffset(conv: ReturnType<Page['getByTestId']>) {
  await conv.evaluate(async (el) => {
    let pane = el.parentElement as HTMLElement | null;
    while (pane && getComputedStyle(pane).display !== 'none') pane = pane.parentElement;
    if (!pane) throw new Error('conversation pane is not hidden');
    const previousDisplay = pane.style.display;
    pane.style.display = 'block';
    pane.style.visibility = 'hidden';
    el.scrollTop = 0;
    await new Promise<void>((resolve) =>
      requestAnimationFrame(() => requestAnimationFrame(() => resolve())),
    );
    pane.style.visibility = '';
    pane.style.display = previousDisplay;
  });
}

test.describe('conversation view', () => {
  test('shows a compact status update on return after inactivity', async ({ page, weaver }) => {
    const session = await weaver.seedSession({ goal: 'Add a dark-mode toggle', name: 'dark-mode' });
    await weaver.seedConversation(session, demoLog());
    await weaver.hook(session, 'idle');
    const update = 'The dark-mode toggle now persists across reloads. The pull request is next.';
    const generatedAt = new Date().toISOString();
    let status = 'not_due';
    const generationRequests: unknown[] = [];
    await page.route('**/api/sessions/resumption_cue/*', async (route) => {
      const operands = route.request().postDataJSON();
      if (operands.session !== session.id) return route.fallback();
      const ensure = new URL(route.request().url()).pathname.endsWith('/ensure');
      if (ensure) {
        generationRequests.push(operands);
        status = 'generated';
      }
      await route.fulfill({
        json: {
          status: ensure ? 'generating' : status,
          source_cursor: 'cursor-1',
          text: !ensure && status === 'generated' ? update : null,
          generated_at: !ensure && status === 'generated' ? generatedAt : null,
          evidence: [],
        },
      });
    });

    await page.goto(`${weaver.baseUrl}/s/${session.id}`);
    const conversation = page.locator('[data-tab="conversation"]');
    const terminal = page.locator('[data-tab="terminal"]');
    const statusLine = page.getByRole('region', { name: 'Session update' });
    const read = page.waitForResponse('**/api/sessions/resumption_cue/get');
    await conversation.click();
    await read;
    await expect(page.getByText('Opening the PR.')).toBeVisible();
    await expect(statusLine).toHaveCount(0);
    await expect(page.getByRole('button', { name: 'Catch me up' })).toHaveCount(0);
    expect(generationRequests).toEqual([]);
    await page.screenshot({ path: test.info().outputPath('conversation-recent.png') });

    await terminal.click();
    status = 'due';
    await conversation.click();
    await expect(statusLine).toContainText(update);
    expect(generationRequests).toEqual([{ session: session.id, force: false }]);
    await page.screenshot({ path: test.info().outputPath('conversation-status-update.png') });

    await terminal.click();
    await conversation.click();
    await expect(statusLine).toContainText(update);
    expect(generationRequests).toHaveLength(1);

    await page.setViewportSize({ width: 390, height: 844 });
    await expect(statusLine).toBeVisible();
    expect(await statusLine.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(true);
    await page.screenshot({ path: test.info().outputPath('conversation-status-update-mobile.png') });
  });

  // A chat opens at its newest exchange — the transcript scrolls to its foot on
  // load (waiting out the async markdown paint), not to turn one.
  test('opens scrolled to the foot — the newest exchange shows first', async ({ page, weaver }) => {
    await openConversation(page, weaver, { name: 'conv-foot', log: longLog() });
    const conv = page.getByTestId('conversation');

    // The transcript genuinely overflows… (generous timeouts: markdown paints
    // asynchronously and can lag well behind the fetch on a loaded machine)
    await expect
      .poll(() => conv.evaluate((el) => el.scrollHeight - el.clientHeight), {
        timeout: 30_000,
      })
      .toBeGreaterThan(300);
    // …and the view rests at its foot, where the newest reply reads.
    await expect.poll(() => footDistance(conv), { timeout: 30_000 }).toBeLessThan(120);
    await expect(page.getByText('Progress note 40', { exact: false })).toBeVisible();
  });

  // Scrolling up releases the pin: content growing underneath (an auto-refresh
  // landing a new reply) must not yank the reader back down out of the history.
  test('scrolling up releases the pin — a refresh keeps the reader in place', async ({
    page,
    weaver,
  }) => {
    const s = await openConversation(page, weaver, {
      name: 'conv-pin',
      log: longLog(),
    });
    const conv = page.getByTestId('conversation');
    await expect.poll(() => footDistance(conv), { timeout: 30_000 }).toBeLessThan(120);

    // The reader scrolls up into the history — the pin releases…
    await conv.evaluate((el) => {
      el.scrollTop = 0;
    });
    // …so a new reply arriving on a lifecycle edge renders without a yank.
    const base = longLog();
    const grown = {
      ...base,
      messages: [
        ...base.messages,
        {
          role: 'assistant',
          timestamp: '2026-06-21T10:59:00.000Z',
          blocks: [{ kind: 'text', text: 'A fresh reply just landed.' }],
        },
      ],
    };
    await weaver.seedConversation(s, grown);
    await weaver.hook(s, 'idle');
    await expect(page.getByText('A fresh reply just landed.')).toBeAttached({
      timeout: 15_000,
    });
    expect(await conv.evaluate((el) => el.scrollTop)).toBeLessThan(300);
  });

  // The floating scroll-to-end affordance: gone while the newest exchange is in
  // view, present once the reader is up in the history, and one click returns
  // them to the foot.
  test('a scroll-to-end button appears off the foot and returns to the end', async ({
    page,
    weaver,
  }) => {
    await openConversation(page, weaver, { name: 'conv-scroll-end', log: longLog() });
    const conv = page.getByTestId('conversation');
    const button = page.getByTestId('scroll-to-end');

    // At the foot the end is visible — no button.
    await expect.poll(() => footDistance(conv), { timeout: 30_000 }).toBeLessThan(120);
    await expect(button).toBeHidden();

    // Scrolled up, the end is out of sight — the button appears.
    await conv.evaluate((el) => {
      el.scrollTop = 0;
    });
    await expect(button).toBeVisible();

    // Clicking scrolls all the way to the end — exact landing, not merely inside
    // the pin's 120px "near the foot" window — and hides the button again.
    await button.click();
    await expect.poll(() => footDistance(conv)).toBeLessThan(2);
    await expect(page.getByText('Progress note 40', { exact: false })).toBeVisible();
    await expect(button).toBeHidden();
    // The button unmounts on activation; focus stays in the conversation.
    await expect(conv).toBeFocused();
  });

  test('folds tool activity and run-length collapses repeated calls', async ({ page, weaver }) => {
    await openConversation(page, weaver);
    const conv = page.getByTestId('conversation');

    // The ten TaskCreate calls collapse to a single fold with a 10× count, not
    // ten separate rows. Bash and TaskCreate are the only two tool folds.
    await expect(page.getByTestId('tool-fold')).toHaveCount(2);
    await expect(page.getByTestId('rle-count')).toHaveText('10×');

    // Folds are collapsed by default — the collapsed header shows a one-line
    // command preview, but the tool's *output* stays hidden until expanded.
    await expect(conv.getByText('rg -n theme src/', { exact: false })).toBeVisible();
    await expect(conv.getByText('src/theme.ts:12')).toHaveCount(0);
    await page
      .getByTestId('tool-fold')
      .filter({ hasText: 'Bash' })
      .getByRole('button')
      .first()
      .click();
    await expect(conv.getByText('src/theme.ts:12')).toBeVisible();
  });

  test('category filters strip tool / thinking noise on demand', async ({ page, weaver }) => {
    await openConversation(page, weaver);

    // Hiding tools removes every tool fold, leaving just the prose.
    await page.getByRole('button', { name: 'Toggle tool calls' }).click();
    await expect(page.getByTestId('tool-fold')).toHaveCount(0);
    // The agent's prose still reads.
    await expect(page.getByText('It persists via the store.')).toBeVisible();

    // Toggling it back restores them.
    await page.getByRole('button', { name: 'Toggle tool calls' }).click();
    await expect(page.getByTestId('tool-fold')).toHaveCount(2);
  });

  test('expand-all opens every fold, collapse-all closes them', async ({ page, weaver }) => {
    await openConversation(page, weaver);
    const conv = page.getByTestId('conversation');

    await page.getByRole('button', { name: 'Expand all' }).click();
    await expect(conv.getByText('src/theme.ts:12')).toBeVisible();
    await expect(conv.getByText('Let me find the theme store first.')).toBeVisible();

    await page.getByRole('button', { name: 'Collapse all' }).click();
    await expect(conv.getByText('src/theme.ts:12')).toHaveCount(0);
  });

  test('the prompt index lists every user turn and highlights on jump', async ({
    page,
    weaver,
  }) => {
    await openConversation(page, weaver);

    const items = page.getByTestId('conversation-toc-item');
    await expect(items).toHaveCount(3);
    await expect(items.first()).toContainText('Add a dark-mode toggle.');

    // The first prompt is active on load; clicking the third makes it active.
    await expect(items.first()).toHaveAttribute('data-active', 'true');
    await items.nth(2).click();
    await expect(items.nth(2)).toHaveAttribute('data-active', 'true');
    await expect(items.first()).toHaveAttribute('data-active', 'false');
  });

  // The composer drives the live agent: a live (`running`) session shows a text
  // box at the foot that types a new prompt straight into the agent pane.
  test('the composer sends a new prompt to the agent and clears the input', async ({
    page,
    weaver,
  }) => {
    const s = await openConversation(page, weaver);

    await expect(page.getByTestId('conversation-composer')).toBeVisible();
    const input = page.getByTestId('composer-input');
    await input.fill('please run the tests');
    await page.getByTestId('composer-send').click();

    // The input clears once the send resolves…
    await expect(input).toHaveValue('');
    // …and the backend recorded the `nudge` audit event for the typed text (the
    // send → type-into-the-pane primitive that `sessions.send` wraps).
    await expect
      .poll(async () => {
        const res = await fetch(`${weaver.baseUrl}/api/sessions/events/list`, {
          method: 'POST',
          headers: { 'content-type': 'application/json' },
          body: JSON.stringify({ session: s.id }),
        });
        const log = (await res.json()) as {
          kind: string;
          data: { text?: string };
        }[];
        return log.some((e) => e.kind === 'nudge' && e.data?.text === 'please run the tests');
      })
      .toBe(true);
  });

  // A half-typed message is the user's work — a refresh must not eat it. The
  // draft lives in browser-local storage (per session), and only a successful
  // send clears it.
  test('a refresh keeps the half-typed draft; a send clears it for good', async ({
    page,
    weaver,
  }) => {
    const s = await openConversation(page, weaver, { name: 'conv-draft' });
    const input = page.getByTestId('composer-input');

    await input.fill('half-typed thought');
    // The tab pick lives in the component, not the URL, so re-open with it.
    await page.goto(`${weaver.baseUrl}/s/${s.id}?tab=conversation`);
    await expect(page.getByTestId('conversation')).toBeVisible();
    await expect(input).toHaveValue('half-typed thought');

    await input.fill('now it is complete');
    await page.getByTestId('composer-send').click();
    await expect(input).toHaveValue('');
    await page.goto(`${weaver.baseUrl}/s/${s.id}?tab=conversation`);
    await expect(page.getByTestId('conversation')).toBeVisible();
    await expect(input).toHaveValue('');
  });

  test('phone conversation keeps readable prose and a focus-safe composer', async ({
    page,
    weaver,
  }) => {
    const s = await weaver.seedSession({
      goal: 'Read and reply on a phone',
      name: 'mobile-chat',
    });
    await weaver.seedConversation(s, demoLog());
    await page.setViewportSize({ width: 390, height: 844 });
    await page.goto(`${weaver.baseUrl}/s/${s.id}`);

    const primary = page.getByRole('navigation', { name: 'Primary' });
    await expect(page.getByTestId('conversation')).toBeVisible();
    await expect(primary.getByRole('button', { name: 'Chat' })).toHaveAttribute(
      'aria-current',
      'page',
    );

    const prose = page.getByTestId('conversation').locator('[data-anchor] .markdown-body').first();
    await expect(prose).toHaveCSS('font-size', '15px');
    await expect(page.getByTestId('composer-input')).toHaveCSS('font-size', '16px');
    const sendBox = await page.getByTestId('composer-send').boundingBox();
    expect(sendBox).not.toBeNull();
    expect(sendBox!.height).toBeGreaterThanOrEqual(44);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
    ).toBe(true);
  });

  // A live session surfaces a foot-of-chat progress cue: "Working…" while a turn
  // runs, gone once the agent rests — so the operator sees something move after
  // they send. Driven off the same lifecycle SSE edges as the transcript.
  test('the live status line tracks Working ↔ idle', async ({ page, weaver }) => {
    const s = await openConversation(page, weaver);
    const status = page.getByTestId('agent-status');

    // A running session with no idle mark reads as Working.
    await expect(status).toBeVisible();
    await expect(status).toContainText('Working');

    // The agent goes idle (a finished-turn hook) → the cue retracts; a resting
    // agent shows nothing, leaving the composer to invite the next turn.
    await weaver.hook(s, 'idle');
    await expect(status).toBeHidden();

    // A new turn starts (a working hook) → the cue returns.
    await weaver.hook(s, 'working');
    await expect(status).toBeVisible();
    await expect(status).toContainText('Working');
  });

  // The tab follows a live session: a new turn landing in the transcript shows
  // up without a manual Refresh, driven off the agent's lifecycle SSE edges.
  test('the log auto-refreshes when the agent reaches a turn boundary', async ({
    page,
    weaver,
  }) => {
    const s = await weaver.seedSession({ goal: 'demo', name: 'conv-live' });
    await weaver.seedConversation(s, demoLog());
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(`${weaver.baseUrl}/s/${s.id}`);
    await page.locator('[data-tab="conversation"]').click();
    await expect(page.getByTestId('conversation')).toBeVisible();
    await expect(page.getByText('A fresh reply just landed.')).toHaveCount(0);

    // A reply the reviewer hasn't seen is appended to the captured log…
    const base = demoLog();
    const grown = {
      ...base,
      messages: [
        ...base.messages,
        {
          role: 'assistant',
          timestamp: '2026-06-21T10:12:00.000Z',
          blocks: [{ kind: 'text', text: 'A fresh reply just landed.' }],
        },
      ],
    };
    await weaver.seedConversation(s, grown);

    // …and an agent lifecycle edge (an `idle` hook → a `tag` SSE event) makes the
    // tab re-fetch on its own — no Refresh click.
    await weaver.hook(s, 'idle');
    await expect(page.getByText('A fresh reply just landed.')).toBeVisible({
      timeout: 15_000,
    });
  });

  // Following a link into an artifact then pressing Back must return the reader
  // to the exchange they were reading, not the transcript's top.
  test('returning from an artifact link keeps the conversation place', async ({
    page,
    weaver,
  }) => {
    const s = await weaver.seedSession({ goal: 'demo', name: 'conv-back' });
    await weaver.writeArtifact(s, 'plan', '# The plan\n\nShip it.\n', { title: 'The plan' });
    await weaver.seedConversation(s, linkedLog(s.id));
    await page.setViewportSize({ width: 1440, height: 900 });
    await page.goto(`${weaver.baseUrl}/s/${s.id}`);
    await page.locator('[data-tab="conversation"]').click();

    const conv = page.getByTestId('conversation');
    const link = conv.getByRole('link', { name: 'plan' });
    await expect(link).toBeVisible({ timeout: 30_000 });
    await link.scrollIntoViewIfNeeded();
    // The link sits below the fold, so the reader is off the foot and the pin
    // has released — the state the return must preserve.
    await expect.poll(() => footDistance(conv)).toBeGreaterThan(120);
    const before = await conv.evaluate((el) => el.scrollTop);

    await link.click();
    await expect(page).toHaveURL(`${weaver.baseUrl}/s/${s.id}/artifacts/plan`);
    await expect(page.getByRole('heading', { name: 'The plan' })).toBeVisible();
    await dropHiddenScrollOffset(conv);

    await page.goBack();
    await expect(page).toHaveURL(`${weaver.baseUrl}/s/${s.id}`);
    const returned = page.getByTestId('conversation');
    await expect(returned).toBeVisible();
    await expect
      .poll(() => returned.evaluate((el) => el.scrollTop), { timeout: 5_000 })
      .toBeGreaterThan(before * 0.6);
  });
});
