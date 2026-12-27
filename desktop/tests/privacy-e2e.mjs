// 隐私屏完整链路（Windows，管理员；只在一次性测试机上跑：会遮屏、最后锁屏）：
//   本地信令 + Rust 被控端（真实屏幕）+ Rust 控制端：设置里没允许 → 开不了；允许后开 / 关；开着时断开 → 被控电脑锁屏。
// 先装好系统服务（ppdesk.exe --lock-install）和 server 依赖。用法：node tests/privacy-e2e.mjs <dev-flags 构建的 ppdesk.exe>
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '../..');
const EXE = path.resolve(process.argv[2]);
const TMP = fs.mkdtempSync(path.join(os.tmpdir(), 'ppdesk-privacy-'));
const PORT = 8879;
const procs = [];
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
async function until(what, fn, timeout = 20000) {
  let last;
  for (let t = Date.now(); Date.now() - t < timeout; await sleep(150)) {
    try {
      const v = await fn();
      if (v) return console.log('✓', what), v;
    } catch (e) {
      last = e;
    }
  }
  throw new Error(`等不到：${what}${last ? `（${last.message}）` : ''}`);
}

class App {
  constructor(name, config, env) {
    this.dir = path.join(TMP, name);
    this.e2e = path.join(TMP, name + '-e2e');
    fs.mkdirSync(this.dir, { recursive: true });
    fs.mkdirSync(this.e2e);
    fs.writeFileSync(path.join(this.dir, 'config.json'), JSON.stringify(config));
    this.n = 0;
    this.proc = spawn(EXE, ['--hidden'], {
      env: { ...process.env, PPDESK_SERVER: `ws://127.0.0.1:${PORT}`, PPDESK_USER_DATA: this.dir, PPDESK_E2E_DIR: this.e2e, ...env }, stdio: 'ignore',
    });
    procs.push(this.proc);
  }
  state() { return JSON.parse(fs.readFileSync(path.join(this.e2e, 'state.json'), 'utf8')); }
  log() { return fs.readFileSync(path.join(this.dir, 'logs', 'ppdesk.log'), 'utf8'); }
  async run(window, js) {
    const id = ++this.n;
    const f = path.join(this.e2e, 'result.jsonl');
    fs.appendFileSync(path.join(this.e2e, 'cmd.jsonl'), JSON.stringify({ id, window, js }) + '\n');
    for (let t = Date.now(); Date.now() - t < 8000; await sleep(50)) {
      const r = fs.existsSync(f) && fs.readFileSync(f, 'utf8').split('\n').filter(Boolean).map((l) => JSON.parse(l)).find((x) => x.id === id);
      if (r) {
        if (!r.ok) throw new Error(r.error);
        return r.value;
      }
    }
    throw new Error('页面没有回应');
  }
}

let code = 0;
let host;
try {
  procs.push(spawn(process.execPath, [path.join(ROOT, 'server/index.js')], {
    env: { ...process.env, PORT: String(PORT), HOST: '127.0.0.1', DATA_FILE: path.join(TMP, 'devices.json'), ICE_SERVERS: '[]' }, stdio: 'ignore',
  }));
  await until('信令服务器', async () => (await fetch(`http://127.0.0.1:${PORT}/health`)).ok);
  host = new App('host', { allowRemote: true, verifyMode: 'temp' }, { PPDESK_AUTO_ACCEPT: '1' });
  const ctl = new App('ctl', {}, {});
  await until('两端上线', () => host.state().online && ctl.state().online);
  const set = (v) => host.run('main', `try { await window.ppdesk.setSettings({ allowPrivacy: ${v} }); return 'ok'; } catch (e) { return String(e.message || e); }`);
  const btn = "document.getElementById('btn-privacy')";
  const on = (v) => async () => (await ctl.run('viewer', `return ${btn}.classList.contains('on');`)) === v;
  const click = () => ctl.run('viewer', `${btn}.click();`);
  const toast = (re) => async () => re.test(await ctl.run('viewer', "return document.getElementById('toasts').textContent;"));
  const log = (re) => () => re.test(host.log());
  const connect = async () => {
    await until('控制端主界面', () => ctl.run('main', "return !!document.getElementById('partner-id');"));
    await ctl.run('main', `const i = document.getElementById('partner-id'); i.value = '${host.state().deviceId}';
      i.dispatchEvent(new Event('input', { bubbles: true })); document.getElementById('btn-connect').click();`);
    await until('验证码输入框', () => ctl.run('viewer', "return document.getElementById('code-input').offsetParent !== null;"));
    await ctl.run('viewer', `const i = document.getElementById('code-input'); i.value = '${host.state().tempCode}';
      i.dispatchEvent(new Event('input', { bubbles: true })); await new Promise((r) => setTimeout(r, 50)); document.getElementById('code-submit').click();`);
    await until('连上，菜单里有「隐私屏」', () => ctl.run('viewer', `return !${btn}.hidden;`), 40000);
  };

  await connect();
  await click();
  await until('没允许时开不了，并提示去设置', toast(/允许隐私屏|Allow Privacy/));
  if (!(await on(false)())) throw new Error('开关不应变成开');
  const r = await set(true);
  if (r === 'ok') throw new Error('远程期间不应能打开「允许隐私屏」');
  console.log('✓ 远程期间改设置被拒绝：', r);
  await ctl.run('viewer', "document.getElementById('btn-disconnect').click();");
  await until('会话结束', () => !host.state().activeSessions?.length);
  await until('结束后可以允许', async () => (await set(true)) === 'ok');

  await connect();
  await click();
  await until('已开启', on(true));
  // 换成自己的图（控制端现画一张），再换预设
  await ctl.run('viewer', `document.getElementById('btn-saver').click();
    const c = document.createElement('canvas'); c.width = 800; c.height = 600; const g = c.getContext('2d'); g.fillStyle = '#2a7'; g.fillRect(0, 0, 800, 600);
    const b = await new Promise((r) => c.toBlob(r, 'image/png')); const d = new DataTransfer(); d.items.add(new File([b], 'a.png', { type: 'image/png' }));
    const f = document.querySelector('.saver-dlg input'); f.files = d.files; f.dispatchEvent(new Event('change'));`);
  await until('自定义图片选上了', () => ctl.run('viewer', "return !!document.querySelector('.mine .saver-card.on');"));
  await ctl.run('viewer', "document.querySelector('.saver-dlg .primary').click();");
  await until('换成自定义图片', toast(/屏保已更换|Screensaver changed/));
  await sleep(2500);
  await ctl.run('viewer', "document.getElementById('btn-saver').click(); document.querySelectorAll('.presets .saver-card')[2].click(); document.querySelector('.saver-dlg .primary').click();");
  await until('换成预设', toast(/屏保已更换|Screensaver changed/));
  if (/解码失败/.test(host.log())) throw new Error('自定义图片解码失败');
  await until('换屏保后仍开着', on(true));
  await sleep(1500);
  await click();
  await until('已关闭', on(false));
  if (/已锁屏/.test(host.log())) throw new Error('手动关闭不应锁屏');
  await click();
  await until('再次开启', on(true));
  await ctl.run('viewer', "document.getElementById('btn-disconnect').click();");
  await until('断开后先锁屏、再撤遮罩', log(/已锁屏，撤掉遮罩/));
  console.log('全部通过');
} catch (e) {
  code = 1;
  console.error('失败：', e.message);
} finally {
  try { console.log(host.log().split('\n').filter((l) => /privacy|WARN|ERROR/.test(l)).slice(-30).join('\n')); } catch (_) { /* 没起来 */ }
  procs.forEach((p) => p.kill());
}
process.exit(code);
