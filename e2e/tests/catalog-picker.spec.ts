import { test, expect } from '../fixtures/weaver';

test.use({ catalogProbe: true });

test('catalogued model, effort and fast choices save through the profile editor', async ({
  page,
  weaver,
}) => {
  const name = `catalog-picker-${Date.now()}`;
  const agents = await fetch(`${weaver.baseUrl}/api/agents/list`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: '{}',
  });
  expect(agents.ok).toBeTruthy();
  const registry = (await agents.json()) as {
    agents: { kind: string; models: { id: string; efforts: { id: string }[]; fast: { id: string }[] }[] }[];
  };
  const claude = registry.agents.find((agent) => agent.kind === 'claude');
  expect(claude?.models.find((model) => model.id === 'fake-deep')).toMatchObject({
    efforts: expect.arrayContaining([expect.objectContaining({ id: 'high' })]),
    fast: expect.arrayContaining([expect.objectContaining({ id: 'true' })]),
  });

  await page.goto(`${weaver.baseUrl}/settings?tab=agents`);
  await page.getByRole('button', { name: '+ Add profile' }).click();
  const editor = page.getByTestId('profile-editor');
  await editor.getByLabel('Name', { exact: true }).fill(name);
  await page.getByTestId('profile-agent').click();
  await page.getByRole('option', { name: 'Opencode', exact: true }).click();
  await page.getByTestId('profile-mode').click();
  await expect(page.getByRole('option', { name: 'plan', exact: true })).toBeVisible();
  await expect(page.getByRole('option', { name: 'acceptEdits', exact: true })).toHaveCount(0);
  await page.keyboard.press('Escape');
  await page.getByTestId('profile-agent').click();
  await page.getByRole('option', { name: 'Claude', exact: true }).click();
  await page.getByTestId('profile-mode').click();
  await expect(page.getByRole('option', { name: 'acceptEdits', exact: true })).toBeVisible();
  await page.keyboard.press('Escape');
  await page.getByTestId('profile-model').click();
  await page.getByRole('option', { name: 'Fake deep', exact: true }).click();
  await page.getByTestId('profile-effort').click();
  await page.getByRole('option', { name: 'High', exact: true }).click();
  await page.getByTestId('profile-fast').click();
  await page.getByRole('option', { name: 'On', exact: true }).click();
  await page.getByTestId('profile-save').click();
  await expect(page.getByText(`Saved ${name}.`)).toBeVisible();

  const saved = await fetch(`${weaver.baseUrl}/api/profiles/get`, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ name }),
  });
  expect(saved.ok).toBeTruthy();
  expect(await saved.json()).toMatchObject({
    agent_kind: 'claude',
    model: 'fake-deep',
    effort: 'high',
    fast: 'true',
  });
});
