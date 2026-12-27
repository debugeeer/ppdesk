// 隐私屏屏保背景：把 art.html 画的图导出成 src/renderer/assets/privacy/*.jpg。用法：NODE_PATH=<playwright-core 所在的 node_modules> node design/privacy/render.cjs
const { chromium } = require('playwright-core');
const out = require('path').join(__dirname, '../../src/renderer/assets/privacy');
(async () => {
  const b = await chromium.launch({ channel: 'chrome' });
  await Promise.all(['lake', 'hills', 'dunes', 'clouds', 'busy'].map(async (k) => {
    const p = await b.newPage({ viewport: { width: 1920, height: 1080 } });
    await p.goto(`file://${__dirname}/art.html?bare=1&k=${k}`);
    await p.screenshot({ path: `${out}/${k}.jpg`, type: 'jpeg', quality: 88 });
  }));
  await b.close();
})();
