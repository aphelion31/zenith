// CI-only browser check: real Zenith API and temporary database fixtures, no mocked history response.
import { chromium } from 'playwright';

const browser = await chromium.launch({ headless: true, channel: 'chrome' });
const page = await browser.newPage({ baseURL: 'http://127.0.0.1:3300' });
page.setDefaultTimeout(30000);
try {
  // Enable only this browser's boot data. Production remains disabled until this flow passes.
  await page.route('**/static/grafana-boot.js', async (route) => {
    const response = await route.fetch();
    if (!response.ok()) throw new Error(`boot script: ${response.status()}`);
    const script = await response.text();
    await route.fulfill({ response, body: `${script}\nwindow.grafanaBootData.settings.unifiedAlerting.notificationHistoryEnabled = true;` });
  });
  await page.goto('/alerting/grafana/compare-alert/view');
  const requested = page.waitForResponse((response) => {
    if (!response.url().includes('/notification/query') || response.request().method() !== 'POST') return false;
    try { return response.request().postDataJSON().ruleUID === 'compare-alert'; } catch { return false; }
  });
  await page.getByRole('tab', { name: 'Notifications', exact: true }).click();
  const response = await requested;
  if (!response.ok()) throw new Error(`history query: ${response.status()}`);
  const data = await response.json();
  if (!data.entries?.some((entry) => entry.receiver === 'History match')) throw new Error('matching entry missing');
  if (data.entries.some((entry) => entry.receiver === 'History other')) throw new Error('unrelated entry leaked into rule history');
  await page.getByText('History match', { exact: true }).first().waitFor();
  if (await page.getByText('History other', { exact: true }).count()) throw new Error('unrelated entry rendered');
} finally {
  await browser.close();
}
