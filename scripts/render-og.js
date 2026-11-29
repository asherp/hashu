// Renders site/og/card.html to site/og.png (1200x630), the link preview
// image the splash page and mint landing point og:image / twitter:image at.
// Needs Playwright with Chromium: node scripts/render-og.js
const path = require('path');
const { chromium } = require('playwright');

(async () => {
  const root = path.join(__dirname, '..', 'site');
  const browser = await chromium.launch();
  const page = await browser.newPage({ viewport: { width: 1200, height: 630 }, deviceScaleFactor: 1 });
  await page.goto('file://' + path.join(root, 'og', 'card.html'));
  await page.screenshot({ path: path.join(root, 'og.png') });
  await browser.close();
})();
