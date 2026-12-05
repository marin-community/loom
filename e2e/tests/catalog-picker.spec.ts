import { test, expect } from '../fixtures/weaver';

// The model picker is catalogue-driven: builtin harnesses ship no static model
// lists anymore, the first-boot gate probes the installed harnesses before the
// HTTP port opens, and the picker renders exactly what a probe stored.
//
// These specs run against the `catalogServer` fixture: a server booted with
// the catalogue enabled and every harness's ACP command pointed at the
// `acp-catalog-fixture` adapter, with stubbed `claude` and `cursor-agent`
// binaries on PATH so those harnesses read as installed. The journey picks
// the cursor harness, whose probe initialize opts into the parameterized
// model picker, so the fixture adapter advertises bare fixture-alpha/beta/
// gamma ids with per-model effort options — the whole gate → probe →
// picker → launch journey runs hermetically, no live CLI, no credentials —
// exactly the seam the real harnesses use.

const HEADERS = { 'content-type': 'application/json' };

test.describe('the catalogue-driven model picker', () => {
  test('offers the probed catalogue and launches the selected model', async ({
    page,
    catalogServer,
  }) => {
    const { baseUrl, repoPath } = catalogServer;
    await page.setViewportSize({ width: 1360, height: 900 });
    await page.goto(`${baseUrl}/sessions/new`);

    const repo = page.getByPlaceholder('owner/name or /home/you/code/project');
    const goal = page.getByPlaceholder('Add a /health endpoint');
    await repo.fill(repoPath);
    await goal.fill('say hi');

    // The launch overrides: pick the Cursor harness, whose slot the stubbed
    // `cursor-agent` binary and the fixture adapter fill. Cursor opts into
    // the parameterized model picker at initialize, so the fixture serves
    // bare model ids with per-model options — the seam the live picker runs
    // on. The fixture advertises only default/plan modes, so the session's
    // mode must leave the profile's `auto` behind too.
    await page.getByTestId('launch-settings').locator('summary').click();
    await page.getByTestId('override-agent').click();
    await page.getByRole('option', { name: 'Cursor', exact: true }).click();
    await page.getByTestId('override-mode').click();
    await page
      .getByTestId('model-options')
      .getByRole('option', { name: 'default', exact: true })
      .click();

    // The model combobox offers the catalogue the first-boot gate probed —
    // the fixture's models, not a code-shipped list.
    await page.getByTestId('override-model').click();
    for (const label of ['Fixture Alpha', 'Fixture Beta', 'Fixture Gamma']) {
      await expect(page.getByRole('option', { name: label, exact: true })).toBeVisible();
    }
    await page.getByRole('option', { name: 'Fixture Beta', exact: true }).click();

    // The effort choices are per-model: beta advertises Medium, alpha does
    // not. Selecting beta's effort proves the per-model options flowed too.
    await page.getByTestId('override-effort').click();
    await expect(page.getByRole('option', { name: 'Medium', exact: true })).toBeVisible();
    await page.getByRole('option', { name: 'Medium', exact: true }).click();

    await expect(page.getByTestId('create-session')).toBeEnabled();
    await page.getByTestId('create-session').click();
    await expect(page).toHaveURL(/\/s\/[^/]+$/);
    const id = page.url().split('/').pop() as string;

    // The selection rode through to the session's resolved launch.
    const res = await fetch(`${baseUrl}/api/sessions/get`, {
      method: 'POST',
      headers: HEADERS,
      body: JSON.stringify({ session: id }),
    });
    const view = (await res.json()) as {
      protocol: string;
      resolved_launch: { model: string; effort: string } | null;
    };
    expect(view.protocol).toBe('acp');
    expect(view.resolved_launch?.model).toBe('fixture-beta');
    expect(view.resolved_launch?.effort).toBe('medium');

    // The live session runs against the fixture adapter, which answers in the
    // selected model's voice — the echo proves the model id reached the
    // adapter through the launch handshake's config application.
    await expect(page.getByTestId('acp-conversation')).toBeVisible();
    await expect(page.getByTestId('acp-conversation')).toContainText('Fixture Beta says:');
  });
});
