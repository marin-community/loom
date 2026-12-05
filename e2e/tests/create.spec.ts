import { test, expect } from '../fixtures/weaver';

test.describe('creating a session via the UI form', () => {
  const repoPlaceholder = 'owner/name or /home/you/code/project';

  test('keeps arrow navigation inside the repository picker', async ({ page, weaver }) => {
    await weaver.seedSession({
      goal: 'make this repository recent',
      name: 'recent-repository',
    });
    await page.goto(`${weaver.baseUrl}/sessions/new`);

    const repo = page.getByPlaceholder(repoPlaceholder);
    await repo.focus();
    const option = page.getByTestId('recent-repo').filter({ hasText: weaver.repoPath });
    await expect(option).toBeVisible();

    await repo.press('ArrowDown');
    await expect(option).toHaveAttribute('aria-selected', 'true');
    await expect(option).toHaveClass(/bg-subtle/);
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);

    await repo.press('Enter');
    await expect(repo).toHaveValue(weaver.repoPath);
    await expect(page.getByTestId('recent-repos')).toBeHidden();
  });

  test('launches from the workbench with canonical profile and title', async ({ page, weaver }) => {
    await fetch(`${weaver.baseUrl}/api/profiles/create`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        name: 'ui-launch',
        description: 'Playwright launch template',
        agent_kind: 'shell',
        model: '',
        effort: '',
        protocol: 'terminal',
        mode: 'auto',
        class: 'interactive',
        strict: false,
        env_clear: false,
        ambient_allowlist: [],
        max_concurrent: 0,
        prelude: 'weaver',
        restricted: false,
        runtime_permissions: [],
        mcp_access: { mode: 'none', groups: [] },
      }),
    });
    await page.goto(weaver.baseUrl);
    await page.getByRole('button', { name: 'New session' }).click();

    const repo = page.getByPlaceholder(repoPlaceholder);
    const title = page.getByLabel('Title', { exact: true });
    const goal = page.getByPlaceholder('Add a /health endpoint');
    await expect(repo).toHaveAttribute('autocomplete', 'off');
    await expect(title).toHaveAttribute('autocomplete', 'off');
    await expect(goal).toHaveAttribute('autocomplete', 'off');

    await repo.fill(weaver.repoPath);
    await goal.fill('Investigate the attached trace');
    await page.getByTestId('launch-profile-picker').selectOption('ui-launch');
    await page.getByTestId('launch-settings').locator('summary').click();
    await page.getByTestId('override-mode').click();
    await page.getByRole('option', { name: 'plan', exact: true }).click();
    await expect(page.getByTestId('launch-settings')).toContainText('changed');
    await page.getByTestId('clone-profile-open').click();
    await page.getByTestId('clone-profile-name').fill('ui-launch-plan');
    await page.getByTestId('clone-profile').click();
    await expect(page.getByTestId('launch-profile-picker')).toHaveValue('ui-launch-plan');

    // Drop is accepted from files.length even when DataTransfer.types is empty.
    const dataTransfer = await page.evaluateHandle(() => {
      const transfer = new DataTransfer();
      transfer.items.add(new File(['panic at line 42\n'], 'trace.log', { type: 'text/plain' }));
      Object.defineProperty(transfer, 'types', { value: [] });
      return transfer;
    });
    await page.getByTestId('scratch-picker-dropzone').dispatchEvent('drop', { dataTransfer });
    await expect(page.getByTestId('scratch-picker-file')).toContainText('trace.log');

    await expect(page.getByTestId('create-session')).toBeEnabled();
    await page.getByPlaceholder('Add a /health endpoint').press('Control+Enter');
    await expect(page).toHaveURL(/\/s\/[^/]+$/);

    const all = await weaver.listSessions();
    const session = all[0];
    expect(session.profile).toBe('ui-launch-plan');
    expect(session.launch_mode).toBe('plan');
    expect(session.resolved_launch?.provenance.mode).toBe('profile');
    expect(session.branch.title).toBe('Investigate the attached trace');
    expect(session.branch.title_provenance).toBe('derived');
    const res = await fetch(`${weaver.baseUrl}/api/sessions/scratch/list`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({ session: session.id }),
    });
    const files = (await res.json()) as { name: string; bytes: number }[];
    expect(files).toEqual([{ name: 'trace.log', bytes: Buffer.byteLength('panic at line 42\n') }]);

    await page.locator('[data-rail="sessions"]').click();
    const card = page.getByTestId('session-card');
    await expect(card).toContainText('Investigate the attached trace');
    await expect(card).not.toContainText('Inbox / Investigate the attached trace');
    await card.click();
    await page.getByRole('button', { name: /Details/ }).click();
    await page.getByText('Advanced', { exact: true }).click();
    await expect(page.getByTestId('action-open-editor')).toBeVisible();
  });

  test('rejects a missing base revision while the creation form remains editable', async ({
    page,
    weaver,
  }) => {
    await page.goto(`${weaver.baseUrl}/sessions/new`);
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Fork from upstream work');
    await page.getByText('Advanced branch controls').click();

    const base = page.locator('#launch-base-branch');
    await base.fill('agent/missing-upstream-worktree');
    await expect(page.getByTestId('base-validation-error')).toContainText(
      'was not found in repository',
    );
    await expect(page.getByTestId('create-session')).toBeDisabled();
    await expect(base).toBeEditable();
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);

    await base.fill('main');
    await expect(page.getByTestId('base-validation-error')).toBeHidden();
    await expect(page.getByTestId('create-session')).toBeEnabled();
  });

  test('shows the block reason above the buttons without moving them', async ({
    page,
    weaver,
  }) => {
    await page.goto(`${weaver.baseUrl}/sessions/new`);
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Fork from upstream work');
    await page.getByText('Advanced branch controls').click();

    const base = page.locator('#launch-base-branch');
    await base.fill('agent/missing-upstream-worktree');
    const reason = page.getByTestId('create-block-reason');
    const createButton = page.getByTestId('create-session');
    await expect(reason).toContainText('was not found in repository');
    expect((await reason.boundingBox())!.y).toBeLessThan(
      (await createButton.boundingBox())!.y,
    );

    // Clearing the reason must not shift the buttons under it.
    const buttonY = Math.round((await createButton.boundingBox())!.y);
    await base.fill('main');
    await expect(reason).toBeHidden();
    expect(Math.round((await createButton.boundingBox())!.y)).toBe(buttonY);
  });

  test('returns to the screen the launch started from when the after-launch choice is Back to home', async ({
    page,
    weaver,
  }) => {
    await fetch(`${weaver.baseUrl}/api/profiles/create`, {
      method: 'POST',
      headers: { 'content-type': 'application/json' },
      body: JSON.stringify({
        name: 'ui-launch',
        description: 'Playwright launch template',
        agent_kind: 'shell',
        model: '',
        effort: '',
        protocol: 'terminal',
        mode: 'auto',
        class: 'interactive',
        strict: false,
        env_clear: false,
        ambient_allowlist: [],
        max_concurrent: 0,
        prelude: 'weaver',
        restricted: false,
        runtime_permissions: [],
        mcp_access: { mode: 'none', groups: [] },
      }),
    });
    // Hold the launch response so the test can prove the screen returns at
    // click time, before the launch resolves.
    let responseDelivered = false;
    await page.route('**/api/sessions/launch', async (route) => {
      const response = await route.fetch();
      await new Promise((resolve) => setTimeout(resolve, 1500));
      responseDelivered = true;
      await route.fulfill({ response });
    });
    // Start somewhere other than the sessions list and enter via the global
    // `n` key, so returning to this screen proves the history-back semantics
    // (a hard-coded trip to `/` would fail the final assertion). The rail is
    // the app-mounted signal: the key dispatcher attaches on mount.
    await page.goto(`${weaver.baseUrl}/issues`);
    await expect(
      page.locator('nav:not([data-testid="mobile-primary-nav"])').first(),
    ).toBeVisible();
    await page.keyboard.press('n');
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);

    await expect(page.getByLabel('Open this session', { exact: true })).toBeChecked();
    await page.getByTestId('after-launch-back').click();

    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Skip the session view');
    await page.getByTestId('launch-profile-picker').selectOption('ui-launch');
    await page.getByTestId('create-session').click();

    // The screen stays on the form while the request is in flight — a
    // synchronous validation refusal must remain visible — and hands back
    // only once the session exists.
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);
    expect(responseDelivered).toBe(false);

    // The launch resolves: the screen returns to where it started, without
    // following the session into its view.
    await expect(page).toHaveURL(`${weaver.baseUrl}/issues`);
    await expect.poll(() => responseDelivered).toBe(true);
    const all = await weaver.listSessions();
    expect(all).toHaveLength(1);
    expect(all[0].branch.goal).toBe('Skip the session view');

    // The unchecked box is the operator's stored preference, so it survives
    // even a full reload.
    await page.goto(`${weaver.baseUrl}/sessions/new`);
    await expect(page.getByLabel('Back to home', { exact: true })).toBeChecked();
  });

  test('a background launch still surfaces a validation refusal', async ({
    page,
    weaver,
  }) => {
    await page.goto(`${weaver.baseUrl}/issues`);
    await expect(
      page.locator('nav:not([data-testid="mobile-primary-nav"])').first(),
    ).toBeVisible();
    await page.keyboard.press('n');
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);
    await expect(page.getByLabel('Open this session', { exact: true })).toBeChecked();
    await page.getByTestId('after-launch-back').click();

    // A synchronous refusal (409 conflict) from the launch operation.
    await page.route('**/api/sessions/launch', async (route) => {
      await route.fulfill({
        status: 409,
        json: { error: 'profile revision drifted' },
      });
    });

    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Refused launch');
    await page.getByTestId('create-session').click();

    // The refusal stays on the form — the "go back" choice hands the screen
    // back only after a successful launch, never past a failure the operator
    // must see and fix.
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);
    await expect(page.getByText('profile revision drifted')).toBeVisible();
  });

  test('launch another keeps a fresh form and offers a way into each session', async ({
    page,
    weaver,
  }) => {
    await page.goto(`${weaver.baseUrl}/issues`);
    await expect(
      page.locator('nav:not([data-testid="mobile-primary-nav"])').first(),
    ).toBeVisible();
    await page.keyboard.press('n');
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);
    await page.getByTestId('after-launch-another').click();

    // First of the spree: the form clears the moment the session exists and
    // the notice is the one-click way in.
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('First of the spree');
    await page.getByTestId('create-session').click();
    await expect(page).toHaveURL(`${weaver.baseUrl}/sessions/new`);
    await expect(page.getByTestId('launched-notice')).toContainText('First of the spree');
    await expect(page.getByPlaceholder('Add a /health endpoint')).toHaveValue('');
    await expect(page.getByPlaceholder(repoPlaceholder)).toHaveValue('');

    // The reset must also re-resolve the default profile's settings — the
    // Profile settings panel repopulates so the next launch is immediately
    // creatable, the same as a fresh visit to the drawer.
    await expect
      .poll(() => page.getByTestId('launch-profile-picker').inputValue())
      .toBe('default');
    await expect
      .poll(() => page.getByTestId('override-agent').inputValue())
      .toContain('Shell');

    // The spree continues immediately — the deferred launch already freed the
    // form — and the notice moves on to the newest session.
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Second of the spree');
    await page.getByTestId('create-session').click();
    await expect(page.getByTestId('launched-notice')).toContainText('Second of the spree');
    await expect(page.getByPlaceholder('Add a /health endpoint')).toHaveValue('');

    const all = await weaver.listSessions();
    expect(all).toHaveLength(2);
    expect(all.map((session) => session.branch.goal)).toEqual(
      expect.arrayContaining(['First of the spree', 'Second of the spree']),
    );

    // The notice's Open button is the escape hatch out of launch mode.
    await page.getByTestId('launched-notice').getByRole('button', { name: 'Open' }).click();
    await expect(page).toHaveURL(new RegExp(`/s/`));
    await expect(page.getByTestId('launched-notice')).toHaveCount(0);
  });

  test('does not follow the launch after the user navigates away while it is creating', async ({
    page,
    weaver,
  }) => {
    // Hold the launch response so the user has time to leave mid-create.
    let responseDelivered = false;
    await page.route('**/api/sessions/launch', async (route) => {
      const response = await route.fetch();
      await new Promise((resolve) => setTimeout(resolve, 1500));
      responseDelivered = true;
      await route.fulfill({ response });
    });

    await page.goto(`${weaver.baseUrl}/sessions/new`);
    // The phone nav duplicates each rail marker; scope to the desktop rail.
    const rail = page.locator('nav:not([data-testid="mobile-primary-nav"])');
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Launch without following');
    await page.getByTestId('create-session').click();
    await rail.locator('[data-rail="issues"]').click();
    await expect(page).toHaveURL(`${weaver.baseUrl}/issues`);

    await expect.poll(() => responseDelivered).toBe(true);
    // The response has reached the SPA; a follow would have fired by now.
    await page.waitForTimeout(250);
    await expect(page).toHaveURL(`${weaver.baseUrl}/issues`);

    const all = await weaver.listSessions();
    expect(all).toHaveLength(1);
    expect(all[0].branch.goal).toBe('Launch without following');

    // The draft was consumed even though nobody followed the session.
    await rail.locator('[data-rail="sessions"]').click();
    await page.getByRole('button', { name: 'New session' }).click();
    await expect(page.getByPlaceholder('Add a /health endpoint')).toHaveValue('');
  });

  test('refreshes added, edited, and deleted profiles without losing the cached draft', async ({
    page,
    weaver,
  }) => {
    await page.goto(`${weaver.baseUrl}/sessions/new`);
    await page.getByPlaceholder(repoPlaceholder).fill(weaver.repoPath);
    await page.getByPlaceholder('Add a /health endpoint').fill('Keep this draft');

    await page.getByRole('link', { name: 'Manage profiles' }).click();
    await expect(page).toHaveURL(`${weaver.baseUrl}/settings?tab=agents`);
    const addProfile = page.getByRole('button', { name: '+ Add profile' });
    await expect(page.getByTestId('profile-picker')).toHaveValue('default');
    await addProfile.click();
    const profileEditor = page.getByTestId('profile-editor');
    await profileEditor.getByLabel('Name', { exact: true }).fill('cached-template');
    await profileEditor.getByLabel('Description', { exact: true }).fill('first revision');
    await page.getByTestId('profile-agent').click();
    await page.getByRole('option', { name: 'Shell', exact: true }).click();
    await profileEditor.getByLabel('Protocol', { exact: true }).click();
    await page.getByRole('option', { name: 'Terminal', exact: true }).click();
    await page.getByTestId('profile-save').click();
    await expect(page.getByText('Saved cached-template.')).toBeVisible();
    await profileEditor.getByLabel('Description', { exact: true }).fill('second revision');
    await page.getByTestId('profile-save').click();
    await expect(page.getByTestId('profile-summary')).toContainText('r2');
    await page.goBack();

    await expect(page.getByPlaceholder(repoPlaceholder)).toHaveValue(weaver.repoPath);
    await expect(page.getByPlaceholder('Add a /health endpoint')).toHaveValue('Keep this draft');
    await expect(
      page.getByTestId('launch-profile-picker').locator('option[value="cached-template"]'),
    ).toHaveCount(1);
    await page.getByTestId('launch-profile-picker').selectOption('cached-template');
    await page.getByTestId('launch-settings').locator('summary').click();
    await page.getByTestId('override-mode').click();
    await page.getByRole('option', { name: 'plan', exact: true }).click();
    const staged = await page.evaluateHandle(() => {
      const transfer = new DataTransfer();
      transfer.items.add(new File(['preserved'], 'preserved.txt'));
      return transfer;
    });
    await page.getByTestId('scratch-picker-dropzone').dispatchEvent('drop', {
      dataTransfer: staged,
    });

    await page.getByRole('link', { name: 'Manage profiles' }).click();
    await page.getByTestId('profile-picker').selectOption('cached-template');
    const profileDelete = page.getByTestId('profile-delete');
    await profileDelete.getByRole('button', { name: 'Delete' }).click();
    await expect(profileDelete.getByRole('button', { name: 'Confirm' })).toBeFocused();
    await page.keyboard.press('Escape');
    await expect(profileDelete.getByRole('button', { name: 'Delete' })).toBeFocused();
    await profileDelete.getByRole('button', { name: 'Delete' }).click();
    await profileDelete.getByRole('button', { name: 'Cancel' }).click();
    await expect(profileDelete.getByRole('button', { name: 'Delete' })).toBeFocused();
    await profileDelete.getByRole('button', { name: 'Delete' }).click();
    await profileDelete.getByRole('button', { name: 'Confirm' }).click();
    await expect(
      page.getByTestId('profile-picker').locator('option[value="cached-template"]'),
    ).toHaveCount(0);
    await page.goBack();

    await expect(
      page.getByTestId('launch-profile-picker').locator('option[value="cached-template"]'),
    ).toHaveCount(0);
    await expect(page.getByPlaceholder(repoPlaceholder)).toHaveValue(weaver.repoPath);
    await expect(page.getByPlaceholder('Add a /health endpoint')).toHaveValue('Keep this draft');
    await expect(page.getByTestId('override-mode')).toHaveValue('plan');
    await expect(page.getByTestId('scratch-picker-file')).toContainText('preserved.txt');
  });
});
