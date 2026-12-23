// The screens of the web UI in a headless Chromium, against a daemon that
// each worker starts for itself on loopback with a state directory of its
// own. The browser is the system's, so that nothing is downloaded.
//
//   ATHELION_DAEMON   the daemon to run (default: ../target/release/athelion-daemon)
//   CHROMIUM          the browser to run (default: the first found on this system)
import { existsSync } from 'node:fs';
import { defineConfig } from '@playwright/test';

const browser = process.env.CHROMIUM ?? ['/usr/bin/chromium', '/usr/bin/chromium-browser', '/usr/bin/google-chrome-stable'].find((path) => existsSync(path));

export default defineConfig({
  testDir: 'tests/e2e',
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
