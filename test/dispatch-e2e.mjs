/* 端到端：扩展点击下载直连 /dispatch 创建 Gopeed 任务，不写 task.json
 * 运行： node test/dispatch-e2e.mjs
 * 用本机 mock 服务隔离 19317，不碰真实 Gopeed 与 outbox。
 */
import { spawn } from 'node:child_process';
import http from 'node:http';
import { mkdtempSync, rmSync, existsSync } from 'node:fs';
import { tmpdir, homedir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const EXT = join(ROOT, 'dist', 'edge');
const PORT = 9381;
const MOCK_PORT = 19320;
const BIN = process.env.MFL_BIN || [
  'C:/Program Files (x86)/Microsoft/Edge/Application/msedge.exe',
  'D:/scoop/apps/googlechrome/current/chrome.exe',
].find(p => p && existsSync(p));

const TEST_NAME = 'mfl-selftest.zip';
const TEST_URL = 'https://github.com/o/r/releases/download/v1/mfl-selftest.zip';
const SECRET = 'test-secret-0123456789abcdef';
const sleep = ms => new Promise(r => setTimeout(r, ms));

let pass = 0, fail = 0;
const failures = [];
const ok = (n, c, e) => {
  if (c) { pass++; console.log('  ✓ ' + n); return; }
  fail++; failures.push(n + (e ? ' → ' + e : '')); console.log('  ✗ ' + n + (e ? ' → ' + e : ''));
};
const eq = (n, a, b) => ok(n, a === b, 'got=' + JSON.stringify(a) + ' want=' + JSON.stringify(b));

const received = [];
const mock = http.createServer((req, res) => {
  let body = '';
  req.on('data', d => { body += d; });
  req.on('end', () => {
    res.setHeader('Access-Control-Allow-Origin', req.headers.origin || '*');
    res.setHeader('Access-Control-Allow-Private-Network', 'true');
    res.setHeader('Access-Control-Allow-Headers', 'Content-Type, X-MFL-Client');
    res.setHeader('Content-Type', 'application/json');
    if (req.method === 'OPTIONS') { res.writeHead(204); return res.end(); }
    if (req.headers['x-mfl-client'] !== SECRET) {
      res.writeHead(401);
      return res.end(JSON.stringify({ error: 'invalid client secret' }));
    }
    if (req.url.startsWith('/status')) {
      res.writeHead(200);
      return res.end(JSON.stringify({ name: 'Mirror Fastlane', ready: true, directMode: true, tokenConfigured: true }));
    }
    if (req.url.startsWith('/dispatch')) {
      let j = null;
      try { j = JSON.parse(body); } catch {}
      received.push(Object.assign({}, j, { _client: req.headers['x-mfl-client'] }));
      res.writeHead(200);
      return res.end(JSON.stringify({ taskId: 'mock-task-1' }));
    }
    if (req.url.startsWith('/result')) {
      res.writeHead(200);
      return res.end(JSON.stringify([{
        task_id: 'mock-task-1', name: TEST_NAME,
        actual: 'a'.repeat(64), state: 'ok', trust: 'pass', ts: Date.now(),
      }]));
    }
    res.writeHead(404); res.end('{}');
  });
});

const profile = mkdtempSync(join(tmpdir(), 'mfl-dispatch-'));
let browser;
let child;
await new Promise(resolve => mock.listen(MOCK_PORT, '127.0.0.1', resolve));

function connect(url) {
  return new Promise((res, rej) => {
    const ws = new WebSocket(url);
    let id = 0;
    const wait = new Map();
    ws.onopen = () => res({
      call(m, p = {}, s) {
        const mid = ++id;
        ws.send(JSON.stringify({ id: mid, method: m, params: p, sessionId: s }));
        return new Promise((o, n) => wait.set(mid, { o, n }));
      },
      close: () => ws.close(),
    });
    ws.onmessage = ev => {
      const m = JSON.parse(ev.data);
      if (m.id && wait.has(m.id)) {
        const { o, n } = wait.get(m.id);
        wait.delete(m.id);
        m.error ? n(new Error(m.error.message)) : o(m.result);
      }
    };
    ws.onerror = () => rej(new Error('ws error'));
  });
}

try {
  if (!BIN) throw new Error('未找到 Edge/Chrome 浏览器');
  child = spawn(BIN, [
    `--user-data-dir=${profile}`,
    `--load-extension=${EXT}`,
    `--disable-extensions-except=${EXT}`,
    `--remote-debugging-port=${PORT}`,
    '--no-first-run', '--no-default-browser-check',
    '--headless=new', 'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe'] });

  let ver = null;
  for (let i = 0; i < 40 && !ver; i++) {
    try { ver = await (await fetch(`http://127.0.0.1:${PORT}/json/version`)).json(); }
    catch { await sleep(500); }
  }
  if (!ver) throw new Error('CDP 未就绪');
  browser = await connect(ver.webSocketDebuggerUrl);
  await sleep(1800);

  const { targetInfos } = await browser.call('Target.getTargets');
  let sid = null;
  for (const t of targetInfos.filter(x => x.type === 'service_worker' && x.url.startsWith('chrome-extension://'))) {
    try {
      const { sessionId } = await browser.call('Target.attachToTarget', { targetId: t.targetId, flatten: true });
      const r = await browser.call('Runtime.evaluate', {
        expression: 'chrome.runtime.getManifest().name', returnByValue: true,
      }, sessionId).catch(() => null);
      if (r && r.result && ['镜像快车道', 'Mirror Fastlane'].includes(r.result.value)) { sid = sessionId; break; }
    } catch {}
  }
  if (!sid) throw new Error('扩展未加载');
  await browser.call('Runtime.enable', {}, sid);

  const evalIn = async expr => {
    const r = await browser.call('Runtime.evaluate', {
      expression: expr, awaitPromise: true, returnByValue: true,
    }, sid);
    if (r.exceptionDetails) {
      throw new Error((r.exceptionDetails.exception && r.exceptionDetails.exception.description) || r.exceptionDetails.text);
    }
    return r.result.value;
  };

  console.log('\n1. 直连就绪状态与密钥鉴权');
  await evalIn(`(async () => {
    await ext.storage.local.set({ directHost: 'http://127.0.0.1:${MOCK_PORT}' });
    return await handlers['set-client-secret']({ secret: '${SECRET}' });
  })()`);
  const st = await evalIn(`(async () => JSON.stringify(await handlers['direct-status']()))()`);
  console.log('  ' + st);
  ok('direct-status 返回 ready', JSON.parse(st).ready === true);

  console.log('\n1b. 密钥错误时返回 authError');
  const bad = await evalIn(`(async () => JSON.stringify(await handlers['set-client-secret']({ secret: 'wrong-secret-000000000000' })))()`);
  ok('401 被识别为 authError', JSON.parse(bad).authError === true, bad);
  await evalIn(`(async () => { await handlers['set-client-secret']({ secret: '${SECRET}' }); })()`);

  console.log('\n2. 关闭哈希开关时不接管（回退浏览器原生下载）');
  const off = await evalIn(`(async () => {
    const s = await getSettings();
    await setSettings({ hash: Object.assign({}, s.hash, { enabled: false, auto: false }) });
    return await handlers['intent']({ url: '${TEST_URL}', name: '${TEST_NAME}' });
  })()`);
  console.log('  ' + JSON.stringify(off));
  eq('关闭自动校验后返回 fallback', off && off.fallback, true);
  eq('原因是 disabled', off && off.reason, 'disabled');
  eq('未向本机服务发 dispatch', received.length, 0);

  console.log('\n2b. 开启开关后直连接管');
  const on = await evalIn(`(async () => {
    const s = await getSettings();
    await setSettings({ hash: Object.assign({}, s.hash, { enabled: true, auto: true }) });
    return await handlers['intent']({ url: '${TEST_URL}', name: '${TEST_NAME}' });
  })()`);
  eq('dispatch 成功', on && on.ok, true);
  eq('返回 taskId', on && on.taskId, 'mock-task-1');

  console.log('\n3. dispatch 载荷契约');
  const p = received[received.length - 1];
  eq('dispatch 带 X-MFL-Client 密钥', p && p._client, SECRET);
  ok('finalUrl 含镜像基址与官方直链', !!(p && p.finalUrl && p.finalUrl.includes(TEST_URL)), p && p.finalUrl);
  eq('文件名正确', p && p.name, TEST_NAME);
  ok('expected 字段存在', p && typeof p.expected === 'string', typeof (p && p.expected));
  ok('带来源锚点',
    p && typeof p.repo === 'string' && typeof p.tag === 'string' &&
    typeof p.assetId === 'number' && typeof p.size === 'number',
    JSON.stringify(p && { repo: p.repo, tag: p.tag, assetId: p.assetId, size: p.size }));
  ok('ts 为毫秒级', p && String(p.ts).length === 13, String(p && p.ts));

  console.log('\n3b. 源码包拆分时 archive 链接走 archive 镜像');
  const arc = await evalIn(`(async () => {
    const prevMirrors = await getMirrors();
    const s = await getSettings();
    await ext.storage.local.set({ mirrors: [
      { id: 'p', name: 'Primary', base: 'https://primary.example', enabled: true, healthy: true, score: 100, stats: {}, rawStats: {} },
      { id: 'a', name: 'Archive', base: 'https://archive.example', enabled: true, healthy: true, score: 50, stats: {}, rawStats: {} },
    ] });
    await setSettings({
      split: Object.assign({}, s.split, { enabled: true }),
      codeload: Object.assign({}, s.codeload, { enabled: true }),
    });
    const r = await handlers['intent']({ url: 'https://github.com/o/r/archive/refs/tags/v1.zip', name: 'v1.zip' });
    await ext.storage.local.set({ mirrors: prevMirrors });
    await setSettings({ split: s.split, codeload: s.codeload });
    return r;
  })()`);
  const apr = received[received.length - 1];
  ok('archive 调度成功', arc && arc.ok === true, JSON.stringify(arc));
  ok('archive finalUrl 使用 secondary 镜像',
    !!(apr && apr.finalUrl && apr.finalUrl.startsWith('https://archive.example/https://github.com/o/r/archive/')),
    apr && apr.finalUrl);

  console.log('\n4. 不再写 task.json 降级文件');
  const dl = join(homedir(), 'Downloads', '_mfl-tasks', TEST_NAME + '.task.json');
  ok('下载目录无 task.json', !existsSync(dl), dl);

  console.log('\n5. 结果消费与旧入口移除');
  await evalIn(`(async () => { await ext.storage.local.set({ resultSince: 0 }); return await handlers['poll-outbox'](); })()`);
  const hs = await evalIn(`(async () => JSON.stringify(await handlers['hash-state']()))()`);
  const hsj = JSON.parse(hs);
  ok('记录了 taskId', !!(hsj.lastTask && hsj.lastTask.taskId === 'mock-task-1'), hs);
  ok('结果进入 verifyStatus', !!(hsj.verifyStatus && hsj.verifyStatus.name === TEST_NAME), hs);
  eq('hash-task 入口已移除', await evalIn(`typeof handlers['hash-task']`), 'undefined');
} catch (e) {
  console.error('\n异常: ' + e.message);
  fail++; failures.push('异常: ' + e.message);
} finally {
  try { browser && browser.close(); } catch {}
  try { child && child.kill(); } catch {}
  await sleep(600);
  mock.close();
  try { rmSync(profile, { recursive: true, force: true }); } catch {}
}

console.log('\n' + '─'.repeat(52));
console.log(`通过 ${pass}  失败 ${fail}`);
if (fail) {
  console.log('\n失败项：');
  failures.forEach(f => console.log('  ✗ ' + f));
  process.exit(1);
}
console.log('全部通过');
