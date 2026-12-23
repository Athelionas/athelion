import { PASSWORD, expect, inspect, test } from './fixtures';

test('a wrong password is refused and the right one opens the list', async ({ page, problems }) => {
  void problems;
  await page.goto('/');
  const field = page.locator('#password');
  await expect(field).toBeVisible();
  await inspect(page, 'login');
  await field.fill('not the password');
  await field.press('Enter');
  await expect(page.getByRole('alert')).not.toBeEmpty();
  await expect(page.locator('.shell')).toHaveCount(0);
  await inspect(page, 'login-refused');
  await field.fill(PASSWORD);
  await field.press('Enter');
  await expect(page.locator('.shell')).toBeVisible();
  await expect(page.locator('li.row')).toHaveCount(0);
  await inspect(page, 'list-empty');
});
