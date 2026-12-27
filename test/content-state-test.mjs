/* 内容脚本直连接管回归测试（纯离线，用最小 DOM/Chrome API 模拟）
 * 覆盖：同步阻止默认下载、设置变更实时生效、dispatch 失败回退原生下载、非下载链接忽略。
 * 运行： node test/content-state-test.mjs
 */
import { readFileSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import vm from 'node:vm';
import assert from 'node:assert/strict';

const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');
const CODE = readFileSync(join(ROOT, 'content', 'content.js'), 'utf8');
const RELEASE = 'https://github.com/o/r/releases/download/v1.0.0/app-1.0.0.zip';

const tick = (n = 4) => new Promise(res => setImmediate(() => --n > 0 ? setImmediate(res) : res()));

function harness() {
  const listeners = {};
  const storageListeners = [];
  const sent = [];
  let state = {
    active: true, markLinks: true, clickToast: false, codeload: false,
    directReady: false, best: { name: 'X', host: 'x.test' },
    hashAuto: true,
    hash: { enabled: true, auto: true, hasToken: true },
  };
  let hangBadge = false;
  let intentThrows = false;
  let intentReply = { ok: true, dispatched: true, taskId: 'T1' };

  const el = () => ({
    style: {}, className: '', textContent: '', title: '', _t: null,
    setAttribute() {}, removeAttribute() {}, appendChild() {},
    insertBefore() {}, remove() {}, setAttributeNode() {},
  });
  const document = {
    addEventListener: (type, fn) => { (listeners[type] ||= []).push(fn); },
    querySelectorAll: () => [],
    querySelector: () => null,
    getElementById: () => null,
    createElement: el,
    documentElement: el(),
  };
  class MutationObserver {
    constructor(cb) { this.cb = cb; }
    observe() {}
    disconnect() {}
  }
  const location = { href: 'https://github.com/o/r/releases/tag/v1.0.0' };
  const chrome = {
    runtime: {
      sendMessage: msg => {
        sent.push(msg);
        if (msg.type === 'badge-info') {
          if (hangBadge) return new Promise(() => {});
          return Promise.resolve(state);
        }
        if (msg.type === 'intent') {
          if (intentThrows) return Promise.reject(new Error('bg crashed'));
          return Promise.resolve(intentReply);
        }
        return Promise.resolve({});
      },
    },
    storage: { onChanged: { addListener: fn => storageListeners.push(fn) } },
  };

  const ctx = vm.createContext({
    chrome, browser: undefined, document, MutationObserver, location,
    console: { log() {} }, URL, setTimeout, clearTimeout, Promise,
  });
  vm.runInContext(CODE, ctx, { filename: 'content/content.js' });

  return {
    sent, location,
    get state() { return state; },
    set state(v) { state = v; },
    setIntentReply(v) { intentReply = v; },
    setHang(v) { hangBadge = v; },
    click(href = RELEASE, mods = {}) {
      const handler = (listeners.click || []).slice(-1)[0];
      assert.ok(handler, '内容脚本应注册 click 监听');
      const ev = Object.assign({
        target: { closest: () => ({ href }) },
        defaultPrevented: false,
        button: 0,
        metaKey: false, ctrlKey: false, shiftKey: false, altKey: false,
        preventDefault() { this.defaultPrevented = true; },
        stopPropagation() {},
      }, mods);
      const p = handler(ev);
      return Promise.resolve(p).then(() => tick(8)).then(() => ev);
    },
    setIntentThrow(v) { intentThrows = v; },
    changeSettings(key = 'settings') {
      assert.ok(storageListeners.length, '内容脚本应注册 storage.onChanged');
      storageListeners.forEach(fn => fn({ [key]: { newValue: 'x' } }, 'local'));
    },
  };
}

let pass = 0;
function ok(name, cond, extra) {
  assert.ok(cond, name + (extra ? ' → ' + extra : ''));
  pass++;
  console.log('  ✓', name);
}

(async () => {
  console.log('内容脚本直连状态测试');

  // 1. 直连未就绪：同步拦下再恢复原生下载，避免双份下载
  await tick();
  {
    const h = harness();
    await tick();
    const ev = await h.click();
    ok('未就绪时同步阻止默认下载', ev.defaultPrevented);
    ok('未就绪时恢复原生下载', h.location.href === RELEASE, h.location.href);
    ok('未就绪时不上报 intent', !h.sent.some(m => m.type === 'intent'));
    ok('未就绪时也查询状态', h.sent.some(m => m.type === 'badge-info'));
  }

  // 2. 页面不刷新，设置广播后 directReady=true → 同步阻止默认下载并上报
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    h.changeSettings();
    await tick(8);
    const ev = await h.click();
    ok('直连就绪时同步阻止浏览器下载', ev.defaultPrevented);
    const intent = h.sent.find(m => m.type === 'intent');
    ok('设置变更后无需刷新页面即可接管', !!intent);
    ok('intent 用的是官方直链', intent && intent.url === RELEASE, intent && intent.url);
    ok('intent 带正确文件名', intent && intent.name === 'app-1.0.0.zip', intent && intent.name);
  }

  // 3. 广播丢失时点击仍实时取状态
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    await h.click();
    ok('点击时实时取状态（广播丢失也能兜底）',
      h.sent.some(m => m.type === 'badge-info'));
  }

  // 4. dispatch 失败时恢复浏览器原生下载
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    h.setIntentReply({ ok: false, fallback: true, reason: 'local-service-not-ready' });
    await h.click();
    ok('dispatch 失败时恢复原生下载', h.location.href === RELEASE, h.location.href);
  }

  // 5. 后台异常 / 返回 ok:false 都应恢复原生下载，不能点击无反应
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    h.setIntentThrow(true);
    await h.click();
    ok('intent 抛异常时恢复原生下载', h.location.href === RELEASE, h.location.href);
  }
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    h.setIntentReply({ ok: false, reason: 'no-name' });
    await h.click();
    ok('ok:false（无 fallback 字段）也恢复下载', h.location.href === RELEASE, h.location.href);
  }

  // 6. 密钥变更也触发状态刷新（不只看 settings）
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    h.changeSettings('clientSecret');
    await tick(8);
    const ev = await h.click();
    ok('clientSecret 变更后无需刷新页面即可接管', ev.defaultPrevented &&
      h.sent.some(m => m.type === 'intent'));
  }

  // 7. 修饰键 / 非左键不接管
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true });
    const ev = await h.click(RELEASE, { ctrlKey: true });
    ok('Ctrl+点击不拦截', !ev.defaultPrevented && h.location.href !== RELEASE);
  }

  // 7b. 总开关/生效时段、自动校验、源码包镜像任一关闭都不接管
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true, active: false });
    const ev = await h.click();
    ok('扩展未生效时恢复原生下载', h.location.href === RELEASE && !h.sent.some(m => m.type === 'intent'));
    ok('扩展未生效时也已阻止默认下载再恢复', ev.defaultPrevented);
  }
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true, hashAuto: false });
    await h.click();
    ok('未开启自动校验时恢复原生下载', h.location.href === RELEASE && !h.sent.some(m => m.type === 'intent'));
  }
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true, codeload: false });
    const ARCHIVE = 'https://github.com/o/r/archive/refs/tags/v1.0.0.zip';
    await h.click(ARCHIVE);
    ok('源码包镜像关闭时 archive 链接恢复原生下载',
      h.location.href === ARCHIVE && !h.sent.some(m => m.type === 'intent'));
  }
  {
    const h = harness();
    await tick();
    h.state = Object.assign({}, h.state, { directReady: true, codeload: true });
    const ARCHIVE = 'https://github.com/o/r/archive/refs/tags/v1.0.0.zip';
    const ev = await h.click(ARCHIVE);
    ok('源码包镜像开启且自动校验开启时接管 archive 链接',
      ev.defaultPrevented && h.location.href !== ARCHIVE &&
      h.sent.some(m => m.type === 'intent' && m.url === ARCHIVE));
  }

  // 8. 非 GitHub 链接不应触发任何查询或上报
  {
    const h = harness();
    await tick();
    const before = h.sent.length;
    await h.click('https://example.com/a.zip');
    ok('非下载链接不触发查询', h.sent.length === before);
  }

  console.log('通过 ' + pass + ' 项');
  console.log('全部通过');
})().catch(e => { console.error('测试失败:', e.message); process.exit(1); });
