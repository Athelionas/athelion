// The screens of the web UI in a headless Chromium, against a daemon that
// each worker starts for itself on loopback with a state directory of its
// own. The browser is the system's, so that nothing is downloaded.
//
//   ATHELION_DAEMON   the daemon to run (default: ../target/release/athelion-daemon)
//   CHROMIUM          the browser to run (default: the first found on this system)
// Where either is missing the screens are not tested, and that is said;
// with SCREENS=required it is an error instead (as in tools/ci.sh).
import { existsSync } from 'node:fs';
import { join } from 'node:path';
import { defineConfig } from '@playwright/test';

const browser = process.env.CHROMIUM ?? ['/usr/bin/chromium', '/usr/bin/chromium-browser', '/usr/bin/google-chrome-stable'].find((path) => existsSync(path));

const daemon = process.env.ATHELION_DAEMON ?? join(import.meta.dirname, '../target/release/athelion-daemon');
const missing = !browser ? 'no Chromium on this system' : !existsSync(daemon) ? `no daemon at ${daemon}` : undefined;
if (missing && process.env.SCREENS === 'required') throw new Error(`the screens cannot be tested: ${missing}`);
if (missing && !process.env.TEST_WORKER_INDEX) console.warn(`The screens are not tested: ${missing}.`);

export default defineConfig({
  testDir: 'tests/e2e',
  // (A pattern that matches no file, where the tests cannot run.)
  testMatch: missing ? 'nothing-to-run' : undefined,
  outputDir: 'test-results',
  // The tests of one file share a daemon and follow one another.
  fullyParallel: false,
  workers: process.env.CI ? 2 : 4,
  forbidOnly: Boolean(process.env.CI),
  timeout: 45_000,
  expect: { timeout: 8_000 },
  reporter: [['list']],
  use: {
    viewport: { width: 1440, height: 1000 },
    launchOptions: { executablePath: browser, args: ['--no-sandbox'] },
    trace: 'retain-on-failure',
    screenshot: 'only-on-failure',
  },
});
