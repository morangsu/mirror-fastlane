/* 镜像快车道 - 后台（Service Worker / 事件页 通用） */
'use strict';

if (typeof importScripts === 'function' && typeof MFL === 'undefined') {
  importScripts('lib/core.js', 'lib/gh-hash.js', 'lib/header-cache.js', 'lib/sniff-store.js', 'lib/debug-log.js');
}

const ext = (typeof browser !== 'undefined' && browser.runtime) ? browser : chrome;
// 调试日志：正式包里 DBG 存在但 enabled=false，所有调用都是空操作
const dbg = (area, msg, data) => { if (typeof DBG !== 'undefined') DBG.log(area, msg, data); };

const K = {
  settings: 'settings',
  mirrors: 'mirrors',
  lastProbe: 'lastProbe',
  lastOnDemand: 'lastOnDemand',
  listFetched: 'listFetched',
  listAttempt: 'listAttempt',
  listMissing: 'listMissing',
  intents: 'dlIntents',
  outboxRows: 'outboxRows',     // 最近校验结果快照（供 popup 使用）
  outboxReady: 'outboxReady',   // 是否已与本机调度器接通
  resultSince: 'resultSince',   // 已消费的本机结果时间戳
  verifyStatus: 'verifyStatus', // 最近一条校验结论
  pairAttempt: 'pairAttempt',   // 上次自动配对尝试时间（跨 SW 唤醒节流）
  ruleFingerprint: 'ruleFingerprint',
  rawSample: 'rawSample',       // 最近 N 条「看得到结果」的 raw 请求
  rawPending: 'rawPending',     // 已发起、还没结算的 raw 请求（跨 SW 唤醒保留）
  rawReprobeAt: 'rawReprobeAt', // 上次因失败率触发重测的时间（冷却）
  rawUnknown: 'rawUnknown',     // 观测不到结果的次数（多半是镜像域名没授权）
  dlFailures: 'dlFailures',     // 真实下载失败计数（按 host）
  removedBuiltin: 'removedBuiltin', // 用户手动删掉的内置镜像（host → ts），升级补齐时跳过
  updateInfo: 'updateInfo',     // 最近一次检查更新的报告（含 Release 说明，缓存 6 小时）
};

const PROBE_TIMEOUT_MS = 12000;
const PROBE_RAW_TIMEOUT_MS = 6000;   // raw 是小文件，6 秒足够；超时只影响这一个分片
const PROBE_BYTES = 65536;           // 64 KB/镜像：一轮全量约 1.1 MB，比原来的 4.3 MB 省 4 倍
const RAW_PROBE_BYTES = 65536;       // raw 探测同样按 64 KB 封顶，防异常大响应
const INTENTS_MAX = 60;              // 下载意图最多保留 60 条
// 同时探测几个镜像：3 → 6。17 条全量从 ~6 轮降到 ~3 轮；峰值带宽 6×64 KB=384 KB，
// 仍低于旧版 3×256 KB=768 KB，对镜像的压力反而更小。慢镜像/坏镜像不再逐个排队拖时间。
const PROBE_CONCURRENCY = 6;
const PROBE_ROTATE_MAX = 6;          // 非手动探测每轮最多测这几个「最久没测」的，其余沿用旧数据
const PROBE_GAP_MS = 30 * 60 * 1000;   // 按需探测的最小间隔
const ALARM_PROBE = 'mfl-probe';
const ALARM_TICK = 'mfl-tick';
const ALARM_LIST = 'mfl-list';
const ALARM_RESULT = 'mfl-result';
const DIRECT_HOST = 'http://127.0.0.1:19317';
const LIST_REFRESH_MS = 24 * 3600 * 1000;   // 远程清单超过这个时间没取到过就自动拉一次
const LIST_RETRY_MS = 30 * 60 * 1000;       // 失败后的最小重试间隔：避免每次 SW 唤醒都重打一遍候选源
const LIST_DELETE_MS = 24 * 3600 * 1000;    // 镜像连续缺失超过这个时间才从列表移除（抗抖动）
const LIST_FETCH_TIMEOUT_MS = 8000;          // 单个清单来源超时
const LIST_FETCH_BUDGET_MS = 25000;         // 整轮清单获取总预算（直连 → 镜像 → 页面兜底）
const LIST_MAX_BYTES = 256 * 1024;          // 清单响应体上限：防恶意/异常大响应拖垮 SW
const LIST_MAX_MIRROR_CANDIDATES = 4;       // 经镜像拉清单最多试前几个（按分数）
// 内容脚本只允许调用这三类消息；其余配置/密钥/清单操作只允许扩展页（options/popup/verify）调用
const CONTENT_SCRIPT_TYPES = new Set(['badge-info', 'intent', 'maybe-probe', 'sniff-candidate']);
const RAW_SAMPLE_WINDOW_MS = 30 * 60 * 1000;
const RAW_PENDING_TTL_MS = 20000;           // 发起后 20s 还没结果 → 记为「无法观测」，不算进分母
const RAW_PENDING_MAX = 40;
const DL_FAILURE_COOLDOWN_MS = 10 * 60 * 1000;

/* -------------------------------- 检查更新 -------------------------------- */
// 只读取 GitHub 公开的 Release 信息：优先经本机服务（带缓存、有完整发布说明与 exe 下载链接），
// 没有本机服务时扩展自己直连 GitHub。api.github.com 权限已授权就用 API（有说明正文），
// 没授权则退回 github.com/releases/latest 的跳转地址拿版本号（github.com 是既有 host 权限，不需要新授权）。
const UPDATE_API_URL = 'https://api.github.com/repos/morangsu/mirror-fastlane/releases/latest';
const UPDATE_PAGE_URL = 'https://github.com/morangsu/mirror-fastlane/releases';
const UPDATE_CACHE_MS = 6 * 3600 * 1000;
const UPDATE_MAX_NOTES = 6000;

/* ---------------------------------- 存储 ---------------------------------- */

async function getSettings() {
  const o = await ext.storage.local.get(K.settings);
  return Object.assign({}, MFL.DEFAULT_SETTINGS, o[K.settings] || {});
}

async function setSettings(patch) {
  const cur = await getSettings();
  const next = Object.assign({}, cur, patch);
  await ext.storage.local.set({ [K.settings]: next });
  return next;
}

async function getMirrors() {
  const o = await ext.storage.local.get(K.mirrors);
  return Array.isArray(o[K.mirrors]) ? o[K.mirrors] : [];
}

async function setMirrors(list) {
  MFL.scoreMirrors(list);
  await ext.storage.local.set({ [K.mirrors]: list });
  return list;
}

/**
 * 镜像表的所有读-改-写都排队，且 fn 拿到的是「开始执行时」的最新列表。
 * 以前探测会先读一份快照、几十秒后整表写回，用户在这期间关掉的开关、删掉的镜像会被静默回滚
 * （CDP 复现：enabled_right_after_toggle=false → enabled_after_probe=true）。
 */
let mirrorChain = Promise.resolve();
function mutateMirrors(fn) {
  const run = mirrorChain.then(async () => {
    const list = await getMirrors();
    const next = await fn(list);
    if (next && Array.isArray(next)) await setMirrors(next);
    return next && Array.isArray(next) ? next : list;
  });
  mirrorChain = run.catch(() => {});   // 一次失败不阻断后续写入
  return run;
}

/**
 * 内置清单落盘。
 * 以前只在「列表为空」时灌一次，结果老用户升级后永远停在安装时的快照
 * （Edge 装了旧版就比 Firefox 新装少几条）。现在改为**补齐缺失项**：
 *  - 已存在的 host 一律跳过（保留用户改名 / 停用 / 测速结果）
 *  - 用户手动删过的内置镜像记在 removedBuiltin 墓碑里，不再复活
 */
async function seedMirrors() {
  // 走同一条队列：首次安装时用户可能已经打开设置页触发 refreshPermissions，
  // 直接 setMirrors 会与它互相覆盖。
  return mutateMirrors(async list => {
    let data;
    try {
      const r = await fetch(ext.runtime.getURL('data/builtin-mirrors.json'));
      data = await r.json();
    } catch {
      return undefined;   // 读不到内置清单就什么都不做，绝不清空
    }
    const builtin = (data.mirrors || [])
      .map(m => ({ raw: m, base: MFL.normalizeBase(m.base) }))
      .filter(x => !!x.base);
    if (!builtin.length) return undefined;

    const o = await ext.storage.local.get(K.removedBuiltin);
    const removed = o[K.removedBuiltin] || {};
    const builtinHosts = new Set(builtin.map(x => MFL.hostOf(x.base)));

    // 清掉已经不在内置清单里的墓碑（清单更新后旧 host 不再需要记）
    let tombChanged = false;
    Object.keys(removed).forEach(h => {
      if (!builtinHosts.has(h)) { delete removed[h]; tombChanged = true; }
    });

    const have = new Set(list.map(m => MFL.hostOf(m.base)));
    const adds = [];
    builtin.forEach(({ raw: m, base }) => {
      const h = MFL.hostOf(base);
      if (!h || have.has(h) || removed[h]) return;
      have.add(h);
      adds.push({
        id: MFL.uniqueMirrorId(list.concat(adds), base),
        name: m.name || h,
        base,
        enabled: true,
        source: 'builtin',
        note: m.note || '',
        seedKbps: m.seedKbps || 0,
        healthy: true,
        permitted: false,
        stats: { kbps: 0, ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        rawStats: { ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        score: 0,
      });
    });

    if (tombChanged) await ext.storage.local.set({ [K.removedBuiltin]: removed });
    dbg('seed', '内置清单补齐', { builtin: builtin.length, existing: list.length, added: adds.length });
    return adds.length ? list.concat(adds) : undefined;
  });
}

/* -------------------------------- 生效条件 -------------------------------- */

function nowMinutes() {
  const d = new Date();
  return d.getHours() * 60 + d.getMinutes();
}

async function isActiveNow(settings) {
  if (!settings.enabled) return false;
  return MFL.isWithinWindow(settings.activeWindow, nowMinutes());
}

/* --------------------------------- 规则 ---------------------------------- */

// DNR 的更新是"先全删再全加"，两个调用交错会让规则短暂丢失或 id 冲突，
// 所以所有重建排队执行。
let applyChain = Promise.resolve();

function applyRules(force) {
  applyChain = applyChain.then(() => doApplyRules(force), () => doApplyRules(force));
  return applyChain;
}

async function doApplyRules(force) {
  const settings = await getSettings();
  const active = await isActiveNow(settings);
  const mirrors = await getMirrors();
  // Chrome 只对「扩展有 host 权限的请求 URL」应用 redirect，raw 是可选权限，得先确认拿到
  const rawAllowed = !!(active && settings.raw && settings.raw.enabled &&
    await hasPermission('https://raw.githubusercontent.com'));
  const want = active ? MFL.buildRules(mirrors, settings, { rawAllowed }) : [];
  const fp = MFL.fingerprintRules(want, active);

  try {
    // SW 每次唤醒都会跑到这里。规则没变就别再「全删全加」一次 DNR（还会写 storage）。
    const cache = await ext.storage.local.get([K.ruleFingerprint, 'ruleInfo']);
    let unchanged = !force && cache[K.ruleFingerprint] === fp;
    if (unchanged) {
      // 指纹只证明「我们要的规则没变」，不能证明「浏览器里还留着这些规则」：
      // 浏览器更新、外部清空、上一次写入部分失败之后指纹仍匹配，会永远不重建。
      // 用一次轻量查询兜底（~1ms，比全删全加重建便宜一个数量级）。
      const cur = await ext.declarativeNetRequest.getDynamicRules();
      if (cur.length !== want.length) unchanged = false;
    }
    if (!unchanged) {
      const existing = await ext.declarativeNetRequest.getDynamicRules();
      await ext.declarativeNetRequest.updateDynamicRules({
        removeRuleIds: existing.map(r => r.id), addRules: want,
      });
      await ext.storage.local.set({ [K.ruleFingerprint]: fp });
    }

    const best = MFL.chooseMirrors(mirrors, settings);
    const brief = m => (m ? { name: m.name, base: m.base, score: m.score, host: MFL.hostOf(m.base) } : null);
    const useArchive = !!(settings.codeload && settings.codeload.enabled);
    const primary = active ? brief(best.primary) : null;
    const archive = active && useArchive ? brief(best.archive) : null;
    const rawShards = (active && rawAllowed && settings.raw && settings.raw.enabled)
      ? MFL.pickRawMirrors(mirrors, MFL.RAW_REGEXES.length)
        .map((m, i) => ({ i, name: m.name, host: MFL.hostOf(m.base) }))
      : [];

    setBadge(active ? (want.length ? 'ON' : '!') : '', active ? (want.length ? '#1a7f37' : '#b54708') : '#6b7280');
    dbg('rules', '规则重建完成', {
      count: want.length, active, split: !!best.split, unchanged,
      best: primary && primary.base, archive: archive && archive.base,
    });
    const nextInfo = {
      count: want.length,
      active,
      best: want.length ? primary : null,
      archive: want.length ? archive : null,
      raw: want.length ? rawShards : [],
      split: !!best.split,
      error: '',
      unchanged: !!unchanged,
    };
    // 规则状态没变就不写 storage：SW 每次唤醒都会走到这里，避免无意义写入与页面抖动
    const prevInfo = cache.ruleInfo;
    const sameInfo = !!(prevInfo && prevInfo.error === '' &&
      prevInfo.count === nextInfo.count &&
      prevInfo.active === nextInfo.active &&
      prevInfo.unchanged === nextInfo.unchanged &&
      !!prevInfo.split === nextInfo.split &&
      JSON.stringify(prevInfo.best || null) === JSON.stringify(nextInfo.best) &&
      JSON.stringify(prevInfo.archive || null) === JSON.stringify(nextInfo.archive) &&
      JSON.stringify(prevInfo.raw || []) === JSON.stringify(nextInfo.raw));
    if (!sameInfo) {
      await ext.storage.local.set({ ruleInfo: Object.assign({ updatedAt: Date.now() }, nextInfo) });
    }
    return { count: want.length, active, best: primary, archive, unchanged };
  } catch (e) {
    // 以前 updateDynamicRules 一抛错，徽章与 ruleInfo 都不更新，界面还停在「生效中」，
    // 实际规则是 0 条。现在明确写 error，设置页会显示红字。
    const err = String(e && e.message ? e.message : e);
    setBadge('!', '#cf222e');
    dbg('rules', '规则重建失败', err);
    await ext.storage.local.set({
      ruleInfo: {
        count: 0, active, best: null, archive: null, raw: [], split: false,
        error: err, unchanged: false, updatedAt: Date.now(),
      },
    });
    return { ok: false, error: err, count: 0, active };
  }
}

let lastBadge = '';
function setBadge(text, color) {
  const key = (text || '') + '|' + (color || '');
  if (key === lastBadge) return;
  lastBadge = key;
  try {
    ext.action.setBadgeText({ text: text || '' });
    if (color) ext.action.setBadgeBackgroundColor({ color });
  } catch { /* ignore */ }
}

/* --------------------------------- 探测 ---------------------------------- */

async function hasPermission(base) {
  const pattern = MFL.originPattern(base);
  if (!pattern) return false;
  try {
    return await ext.permissions.contains({ origins: [pattern] });
  } catch {
    return false;
  }
}

async function probeOne(mirror) {
  const base = String(mirror.base || '').replace(/\/+$/, '');
  const url = base + '/' + MFL.TEST_ASSET;
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), PROBE_TIMEOUT_MS);
  const t0 = performance.now();
  let ttfb = 0;
  let bytes = 0;
  let status = 0;
  let html = false;
  let sniffed = false;
  try {
    const res = await fetch(url, {
      headers: { Range: 'bytes=0-' + (PROBE_BYTES - 1) },
      signal: ctrl.signal,
      cache: 'no-store',
      redirect: 'follow',
      credentials: 'omit',
    });
    status = res.status;
    // 200 的 HTML 错误页/限流页不是文件；只判「有字节」会让它因传得快而排到第一
    html = /text\/html/i.test(res.headers.get('content-type') || '');
    if (res.body) {
      const reader = res.body.getReader();
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        if (!ttfb) ttfb = performance.now() - t0;
        // content-type 不可靠：有些镜像把 HTML 错误页标成 text/plain。首块以 '<' 开头也算错误页
        if (!sniffed && value && value.byteLength) {
          sniffed = true;
          try {
            const head = new TextDecoder().decode(value.subarray(0, 64)).trimStart();
            if (head.startsWith('<')) html = true;
          } catch { /* 解码失败就当二进制 */ }
        }
        bytes += value.byteLength;
        if (bytes >= PROBE_BYTES) { try { await reader.cancel(); } catch {} break; }
      }
    }
    const total = performance.now() - t0;
    const transfer = Math.max(total - ttfb, 1);
    const kbps = bytes / 1024 / (transfer / 1000);
    return { status, bytes, ttfb: ttfb || total, kbps, html };
  } catch (e) {
    const timeout = e && e.name === 'AbortError';
    // 超时但已经读到足够字节：链路是通的，只是没读满。算「部分成功」，
    // 速度数据偏低会让它自然降权，不该直接判死。
    if (timeout && bytes >= MFL.PROBE_MIN_BYTES) {
      const total = performance.now() - t0;
      const kbps = bytes / 1024 / Math.max(total - ttfb, 1) * 1000;
      return { status, bytes, ttfb: ttfb || total, kbps, html, partial: true, reason: 'timeout-partial' };
    }
    return { error: true, reason: timeout ? 'timeout' : 'fetch-failed', status, bytes, html };
  } finally {
    clearTimeout(timer);
  }
}

async function runProbe(list, concurrency) {
  const queue = list.slice();
  const out = [];
  const workers = new Array(Math.min(concurrency || 3, queue.length || 1)).fill(0).map(async () => {
    for (;;) {
      const m = queue.shift();
      if (!m) return;
      const permitted = await hasPermission(m.base);
      if (!permitted) {
        out.push({ mirror: m, permitted: false });
        continue;
      }
      const r = await probeOne(m);
      // 只有 release 探通了才有资格当 raw 分片，省掉一轮无谓请求
      const raw = MFL.evaluateProbe(r).ok ? await probeRawOne(m) : null;
      out.push({ mirror: m, permitted: true, result: r, raw });
    }
  });
  await Promise.all(workers);
  return out;
}

/** raw 小文件探测：只看能不能拿到内容与首字节时间 */
async function probeRawOne(mirror) {
  const base = String(mirror.base || '').replace(/\/+$/, '');
  const url = base + '/' + MFL.RAW_PROBE_URL;
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), PROBE_RAW_TIMEOUT_MS);
  const t0 = performance.now();
  try {
    const res = await fetch(url, { signal: ctrl.signal, cache: 'no-store', redirect: 'follow', credentials: 'omit' });
    if (res.status !== 200) {
      try { if (res.body && typeof res.body.cancel === 'function') await res.body.cancel(); } catch { /* ignore */ }
      return { error: true, reason: 'http-' + res.status };
    }
    // 同样按 64 KB 封顶读取：正常探测文件约 2 KB，恶意/异常镜像不能靠大响应拖垮 SW
    let bytes = 0;
    if (res.body && typeof res.body.getReader === 'function') {
      const reader = res.body.getReader();
      try {
        for (;;) {
          const { done, value } = await reader.read();
          if (done) break;
          if (!value) continue;
          bytes += value.byteLength;
          if (bytes >= RAW_PROBE_BYTES) { try { await reader.cancel(); } catch { /* ignore */ } break; }
        }
      } finally {
        try { reader.releaseLock(); } catch { /* ignore */ }
      }
    } else {
      const buf = await res.arrayBuffer();
      bytes = Math.min(buf.byteLength, RAW_PROBE_BYTES);
    }
    if (bytes < 200) return { error: true, reason: 'empty' };   // 挡住 HTML 错误页
    return { ttfb: Math.round(performance.now() - t0), bytes };
  } catch (e) {
    return { error: true, reason: (e && e.name === 'AbortError') ? 'timeout' : 'fetch-failed' };
  } finally {
    clearTimeout(timer);
  }
}

/** 把一次 raw 探测结果并入 rawStats（null 表示没测，保留旧值） */
function nextRawStats(prev, raw) {
  const p = prev || { ttfb: 0, failures: 0, lastProbe: 0, lastError: '' };
  if (!raw) return p;
  if (raw.error) {
    return { ttfb: 0, failures: (p.failures || 0) + 1, lastProbe: Date.now(), lastError: raw.reason || 'error' };
  }
  return { ttfb: raw.ttfb || 0, failures: 0, lastProbe: Date.now(), lastError: '' };
}

async function probeAll(reason, onlyIds, onlyBases) {
  const settings = await getSettings();
  const mirrors = await getMirrors();
  // 只测刚授权的一批；id 会撞车（a-b.com 与 a.b.com），优先按 base 精确匹配
  const wantIds = (onlyIds && onlyIds.length) ? new Set(onlyIds) : null;
  const wantBases = (onlyBases && onlyBases.length)
    ? new Set(onlyBases.map(b => MFL.normalizeBase(b))) : null;
  const picked = m => {
    if (wantBases) return wantBases.has(MFL.normalizeBase(m.base));
    if (wantIds) return wantIds.has(m.id);
    return true;
  };
  let targets = mirrors.filter(m => m.enabled && picked(m));

  if (!want && reason !== 'manual') {
    // probeCacheHours 以前只是个没人读的死设置：按时/按需探测跳过缓存期内已测过且健康的，
    // 再按「最久没测」轮转，每轮最多 PROBE_ROTATE_MAX 个 → 流量从 4.3 MB 降到 ~0.4 MB。
    const cacheHours = Math.max(0, Math.min(24, Number(settings.probeCacheHours) || 0));
    const cacheMs = cacheHours * 3600 * 1000;
    if (cacheMs) {
      targets = targets.filter(m => !(m.stats && m.stats.lastProbe &&
        Date.now() - m.stats.lastProbe < cacheMs && m.healthy));
    }
    targets = MFL.pickProbeTargets(targets, PROBE_ROTATE_MAX, Date.now());
  }
  if (!targets.length) return { probed: 0, skipped: 'fresh-or-cached' };

  const results = await runProbe(targets, PROBE_CONCURRENCY);
  // 以规范化 base 为键（id 会因 a-b.com / a.b.com 撞车，不能用来合并探测结果）
  const map = new Map(results.map(r => [MFL.mirrorKey(r.mirror), r]));
  const probedAt = Date.now();

  // 用「执行时」的最新列表合并，且只覆盖探测相关字段：
  // 用户在这几十秒里停用/删除/改名的镜像不会被旧快照写回来，也不会被重新加回来。
  await mutateMirrors(latest => latest.map(m => {
    const r = map.get(MFL.mirrorKey(m));
    if (!r) return m;
    if (!r.permitted) {
      return Object.assign({}, m, { permitted: false, stats: Object.assign({}, m.stats, { lastError: '未授权，无法测速' }) });
    }
    const verdict = MFL.evaluateProbe(r.result);
    const fail = verdict.ok ? 0 : ((m.stats && m.stats.failures) || 0) + 1;
    return Object.assign({}, m, {
      healthy: fail < 3,
      rawStats: nextRawStats(m.rawStats, r.raw),
      stats: {
        // 单次抖动不要把速度清零：失败时保留上次测得的值，只累加 failures。
        // 否则一次超时就会让「300 KB/s 的可用镜像」变成 0 分排到最后，排名剧烈跳动。
        kbps: verdict.ok ? Math.round(r.result.kbps) : ((m.stats && m.stats.kbps) || 0),
        ttfb: verdict.ok ? Math.round(r.result.ttfb) : ((m.stats && m.stats.ttfb) || 0),
        failures: fail,
        lastProbe: probedAt,
        lastError: verdict.ok ? '' : verdict.reason,
      },
    });
  }));

  const rules = await applyRules();
  if (reason !== 'silent') {
    await ext.storage.local.set({ lastProbe: probedAt });
  }
  return { probed: results.length, rules };
}

/** 只重测 raw 分片（2 KB 小文件，比整轮 release 探测便宜两个数量级） */
async function probeRawAll(reason) {
  const mirrors = await getMirrors();
  const candidates = MFL.pickRawMirrors(mirrors, 12);   // 已过滤 enabled && healthy
  const allowed = (await Promise.all(candidates.map(async m => (await hasPermission(m.base)) ? m : null)))
    .filter(Boolean);
  // raw 探测也是 2 KB 小文件，限制同样的并发，别一次打 12 个
  const results = [];
  for (let i = 0; i < allowed.length; i += PROBE_CONCURRENCY) {
    const batch = allowed.slice(i, i + PROBE_CONCURRENCY);
    results.push(...await Promise.all(batch.map(async m => ({ base: MFL.mirrorKey(m), raw: await probeRawOne(m) }))));
  }
  const map = new Map(results.map(r => [r.base, r.raw]));
  await mutateMirrors(latest => latest.map(m => {
    const k = MFL.mirrorKey(m);
    return map.has(k) ? Object.assign({}, m, { rawStats: nextRawStats(m.rawStats, map.get(k)) }) : m;
  }));
  const rules = await applyRules();
  dbg('raw', 'raw 分片重测完成', { reason, probed: results.length, rules: rules && rules.count });
  return { probed: results.length, rules };
}

/* --------------------------------- 远程清单 -------------------------------- */

/** 从远程 JSON 里取镜像数组；形状不认识就返回 null（绝不悄悄折成空数组） */
function pickIncoming(data) {
  if (!data || typeof data !== 'object' || Array.isArray(data)) return null;
  return Array.isArray(data.mirrors) ? data.mirrors : null;
}

/** 读取 JSON 响应体，硬上限 maxBytes；超限 / 非 JSON 抛带 code 的错误 */
async function readJsonLimited(res, maxBytes) {
  const fail = code => { const e = new Error(code); e.code = code; return e; };
  const declared = Number(res.headers.get('content-length') || 0);
  if (declared && declared > maxBytes) {
    try { if (res.body && typeof res.body.cancel === 'function') await res.body.cancel(); } catch { /* ignore */ }
    throw fail('too-large');
  }
  let buf;
  if (res.body && typeof res.body.getReader === 'function') {
    const reader = res.body.getReader();
    const chunks = [];
    let total = 0;
    try {
      for (;;) {
        const { done, value } = await reader.read();
        if (done) break;
        if (!value) continue;
        total += value.byteLength;
        if (total > maxBytes) {
          try { await reader.cancel(); } catch { /* ignore */ }
          throw fail('too-large');
        }
        chunks.push(value);
      }
    } finally {
      try { reader.releaseLock(); } catch { /* ignore */ }
    }
    const out = new Uint8Array(total);
    let off = 0;
    for (const c of chunks) { out.set(c, off); off += c.byteLength; }
    buf = out;
  } else {
    const ab = await res.arrayBuffer();
    if (ab.byteLength > maxBytes) throw fail('too-large');
    buf = new Uint8Array(ab);
  }
  let text;
  try { text = new TextDecoder().decode(buf); } catch { throw fail('bad-json'); }
  try { return JSON.parse(text); } catch { throw fail('bad-json'); }
}

async function fetchRemoteList() {
  const settings = await getSettings();
  const cfg = settings.remoteList || {};
  if (!cfg.enabled) { dbg('list', '远程清单未启用，直接返回'); return { ok: false, reason: 'not-enabled' }; }

  // 地址留空就用默认（仓库里的 mirrors.json），不用手填；只接受 https 且不含用户名密码
  const rawUrl = String(cfg.url || MFL.DEFAULT_SETTINGS.remoteList.url).trim();
  const parsedUrl = MFL.parseRemoteListUrl(rawUrl);
  if (!parsedUrl) {
    dbg('list', '清单地址不合法（仅允许 https，且不能带凭据）', { url: rawUrl.slice(0, 120) });
    return { ok: false, reason: 'bad-url' };
  }
  // 记「尝试时间」：失败也要记，否则每次 SW 唤醒都会重新串行重试所有候选源
  await ext.storage.local.set({ [K.listAttempt]: Date.now() });
  dbg('list', '开始获取远程清单（直连优先 + 签名校验）', { url: parsedUrl, enabled: true });

  const mirrors = await getMirrors();
  const candidates = [{ via: '直连', url: parsedUrl }];
  const hostMatch = /^https:\/\/([^/]+)/i.exec(parsedUrl);
  const listHost = hostMatch ? hostMatch[1].toLowerCase() : '';
  // 只有默认 raw.githubusercontent.com 地址才适合拼「镜像前缀」与 github.com 页面直链兜底；
  // 自定义其它 https 地址只直连，避免把任意 URL 拼到镜像后面。
  if (listHost === 'raw.githubusercontent.com') {
    mirrors.filter(m => m.enabled && m.permitted)
      .sort((a, b) => (b.score || 0) - (a.score || 0))
      .slice(0, LIST_MAX_MIRROR_CANDIDATES)
      .forEach(m => candidates.push({ via: m.name, url: String(m.base).replace(/\/+$/, '') + '/' + parsedUrl }));
    const rawPrefix = 'https://raw.githubusercontent.com/';
    if (parsedUrl.indexOf(rawPrefix) === 0) {
      const seg = parsedUrl.slice(rawPrefix.length).split('/');
      if (seg.length >= 3) {
        const pageUrl = 'https://github.com/' + seg[0] + '/' + seg[1] + '/raw/' + seg.slice(2).join('/');
        candidates.push({ via: 'GitHub 页面直链', url: pageUrl });
      }
    }
  }

  const tried = [];
  const skipText = {
    'bad-shape': '清单格式无法识别',
    empty: '清单为空',
    'too-many': '条目超过上限 ' + MFL.MAX_REMOTE_LIST_ITEMS,
  };
  const started = Date.now();
  dbg('list', '候选来源（直连优先）', candidates.map(c => c.via));
  for (const c of candidates) {
    const left = LIST_FETCH_BUDGET_MS - (Date.now() - started);
    if (left < 500) { tried.push({ via: c.via, err: '总超时跳过' }); break; }
    try {
      const res = await fetch(c.url, {
        cache: 'no-store', credentials: 'omit', redirect: 'follow',
        signal: AbortSignal.timeout(Math.min(LIST_FETCH_TIMEOUT_MS, left)),
      });
      if (!res.ok) {
        if (res.body && typeof res.body.cancel === 'function') { try { await res.body.cancel(); } catch { /* ignore */ } }
        tried.push({ via: c.via, err: 'HTTP ' + res.status });
        dbg('list', '清单来源失败', { via: c.via, err: 'HTTP ' + res.status, url: c.url });
        continue;
      }
      let data;
      try { data = await readJsonLimited(res, LIST_MAX_BYTES); }
      catch (e) {
        const why = (e && (e.name === 'TimeoutError' || e.name === 'AbortError')) ? '超时'
          : (e && e.code === 'too-large') ? ('响应超过 ' + Math.round(LIST_MAX_BYTES / 1024) + ' KB')
            : (e && e.code === 'bad-json') ? '返回的不是 JSON' : '读取响应失败';
        tried.push({ via: c.via, err: why });
        dbg('list', '清单来源失败', { via: c.via, err: why, url: c.url });
        continue;
      }
      const vr = await MFL.verifyListSignature(data);
      if (!vr.ok) {
        const why = '签名校验失败（' + vr.reason + '）';
        tried.push({ via: c.via, err: why });
        dbg('list', '清单签名校验失败', { via: c.via, reason: vr.reason, url: c.url });
        continue;
      }
      const r = await applyRemoteList(data);
      if (r.skipped) {
        const why = skipText[r.skipped] || ('无法应用（' + r.skipped + '）');
        tried.push({ via: c.via, err: why });
        dbg('list', '清单被拒绝', { via: c.via, skipped: r.skipped, url: c.url });
        continue;
      }
      await ext.storage.local.set({
        [K.listFetched]: { at: Date.now(), via: c.via, added: r.added, removed: r.removed, ok: true, signed: true, kid: data.sig.kid },
      });
      await applyRules();
      dbg('list', '清单获取成功（已验签）', { via: c.via, added: r.added, removed: r.removed, kid: data.sig.kid });
      return { ok: true, via: c.via, added: r.added, removed: r.removed, signed: true };
    } catch (e) {
      const why = (e && (e.name === 'TimeoutError' || e.name === 'AbortError')) ? '超时' : '连接失败';
      tried.push({ via: c.via, err: why });
      dbg('list', '清单来源失败', { via: c.via, err: why, detail: String(e && e.message ? e.message : e).slice(0, 120), url: c.url });
    }
  }
  await ext.storage.local.set({ [K.listFetched]: { at: Date.now(), via: '', added: 0, ok: false, tried } });
  dbg('list', '清单全部失败', tried);
  return { ok: false, reason: 'all-failed', tried };
}

/** 到期才刷新远程清单：距上次成功获取超过 24h 才真的去拉；失败后至少等 30min 再重试 */
async function maybeRefreshList(force) {
  const settings = await getSettings();
  const cfg = settings.remoteList || {};
  const url = String(cfg.url || MFL.DEFAULT_SETTINGS.remoteList.url).trim();
  if (!cfg.enabled || !url) return { ok: false, skipped: 'disabled' };

  const o = await ext.storage.local.get([K.listFetched, K.listAttempt]);
  const lf = o[K.listFetched];
  const last = (lf && lf.ok ? lf.at : 0) || 0;   // 只认「成功」的时间：失败不压制重试
  if (!force && Date.now() - last < LIST_REFRESH_MS) {
    dbg('list', '周期巡检：清单仍是新的，跳过', { 距今小时: Math.round((Date.now() - last) / 3600000) });
    return { ok: false, skipped: 'fresh' };
  }
  // 失败退避：bootstrap 在每次 SW 唤醒都会跑一遍，没有这个间隔就会一直串行重试所有候选源
  const lastTry = o[K.listAttempt] || 0;
  if (!force && lastTry && Date.now() - lastTry < LIST_RETRY_MS) {
    dbg('list', '周期巡检：距上次尝试不足 30min，退避中');
    return { ok: false, skipped: 'backoff' };
  }

  return runListFetch();
}

/** 同一时刻只允许一次清单拉取（bootstrap / 定时器 / 手动点击可能撞在一起） */
let listInFlight = null;
function runListFetch() {
  if (listInFlight) return listInFlight;
  listInFlight = fetchRemoteList().finally(() => { listInFlight = null; });
  return listInFlight;
}

/** 应用远程清单：增 + 删（24h 迟滞，避免偶发抖动误删） */
async function applyRemoteList(data) {
  const incoming = pickIncoming(data);
  // 形状不认识 → 明确报错，让上层换下一个候选源；不能折成空数组（那会触发 24h 删除）
  if (!incoming) return { added: 0, removed: 0, skipped: 'bad-shape' };
  // 空清单 / 超限清单一律当失败：不记录成功、不推进 24h 闸门、不做缺失判定
  if (!incoming.length) return { added: 0, removed: 0, skipped: 'empty' };
  if (incoming.length > MFL.MAX_REMOTE_LIST_ITEMS) return { added: 0, removed: 0, skipped: 'too-many' };
  const settings = await getSettings();
  const rl = settings.remoteList || {};
  let res;
  // 与探测/用户操作排队，避免拿旧快照整表写回
  await mutateMirrors(async cur => {
    const o = await ext.storage.local.get(K.listMissing);
    res = MFL.syncMirrors(cur, incoming, {
      allowDelete: rl.allowDelete !== false,
      deleteAfterMs: LIST_DELETE_MS,
      maxTotal: MFL.MAX_MIRRORS_TOTAL,
    }, Date.now(), o[K.listMissing] || {});
    return (res.added || res.removed) ? res.list : undefined;
  });
  // 新加的镜像可能已被「所有网站」这类授权覆盖，立刻按浏览器真实状态校正一次
  if (res.added) await refreshPermissions();
  await ext.storage.local.set({ [K.listMissing]: res.missing });
  return { added: res.added, removed: res.removed };
}

/* ------------------------------- 权限同步 ------------------------------- */

async function refreshPermissions() {
  let changed = false;
  await mutateMirrors(async list => {
    const perms = await Promise.all(list.map(m => hasPermission(m.base)));
    let diff = false;
    list.forEach((m, i) => {
      if (m.permitted !== perms[i]) { m.permitted = perms[i]; diff = true; }
    });
    changed = diff;
    return diff ? list : undefined;
  });
  return changed;
}

/* ------------------------------ 校验任务文件 ------------------------------ */

const TASK_MAX_AGE_MS = 24 * 3600 * 1000;
const normName = s => String(s == null ? '' : s).trim().toLowerCase();

/** 记录用户点击过的下载地址，供核对与展示 */
async function recordIntent(url, name) {
  const o = await ext.storage.local.get(K.intents);
  const now = Date.now();
  const want = normName(name || MFL.fileNameFromUrl(url));
  const list = (o[K.intents] || [])
    .filter(it => it && it.url && now - (it.ts || 0) < TASK_MAX_AGE_MS)
    .filter(it => normName(it.name || MFL.fileNameFromUrl(it.url)) !== want);
  list.push({ url, name: name || MFL.fileNameFromUrl(url), ts: now });
  list.sort((a, b) => (b.ts || 0) - (a.ts || 0));
  const next = list.slice(0, INTENTS_MAX);
  await ext.storage.local.set({ [K.intents]: next });
  return next;
}

let directStatusCache = { at: 0, status: null };
let pollBusy = false;

async function directHost() {
  const o = await ext.storage.local.get('directHost');
  return o.directHost || DIRECT_HOST;
}

async function clientSecret() {
  const o = await ext.storage.local.get('clientSecret');
  return String(o.clientSecret || '');
}

async function directHeaders() {
  return {
    'Content-Type': 'application/json',
    'X-MFL-Client': await clientSecret(),
  };
}

// 自动配对：向本机服务 POST /pair 领取 client_secret（服务只接受扩展 Origin），
// 这样 exe 装好后扩展会自动连上，用户不必手动复制粘贴密钥。
let pairBusy = null;
let pairAttemptAt = 0;
function pairWithService(force) {
  if (pairBusy) return pairBusy;
  pairBusy = (async () => {
    try {
      const now = Date.now();
      if (!force) {
        // 已有密钥就不再每次 SW 唤醒都去 /pair；密码失效时 getDirectStatus 401 会走 force 重配
        if ((await clientSecret()).trim()) return false;
        if (now - pairAttemptAt < 60000) return false;
        const o = await ext.storage.local.get(K.pairAttempt);
        if (o[K.pairAttempt] && now - o[K.pairAttempt] < 60000) return false;
        pairAttemptAt = now;
        await ext.storage.local.set({ [K.pairAttempt]: now });
      } else {
        pairAttemptAt = now;
      }
      const base = await directHost();
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 2500);
      let r;
      try {
        r = await fetch(base + '/pair', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: '{}',
          signal: ctrl.signal,
          cache: 'no-store',
          credentials: 'omit',
        });
      } finally {
        clearTimeout(timer);
      }
      if (!r.ok) return false;
      const j = await r.json();
      const secret = String((j && j.secret) || '').trim();
      if (!j || !j.ok || secret.length < 16) return false;
      if (secret !== (await clientSecret())) {
        await ext.storage.local.set({ clientSecret: secret });
      }
      directStatusCache = { at: 0, status: null };
      return true;
    } catch {
      return false;
    } finally {
      pairBusy = null;
    }
  })();
  return pairBusy;
}

async function fetchStatusOnce() {
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 2000);
  try {
    return await fetch((await directHost()) + '/status', {
      signal: ctrl.signal, cache: 'no-store', credentials: 'omit', headers: await directHeaders(),
    });
  } finally {
    clearTimeout(timer);
  }
}

async function getDirectStatus(force) {
  const now = Date.now();
  if (!force && now - directStatusCache.at < 10000 && directStatusCache.status) return directStatusCache.status;
  try {
    if (!(await clientSecret())) await pairWithService(false);
    let r = await fetchStatusOnce();
    if (r.status === 401 && await pairWithService(true)) {
      r = await fetchStatusOnce();
    }
    if (r.status === 401) {
      const authErr = { ready: false, needsSecret: true, authError: true };
      directStatusCache = { at: now, status: authErr };
      return authErr;
    }
    if (!r.ok) throw new Error('HTTP ' + r.status);
    const j = await r.json();
    directStatusCache = { at: now, status: j };
    return j;
  } catch (e) {
    directStatusCache = { at: now, status: null };
    return null;
  }
}

function normalizeReleaseVersion(tag) {
  const t = String(tag == null ? '' : tag).trim().replace(/^[vV]/, '');
  return /^\d+(\.\d+)*$/.test(t) ? t : '';
}

function clampUpdateNotes(text) {
  const s = String(text == null ? '' : text).trim();
  return s.length > UPDATE_MAX_NOTES ? s.slice(0, UPDATE_MAX_NOTES) + '…' : s;
}

function makeUpdateReport(opts) {
  const o = opts || {};
  const current = String(o.current || '');
  const release = o.release || null;
  const latest = release && release.version ? release.version : null;
  return {
    ok: !!o.ok,
    via: o.via || 'none',
    current,
    latest,
    hasUpdate: !!(latest && current && MFL.versionLt(current, latest)),
    checkedAt: o.checkedAt || Date.now(),
    cached: false,
    releasesUrl: UPDATE_PAGE_URL,
    release,
    error: o.error || null,
  };
}

function parseGithubReleaseJson(v) {
  if (!v || typeof v !== 'object') return null;
  const tag = String(v.tag_name || '').trim();
  const version = normalizeReleaseVersion(tag);
  if (!version) return null;
  let serviceAsset = null;
  const assets = Array.isArray(v.assets) ? v.assets : [];
  for (const a of assets) {
    const n = String((a && a.name) || '');
    const u = String((a && a.browser_download_url) || '');
    if (/^mirror-fastlane-service-.*\.exe$/i.test(n) && u) {
      serviceAsset = { name: n, url: u, size: Number(a.size) || 0 };
      break;
    }
  }
  return {
    tag,
    version,
    name: String(v.name || tag),
    url: String(v.html_url || (UPDATE_PAGE_URL + '/tag/' + encodeURIComponent(tag))),
    publishedAt: String(v.published_at || ''),
    notes: clampUpdateNotes(v.body),
    serviceAsset,
  };
}

// 直连 GitHub：已授权 api.github.com 就查 API（带发布说明），否则走 releases/latest 跳转页取 tag
async function githubUpdateDirect() {
  const version = ext.runtime.getManifest().version;
  const now = Date.now();
  try {
    let permitted = false;
    try { permitted = await ext.permissions.contains({ origins: ['https://api.github.com/*'] }); } catch { }
    let apiBlocked = false;
    if (permitted) {
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 8000);
      let r;
      try {
        r = await fetch(UPDATE_API_URL, {
          headers: { Accept: 'application/vnd.github+json' },
          signal: ctrl.signal, cache: 'no-store', credentials: 'omit',
        });
      } finally { clearTimeout(timer); }
      if (r.ok) {
        let j = null;
        try { j = await r.json(); } catch { j = null; }
        const rel = parseGithubReleaseJson(j);
        if (rel) return makeUpdateReport({ ok: true, current: version, release: rel, via: 'github', checkedAt: now });
        return makeUpdateReport({ ok: false, current: version, via: 'github', error: 'GitHub 返回的发布信息无法解析', checkedAt: now });
      }
      if (r.status !== 403 && r.status !== 429) {
        return makeUpdateReport({ ok: false, current: version, via: 'github', error: 'GitHub API 返回 HTTP ' + r.status, checkedAt: now });
      }
      apiBlocked = true;
    }
    // 页面跳转方式：不需要 api.github.com 权限；拿不到发布说明与附件列表，但能精确判断版本
    const ctrl2 = new AbortController();
    const timer2 = setTimeout(() => ctrl2.abort(), 8000);
    let r2;
    try {
      r2 = await fetch(UPDATE_PAGE_URL + '/latest', {
        redirect: 'follow', signal: ctrl2.signal, cache: 'no-store', credentials: 'omit',
      });
    } finally { clearTimeout(timer2); }
    const finalUrl = String(r2.url || '');
    try { if (r2.body && typeof r2.body.cancel === 'function') await r2.body.cancel(); } catch { }
    const m = finalUrl.match(/\/releases\/tag\/([^/?#]+)/);
    let tag = '';
    try { tag = m ? decodeURIComponent(m[1]) : ''; } catch { tag = m ? m[1] : ''; }
    const version2 = normalizeReleaseVersion(tag);
    if (version2) {
      const rel = {
        tag, version: version2, name: '', url: finalUrl, publishedAt: '',
        notes: '', serviceAsset: null,
      };
      const rep = makeUpdateReport({ ok: true, current: version, release: rel, via: 'github-page', checkedAt: now });
      if (apiBlocked) rep.error = 'GitHub API 匿名限额已用尽，已按发布页版本号判断';
      return rep;
    }
    return makeUpdateReport({
      ok: false, current: version, via: 'github-page', checkedAt: now,
      error: apiBlocked ? 'GitHub API 匿名限额已用尽，且无法从发布页解析最新版本' : '无法从 GitHub Releases 页面解析最新版本',
    });
  } catch (e) {
    return makeUpdateReport({
      ok: false, current: version, via: 'github', checkedAt: now,
      error: '网络不可用：' + String(e && e.message ? e.message : e),
    });
  }
}

async function serviceUpdate(force) {
  try {
    if (!(await clientSecret())) await pairWithService(false);
    const url = (await directHost()) + '/update' + (force ? '?force=1' : '');
    const doFetch = async () => {
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 12000);
      try {
        return await fetch(url, {
          headers: await directHeaders(),
          signal: ctrl.signal, cache: 'no-store', credentials: 'omit',
        });
      } finally { clearTimeout(timer); }
    };
    let r = await doFetch();
    if (r.status === 401 && await pairWithService(true)) r = await doFetch();
    if (!r.ok) return null;
    let j = null;
    try { j = await r.json(); } catch { j = null; }
    if (!j || typeof j !== 'object') return null;
    return Object.assign({}, j, {
      via: 'service',
      checkedAt: j.checkedAt || Date.now(),
      releasesUrl: j.releasesUrl || UPDATE_PAGE_URL,
    });
  } catch { return null; }
}

// 检查更新：force=false 时 6 小时内复用上次结果；返回同时包含扩展与本机服务的版本判断
async function checkUpdate(force) {
  const now = Date.now();
  if (!force) {
    try {
      const o = await ext.storage.local.get(K.updateInfo);
      const prev = o && o[K.updateInfo];
      // 成功的报告缓存 6 小时；失败的报告只缓存 5 分钟，网络恢复后能较快自愈
      const ttl = prev && prev.ok ? UPDATE_CACHE_MS : 5 * 60 * 1000;
      if (prev && prev.checkedAt && now - prev.checkedAt >= 0 && now - prev.checkedAt < ttl) {
        return Object.assign({}, prev, { cached: true });
      }
    } catch { }
  }
  let rep = await serviceUpdate(force);
  if (!rep || !rep.ok) {
    const svc = rep;
    const g = await githubUpdateDirect();
    if (g && g.ok) {
      if (svc && svc.current) g.serviceVersion = svc.current;
      rep = g;
    } else if (!rep) {
      rep = g;
    }
  }
  const extVersion = ext.runtime.getManifest().version;
  if (!rep) {
    rep = makeUpdateReport({ ok: false, current: extVersion, via: 'none', error: '无法获取更新信息', checkedAt: now });
  }
  rep.cached = false;
  rep.checkedAt = rep.checkedAt || now;
  rep.extVersion = extVersion;
  rep.extHasUpdate = !!(rep.latest && MFL.versionLt(extVersion, rep.latest));
  if (!rep.serviceVersion) rep.serviceVersion = rep.via === 'service' ? (rep.current || '') : '';
  try { await ext.storage.local.set({ [K.updateInfo]: rep }); } catch { }
  return rep;
}

async function getHashStatus() {
  const o = await ext.storage.local.get([
    K.intents, 'lastTask', K.outboxReady, K.outboxRows, K.verifyStatus,
  ]);
  const rows = Array.isArray(o[K.outboxRows]) ? o[K.outboxRows] : [];
  return {
    intents: (o[K.intents] || []).length,
    lastTask: o.lastTask || null,
    outboxReady: !!o[K.outboxReady],
    verifyStatus: o[K.verifyStatus] || null,
    recent: rows.slice(0, 5),
  };
}

/* ---------------------- 本机结果回流（HTTP 19317） ----------------------
 * 扩展与本机 Mirror Fastlane 服务通过 127.0.0.1:19317 直连：
 *   - 点击下载时 POST /dispatch 创建 Gopeed 任务并传递期望哈希；
 *   - 后台定时 GET /result?since= 拉取新结论，回填 popup 并弹浏览器通知；
 *   不再写 task.json、不再需要 File System Access 授权或 outbox 轮询。
 */
function classifyNativeResult(r) {
  const state = String(r.state || '').toLowerCase();
  const trust = String(r.trust || '').toLowerCase();
  const actual = String(r.actual || '');
  const name = r.name || '';
  if (trust === 'skipped') {
    return { label: '已交给 Gopeed', tone: 'ok', title: '下载完成', body: name + '\n通用下载已完成（无官方哈希，未校验）' };
  }
  if (trust === 'error') {
    return { label: '未能校验', tone: 'warn', title: '未能完成校验', body: name + '\n下载已完成，但未找到或无法读取文件；可重试或手动比对' };
  }
  if (state === 'fail' && !actual) {
    return { label: '下载失败', tone: 'fail', title: '下载失败', body: name + '\n本次下载未完成，未做哈希校验' };
  }
  if (state === 'fail') {
    return { label: '哈希不符', tone: 'fail', title: '校验失败', body: name + '\n哈希不一致，文件可能损坏或被篡改\n建议重新下载' };
  }
  if (state === 'conflict') {
    return { label: '哈希来源冲突', tone: 'fail', title: '哈希来源被改动', body: name + '\n期望哈希与 GitHub API 不一致' };
  }
  if (trust === 'pass-unverified') {
    return { label: '未复核', tone: 'warn', title: '校验通过（未复核）', body: name + '\n仅凭扩展传入的期望哈希通过' };
  }
  if (trust === 'none') {
    return { label: '仅本地值', tone: 'muted', title: '已计算哈希', body: name + '\n未取得官方哈希，仅报告本地值' };
  }
  return { label: '校验通过', tone: 'ok', title: '校验通过', body: name + '\nSHA-256 与官方值一致' };
}

async function pollResults(force) {
  if (pollBusy) return { ok: false, busy: true };
  pollBusy = true;
  try {
    const st = await getDirectStatus(force);
    // 服务短暂不可用（重启/超时）不清除轮询闹钟：保住闹钟，服务恢复后下一分钟自动继续
    if (!st || st.ready !== true) return { ok: false, reason: 'not-ready' };
    const o = await ext.storage.local.get(K.resultSince);
    const since = Number(o[K.resultSince]) || 0;
    const ctrl = new AbortController();
    const timer = setTimeout(() => ctrl.abort(), 8000);
    let r;
    let list;
    try {
      r = await fetch((await directHost()) + '/result?since=' + since, {
        cache: 'no-store', credentials: 'omit', headers: await directHeaders(), signal: ctrl.signal,
      });
      if (!r.ok) throw new Error('HTTP ' + r.status);
      list = await r.json();
    } finally {
      clearTimeout(timer);
    }
    if (!Array.isArray(list) || !list.length) {
      if (!o[K.resultSince]) await ext.storage.local.set({ [K.outboxReady]: true, [K.resultSince]: Date.now() });
      return { ok: true, entries: 0, fresh: 0 };
    }
    const fresh = list.filter(x => Number(x.ts) > since);
    const patch = {
      [K.outboxReady]: true,
      [K.resultSince]: Math.max(since, ...list.map(x => Number(x.ts) || 0)),
    };
    const rows = fresh.map(x => ({
      path: x.name || '', name: x.name || '', hash: x.actual || '',
      status: x.state === 'ok' ? 'ok' : 'fail', trust: x.trust || '',
      ts: Number(x.ts) || Date.now(),
    }));
    if (rows.length) {
      const prev = await ext.storage.local.get(K.outboxRows);
      patch[K.outboxRows] = rows.concat(Array.isArray(prev[K.outboxRows]) ? prev[K.outboxRows] : []).slice(0, 50);
      const c = classifyNativeResult(fresh[0]);
      patch[K.verifyStatus] = Object.assign({}, rows[0], { label: c.label, tone: c.tone });
    }
    await ext.storage.local.set(patch);

    // 首次连接只建立基线，不把历史结果逐条弹成通知
    if (since && fresh.length) {
      let canNotify = false;
      try { canNotify = await ext.permissions.contains({ permissions: ['notifications'] }); } catch { }
      if (canNotify && ext.notifications && ext.notifications.create) {
        for (const e of fresh.slice(0, 3)) {
          const c = classifyNativeResult(e);
          if (!c.title) continue;
          const id = 'mfl-verify-' + e.ts + '-' + Math.random().toString(36).slice(2, 8);
          try {
            ext.notifications.create(id, {
              type: 'basic',
              iconUrl: ext.runtime.getURL('icons/icon48.png'),
              title: '镜像快车道 · ' + c.title,
              message: c.body,
            });
          } catch (err) { dbg('result', '系统通知失败', String(err && err.message ? err.message : err)); }
        }
      }
      dbg('result', '发现新校验结果', { count: fresh.length, latest: fresh[0] && fresh[0].name });
    }
    return { ok: true, entries: list.length, fresh: fresh.length };
  } catch (e) {
    dbg('result', '拉取结果异常', String(e && e.message ? e.message : e));
    return { ok: false, error: String(e && e.message ? e.message : e) };
  } finally {
    pollBusy = false;
  }
}

async function syncAlarmResult(want) {
  const cur = await ext.alarms.get(ALARM_RESULT);
  if (!want) { if (cur) await ext.alarms.clear(ALARM_RESULT); return; }
  if (!cur || cur.periodInMinutes !== 1) await ext.alarms.create(ALARM_RESULT, { periodInMinutes: 1 });
}

/** 是否需要周期性拉取本机校验结果：由本地配置决定，不依赖此刻服务是否在线 */
async function resultPollingWanted(settings) {
  const s = settings || await getSettings();
  const hashOn = !!(s.hash && s.hash.enabled && s.hash.auto);
  const genericOn = !!(s.takeover && s.takeover.mode === 'all-https') || !!(s.sniff && s.sniff.enabled);
  if (!hashOn && !genericOn) return false;
  return !!(await clientSecret()).trim();
}

async function hasApiPermission() {
  try { return await ext.permissions.contains({ origins: ['https://api.github.com/*'] }); }
  catch { return false; }
}

/** 点击下载时调用：取期望哈希 → POST /dispatch 由本机服务在 Gopeed 创建任务 */
async function createVerifyTask(rawUrl, name) {
  // 下载器/镜像页传来的可能是 https://<mirror>/https://github.com/... ，
  // 先还原成官方直链，否则取期望哈希和回源锚点都会失败。
  const url = MFL.normalizeGitHubUrl(String(rawUrl || ''));
  const settings = await getSettings();
  DBG.log('intent', '创建任务', { url, restored: url !== rawUrl, name, hash: settings.hash });

  // 后台兜底门控：内容脚本已按实时状态判断过，这里防止旧标签页或直接调用绕过开关
  const active = await isActiveNow(settings);
  const hashAuto = !!(settings.hash && settings.hash.enabled && settings.hash.auto);
  if (!active || !hashAuto) {
    DBG.log('intent', '开关未开启，跳过直连', { active, hashAuto });
    return { ok: false, fallback: true, reason: 'disabled' };
  }

  const st = await getDirectStatus();
  if (!st || st.ready !== true) {
    DBG.log('intent', '本机服务未就绪', st);
    return { ok: false, fallback: true, reason: 'local-service-not-ready' };
  }

  const finalName = name || MFL.fileNameFromUrl(url);
  if (!finalName) { DBG.log('intent', '跳过：拿不到文件名'); return { ok: false, reason: 'no-name' }; }

  await recordIntent(url, finalName);

  let expected = null;
  let source = '';
  let meta = { repo: '', tag: '', assetId: 0, size: 0, sourceKind: '' };
  const permitted = await hasApiPermission();
  DBG.log('intent', 'api.github.com 权限', { permitted });
  if (permitted) {
    try {
      const r = await GHH.resolveExpected(url, String(settings.token || '').trim(), MFL);
      expected = r.hash;
      source = r.source || '';
      // 这三个锚点让本地脚本能绕过本文件、直接回源 api.github.com 复核哈希来源
      meta = {
        sourceKind: r.sourceKind || '',
        repo: r.repo || '',
        tag: r.tag || '',
        assetId: r.assetId || 0,
        size: r.size || 0,
      };
      DBG.log('intent', '取到期望哈希', {
        hasHash: !!expected, sourceKind: meta.sourceKind, repo: meta.repo, tag: meta.tag,
        assetId: meta.assetId, size: meta.size, source,
      });
    } catch (e) {
      source = '未取得：' + String(e && e.message ? e.message : e).slice(0, 60);
      DBG.log('intent', '取哈希失败', source);
    }
  } else {
    source = '未授权 api.github.com';
    DBG.log('intent', '没有 api.github.com 权限，任务里不会有期望值');
  }

  // 用与 DNR 规则相同的首选镜像构造 Gopeed 下载 URL；
  // 源码包链接在开启拆分时 DNR 走 picked.archive，直连任务也必须走同一镜像
  const mirrors = await getMirrors();
  const picked = MFL.chooseMirrors(mirrors, settings);
  const isArchive = /^https:\/\/(codeload\.github\.com\/|github\.com\/[^/]+\/[^/]+\/archive\/)/.test(url);
  const chosen = isArchive ? (picked && picked.archive) : (picked && picked.primary);
  const base = chosen && MFL.normalizeBase(chosen.base);
  const finalUrl = base ? base + '/' + url : url;
  const payload = {
    finalUrl, name: finalName, expected: expected || '', source,
    repo: meta.repo, tag: meta.tag, assetId: meta.assetId, size: meta.size, ts: Date.now(),
  };
  const ctrl = new AbortController();
  // 本机服务冷启动 Gopeed 最多等 8 秒，再调 resolve + tasks 各最多 6 秒；前端留足余量，
  // 避免与后端上限相等而误判失败，导致恢复原生下载后 Gopeed 任务也建成（双份下载）
  const timer = setTimeout(() => ctrl.abort(), 25000);
  try {
    const r = await fetch((await directHost()) + '/dispatch', {
      method: 'POST',
      headers: await directHeaders(),
      body: JSON.stringify(payload),
      signal: ctrl.signal, cache: 'no-store', credentials: 'omit',
    });
    clearTimeout(timer);
    const j = await r.json().catch(() => ({}));
    if (!r.ok || !j.taskId) throw new Error(j.error || ('HTTP ' + r.status));
    await ext.storage.local.set({ lastTask: { name: finalName, at: Date.now(), ok: true, taskId: j.taskId } });
    await syncAlarmResult(true);
    DBG.log('intent', 'dispatch 成功', { taskId: j.taskId, name: finalName, finalUrl });
    return { ok: true, dispatched: true, taskId: j.taskId, name: finalName };
  } catch (e) {
    clearTimeout(timer);
    const why = String(e && e.message ? e.message : e);
    DBG.log('intent', 'dispatch 失败', why);
    return { ok: false, fallback: true, reason: why };
  }
}

/* --------------------------------- 定时器 -------------------------------- */

async function syncAlarms() {
  // 时钟/闹钟/密钥并行读取：SW 每次唤醒都会走这里，少几次串行存储往返
  const [settings, curProbe, tick, curList, curResult, secretObj] = await Promise.all([
    getSettings(),
    ext.alarms.get(ALARM_PROBE),
    ext.alarms.get(ALARM_TICK),
    ext.alarms.get(ALARM_LIST),
    ext.alarms.get(ALARM_RESULT),
    ext.storage.local.get('clientSecret'),
  ]);
  const wantProbe = (settings.probeMode === 'interval' && settings.enabled)
    ? Math.max(15, Math.min(1440, settings.probeIntervalMin || 60))
    : 0;
  const wantTick = !!(settings.enabled && settings.activeWindow && settings.activeWindow.enabled);
  const wantList = !!(settings.remoteList && settings.remoteList.enabled);
  const wantResult = !!(settings.hash && settings.hash.enabled && settings.hash.auto) &&
    !!String(secretObj.clientSecret || '').trim();
  const ops = [];

  // 只在"缺失或周期变了"时重建：Service Worker 每次唤醒都会走一遍 bootstrap，
  // 无条件 create 会把定时器一直往后推，间隔探测可能永远等不到。
  if (!wantProbe) {
    if (curProbe) ops.push(ext.alarms.clear(ALARM_PROBE));
  } else if (!curProbe || curProbe.periodInMinutes !== wantProbe) {
    ops.push(ext.alarms.create(ALARM_PROBE, { periodInMinutes: wantProbe }));
  }

  // 5 分钟 tick 只用于「生效时段边界校正」。默认配置（时段关闭）下它是纯空转：
  // 每天 288 次唤醒 SW 只为跑一遍规则重建。没开时段就别创建。
  if (!wantTick) {
    if (tick) ops.push(ext.alarms.clear(ALARM_TICK));
  } else if (!tick) {
    ops.push(ext.alarms.create(ALARM_TICK, { periodInMinutes: 5 }));
  }

  // 远程清单：开启就排期（地址留空会回落到默认地址），每 12 小时探一次；真正的刷新由 24h 闸门决定
  if (!wantList) {
    if (curList) ops.push(ext.alarms.clear(ALARM_LIST));
  } else if (!curList || curList.periodInMinutes !== 720) {
    ops.push(ext.alarms.create(ALARM_LIST, { periodInMinutes: 720 }));
  }

  // 本机结果轮询按本地配置排期，不按此刻服务状态开关：
  // 服务重启或短暂超时后，闹钟仍在，下一分钟自动恢复拉取
  if (!wantResult) {
    if (curResult) ops.push(ext.alarms.clear(ALARM_RESULT));
  } else if (!curResult || curResult.periodInMinutes !== 1) {
    ops.push(ext.alarms.create(ALARM_RESULT, { periodInMinutes: 1 }));
  }
  await Promise.all(ops);
}

ext.alarms.onAlarm.addListener(async alarm => {
  if (alarm.name === ALARM_PROBE) {
    const s = await getSettings();
    if (!(await isActiveNow(s))) return;
    await probeAll('interval');
  } else if (alarm.name === ALARM_TICK) {
    // 生效时段边界：每 5 分钟校正一次规则状态
    await applyRules();
  } else if (alarm.name === ALARM_LIST) {
    maybeRefreshList(false).catch(() => {});
  } else if (alarm.name === ALARM_RESULT) {
    await pollResults();
  }
});

/* --------------------------------- 消息路由 ------------------------------- */

async function getState() {
  const settings = await getSettings();
  const mirrors = await getMirrors();
  const o = await ext.storage.local.get([
    K.lastProbe, K.listFetched, 'ruleInfo',
    K.rawSample, K.rawReprobeAt, K.rawUnknown, K.dlFailures,
  ]);
  return {
    settings,
    mirrors,
    lastProbe: o[K.lastProbe] || 0,
    listFetched: o[K.listFetched] || null,
    ruleInfo: o.ruleInfo || { count: 0, active: false, best: null, error: '' },
    rawStats: {
      samples: o[K.rawSample] || [],
      lastReprobeAt: o[K.rawReprobeAt] || 0,
      // 兼容旧格式（纯数字）与新的窗口计数；超过 30 分钟视为 0
      unknown: (() => {
        const u = o[K.rawUnknown];
        if (typeof u === 'number') return u;
        return (u && Date.now() - (u.at || 0) < RAW_SAMPLE_WINDOW_MS) ? (u.n || 0) : 0;
      })(),
    },
    dlFailures: o[K.dlFailures] || {},
    inWindow: await isActiveNow(settings),
  };
}

const handlers = {
  'get-state': () => getState(),

  'save-settings': async msg => {
    const prev = await getSettings();
    const patchRl = msg.patch && msg.patch.remoteList;
    if (patchRl && patchRl.url !== undefined) {
      const u = String(patchRl.url || '').trim();
      if (u && !MFL.parseRemoteListUrl(u)) {
        return { ok: false, error: '清单地址必须是 https://（且不含用户名密码）' };
      }
    }
    const next = await setSettings(msg.patch || {});
    // 启用远程清单时，「允许删除镜像」默认打开（显式 false 才关）
    if (next.remoteList && next.remoteList.enabled && next.remoteList.allowDelete === undefined) {
      next.remoteList.allowDelete = true;
      await setSettings({ remoteList: next.remoteList });
    }
    // 换清单地址 / 关掉远程清单：把「缺失计时」和上次获取记录一起清掉，
    // 否则新清单的第一轮会被上一份清单留下的缺失记录连累，提前被判「已连续缺失」
    const prevUrl = String((prev.remoteList && prev.remoteList.url) || '');
    const nextUrl = String((next.remoteList && next.remoteList.url) || '');
    const turnedOff = !(next.remoteList && next.remoteList.enabled);
    if (prevUrl !== nextUrl || turnedOff) {
      await ext.storage.local.remove([K.listMissing, K.listFetched, K.listAttempt]);
      dbg('list', '清单配置变化，已重置缺失计时与获取记录', { prevUrl, nextUrl, turnedOff });
    }
    cachedSettings = next;
    await syncTakeover(next).catch(() => {});
    await syncAlarms();
    await applyRules();
    // 只在用户真的改了远程清单配置时顺带拉一次。以前只要改 token / 任意开关
    // 都会触发网络请求，容易出现莫名其妙的「获取失败」。
    if (msg.patch && msg.patch.remoteList && next.remoteList && next.remoteList.enabled) {
      dbg('list', '远程清单配置变更，顺带拉一次');
      maybeRefreshList(false).catch(() => {});
    }
    return { settings: next };
  },

  'add-mirror': async msg => {
    const base = MFL.normalizeBase(msg.base);
    if (!base) return { ok: false, reason: 'invalid-url' };
    let duplicate = false;
    await mutateMirrors(async cur => {
      if (cur.some(m => MFL.hostOf(m.base) === MFL.hostOf(base))) { duplicate = true; return undefined; }
      return cur.concat([{
        id: MFL.uniqueMirrorId(cur, base),
        name: msg.name || MFL.hostOf(base),
        base,
        enabled: true,
        source: 'user',
        note: '',
        healthy: true,
        permitted: await hasPermission(base),   // 以浏览器真实状态为准，不写死
        stats: { kbps: 0, ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        rawStats: { ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        score: 0,
      }]);
    });
    if (duplicate) return { ok: false, reason: 'duplicate' };
    // 用户重新添加了之前删掉的内置镜像 → 清掉墓碑，避免下次补齐逻辑再跳过它
    const h = MFL.hostOf(base);
    const t = await ext.storage.local.get(K.removedBuiltin);
    if (t[K.removedBuiltin] && t[K.removedBuiltin][h]) {
      const tombs = Object.assign({}, t[K.removedBuiltin]);
      delete tombs[h];
      await ext.storage.local.set({ [K.removedBuiltin]: tombs });
    }
    await applyRules();
    return { ok: true, state: await getState() };
  },

  'remove-mirror': async msg => {
    let removedHost = '';
    let removedSource = '';
    await mutateMirrors(list => {
      // 优先按 base 精确匹配（id 由 host 派生，a-b.com 与 a.b.com 会撞车）；否则按 id 只删第一条
      let idx = msg.base ? list.findIndex(m => MFL.normalizeBase(m.base) === MFL.normalizeBase(msg.base)) : -1;
      if (idx < 0) idx = list.findIndex(m => m.id === msg.id);
      if (idx < 0) return undefined;
      removedHost = MFL.hostOf(list[idx].base);
      removedSource = list[idx].source || '';
      return list.filter((_, i) => i !== idx);
    });
    // 顺手清掉这个 host 的缺失计时，避免 storage 里留无主记录
    if (removedHost) {
      const o = await ext.storage.local.get(K.listMissing);
      const miss = o[K.listMissing] || {};
      if (miss[removedHost]) { delete miss[removedHost]; await ext.storage.local.set({ [K.listMissing]: miss }); }
      // 内置镜像被手动删掉 → 记墓碑，升级/启动补齐时不要复活它
      if (removedSource === 'builtin') {
        const t = await ext.storage.local.get(K.removedBuiltin);
        const tombs = t[K.removedBuiltin] || {};
        tombs[removedHost] = Date.now();
        await ext.storage.local.set({ [K.removedBuiltin]: tombs });
      }
    }
    await applyRules();
    return { ok: true, state: await getState() };
  },

  'toggle-mirror': async msg => {
    await mutateMirrors(list => {
      // id 由 host 派生，a-b.com 与 a.b.com 会撞车；优先按 base 精确匹配
      let idx = msg.base ? list.findIndex(m => MFL.normalizeBase(m.base) === MFL.normalizeBase(msg.base)) : -1;
      if (idx < 0) idx = list.findIndex(m => m.id === msg.id);
      if (idx < 0) return undefined;
      return list.map((m, i) => i === idx ? Object.assign({}, m, { enabled: !!msg.enabled }) : m);
    });
    await applyRules();
    return { ok: true, state: await getState() };
  },

  // 'update-mirror' 已删除：1.4.7 之后没有调用方，而它正是「把 permitted 写死成 true」那条 bug 的入口。

  'probe-all': async () => probeAll('manual'),
  'probe-these': async msg => probeAll('manual', msg.ids || [], msg.bases || []),
  'probe-one': async msg => {
    const list = await getMirrors();
    // 同上：按 base 精确定位，避免撞 id 时测错行
    let idx = msg.base ? list.findIndex(x => MFL.normalizeBase(x.base) === MFL.normalizeBase(msg.base)) : -1;
    if (idx < 0) idx = list.findIndex(x => x.id === msg.id);
    const m = idx < 0 ? null : list[idx];
    if (!m) return { ok: false };
    const permitted = await hasPermission(m.base);
    if (!permitted) return { ok: false, reason: 'no-permission' };
    const r = await probeOne(m);
    const verdict = MFL.evaluateProbe(r);
    const raw = verdict.ok ? await probeRawOne(m) : null;
    const at = Date.now();
    const targetBase = MFL.mirrorKey(m);
    await mutateMirrors(latest => latest.map(x => {
      if (MFL.mirrorKey(x) !== targetBase) return x;
      const fail = verdict.ok ? 0 : ((x.stats && x.stats.failures) || 0) + 1;
      return Object.assign({}, x, {
        healthy: fail < 3,
        rawStats: nextRawStats(x.rawStats, raw),
        stats: {
          kbps: verdict.ok ? Math.round(r.kbps) : ((x.stats && x.stats.kbps) || 0),
          ttfb: verdict.ok ? Math.round(r.ttfb) : ((x.stats && x.stats.ttfb) || 0),
          failures: fail,
          lastProbe: at,
          lastError: verdict.ok ? '' : verdict.reason,
        },
      });
    }));
    await applyRules();
    return { ok: verdict.ok, verdict, state: await getState() };
  },

  'apply': async () => ({ ok: true, rules: await applyRules(true) }),
  'refresh-permissions': async () => {
    const changed = await refreshPermissions();
    if (changed) await applyRules();
    return { ok: true, changed, state: await getState() };
  },
  'fetch-list': async () => runListFetch(),
  'sync-alarms': async () => { await syncAlarms(); return { ok: true }; },

  // raw 失败率统计：手动重测 / 清空样本 / 一键换镜像 / 导出诊断快照
  'raw-reprobe': async () => {
    await ext.storage.local.set({ [K.rawReprobeAt]: Date.now(), [K.rawSample]: [] });
    return Object.assign({ ok: true }, await probeRawAll('manual'));
  },
  'raw-sample-reset': async () => {
    await ext.storage.local.remove([K.rawSample, K.rawPending, K.rawUnknown]);
    return { ok: true, state: await getState() };
  },
  'switch-mirror': async () => switchMirror(),
  'diagnostic': async () => ({ ok: true, data: await buildDiagnostic() }),
  'self-check': async () => ({ ok: true, check: await buildSelfCheck() }),

  'badge-info': async () => {
    const settings = await getSettings();
    const active = await isActiveNow(settings);
    const mirrors = await getMirrors();
    const best = mirrors.filter(m => m.enabled && m.healthy)
      .sort((a, b) => (b.score || 0) - (a.score || 0))[0] || null;
    return {
      active,
      markLinks: settings.markLinks,
      clickToast: settings.clickToast,
      codeload: !!(settings.codeload && settings.codeload.enabled),
      hashAuto: !!(settings.hash && settings.hash.enabled && settings.hash.auto),
      // 拆开给内容脚本记日志：只给一个 hashAuto:false 说不清到底缺哪一项
      hash: {
        enabled: !!(settings.hash && settings.hash.enabled),
        auto: !!(settings.hash && settings.hash.auto),
        hasToken: !!String(settings.token || '').trim(),
      },
      best: best ? { name: best.name, host: MFL.hostOf(best.base) } : null,
      directReady: !!(await getDirectStatus() || {}).ready,
    };
  },

  /* --------------------------- 直连调度与校验 --------------------------- */

  // 页面点击下载时由内容脚本上报：记下意图并交给本机服务创建 Gopeed 任务与校验
  'intent': async msg => {
    if (!msg || !msg.url) return { ok: false };
    return createVerifyTask(msg.url, msg.name);
  },

  'hash-state': async () => Object.assign({ ok: true }, await getHashStatus()),

  'direct-status': async msg => Object.assign({ ok: true }, (await getDirectStatus(!!(msg && msg.force))) || { ready: false }),

  // 检查更新：先问本机服务（有缓存与完整发布说明），不可用时扩展直连 GitHub
  'check-update': async msg => await checkUpdate(!!(msg && msg.force)),

  // 设置页「自动获取密钥」按钮：强制立即配对一次
  'pair-service': async () => {
    const paired = await pairWithService(true);
    directStatusCache = { at: 0, status: null };
    const st = (await getDirectStatus(true)) || { ready: false };
    await syncAlarmResult(await resultPollingWanted());
    return Object.assign({ ok: paired, paired }, st);
  },

  'set-client-secret': async msg => {
    const s = String((msg && msg.secret) || '').trim();
    if (s && s.length < 16) return { ok: false, reason: 'too-short' };
    await ext.storage.local.set({ clientSecret: s });
    directStatusCache = { at: 0, status: null };
    const st = (await getDirectStatus(true)) || { ready: false };
    // 刚填好密钥可能就满足了轮询条件，顺手校正一次闹钟
    await syncAlarmResult(await resultPollingWanted());
    return Object.assign({ ok: true }, st);
  },

  'poll-outbox': async () => {
    const r = await pollResults(true);
    return Object.assign({}, r, { hashState: await getHashStatus() });
  },

  'hash-forget': async () => {
    await ext.storage.local.remove([
      K.intents, 'lastTask', 'hashSeen', 'hashResults', 'hashStatus',
      K.outboxRows, K.outboxReady, K.resultSince, K.verifyStatus,
    ]);
    return Object.assign({ ok: true }, await getHashStatus());
  },

  /* ------------------------- 通用下载接管 / 嗅探 ------------------------- */

  'sniff-candidate': async (msg, sender) => {
    const s = cachedSettings || await loadSettingsCached();
    if (!s || !(s.sniff && s.sniff.enabled)) return { ok: false, reason: 'sniff-disabled' };
    const tabId = (sender && sender.tab && sender.tab.id !== undefined) ? sender.tab.id : (msg && msg.tabId);
    if (tabId === undefined || tabId === null) return { ok: false };
    const r = await addSniffCandidate(Object.assign({}, msg || {}, { tabId: tabId }));
    return { ok: !!r, id: r && r.id };
  },

  'sniff-list': async msg => {
    await hydrateSniff();
    const settings = await getSettings();
    const tabId = Number(msg && msg.tabId);
    const enabled = !!(settings.sniff && settings.sniff.enabled);
    const candidates = Number.isFinite(tabId) && tabId >= 0 ? sniffStore.list(tabId) : [];
    return { ok: true, enabled: enabled, candidates: candidates };
  },

  'sniff-download': async msg => {
    await hydrateSniff();
    const id = String((msg && msg.id) || '');
    const cand = sniffStore.get(id);
    if (!cand) return { ok: false, reason: 'not-found' };
    const headers = headerCache.takeByUrl(cand.url) || {};
    if (!headers.referer && !headers.Referer && cand.pageUrl) headers.Referer = cand.pageUrl;
    const r = await dispatchGeneric({
      url: cand.url,
      name: cand.fileName || MFL.fileNameFromUrl(cand.url),
      size: cand.size > 0 ? cand.size : 0,
      referer: cand.pageUrl || '',
      headers: headers,
      source: 'sniffer',
    });
    return r;
  },

  'sniff-clear': async msg => {
    await hydrateSniff();
    const tabId = Number(msg && msg.tabId);
    if (Number.isFinite(tabId) && tabId >= 0) sniffStore.clearTab(tabId);
    else sniffStore.clearAll();
    scheduleSniffPersist();
    return { ok: true };
  },

  'maybe-probe': async () => {
    const settings = await getSettings();
    if (settings.probeMode !== 'ondemand') return { ok: false, skipped: 'mode' };
    if (!(await isActiveNow(settings))) return { ok: false, skipped: 'window' };
    const o = await ext.storage.local.get([K.lastOnDemand]);
    const last = o[K.lastOnDemand] || 0;
    if (Date.now() - last < PROBE_GAP_MS) return { ok: false, skipped: 'throttle' };
    await ext.storage.local.set({ [K.lastOnDemand]: Date.now() });
    probeAll('ondemand').catch(() => {});
    return { ok: true };
  },
};

// 轮询类消息每隔几秒就来一次，记进日志只会淹没真正的操作
const QUIET_MSG = new Set(['get-state', 'hash-state', 'badge-info', 'maybe-probe', 'sync-alarms', 'poll-outbox', 'direct-status', 'sniff-list', 'sniff-candidate']);

function briefResult(r) {
  if (!r || typeof r !== 'object') return { value: r };
  const out = {};
  for (const k of ['ok', 'reason', 'error', 'skipped', 'count', 'added', 'probed', 'via', 'active', 'id']) {
    if (r[k] !== undefined) out[k] = r[k];
  }
  if (r.rules && r.rules.count !== undefined) out.rules = r.rules.count;
  if (r.tried) out.tried = r.tried.length;
  return out;
}

ext.runtime.onMessage.addListener((msg, sender, sendResponse) => {
  const type = msg && msg.type;
  // 来源校验：内容脚本（github.com 页面）只允许调用白名单消息；其余（配置、密钥、清单、自检等）仅扩展页可用
  if (sender && sender.id && ext.runtime.id && sender.id !== ext.runtime.id) {
    sendResponse({ ok: false, error: 'forbidden sender' });
    return false;
  }
  const senderUrl = String((sender && sender.url) || '');
  const isExtPage = senderUrl.indexOf('chrome-extension://') === 0 || senderUrl.indexOf('moz-extension://') === 0;
  const fromContentScript = !!(sender && sender.tab) && !isExtPage;
  if (fromContentScript && !CONTENT_SCRIPT_TYPES.has(type)) {
    dbg('msg', '拒绝内容脚本调用 ' + type);
    sendResponse({ ok: false, error: 'forbidden sender' });
    return false;
  }
  const loud = !!type && !QUIET_MSG.has(type);
  if (loud) dbg('msg', '后台收到 ' + type, {
    from: sender && sender.tab ? 'tab:' + sender.tab.id : 'ext',
    url: msg.url ? String(msg.url).slice(0, 120) : undefined,
    patch: msg.patch || undefined,
  });
  const fn = handlers[type];
  if (!fn) return false;
  Promise.resolve(fn(msg, sender))
    .then(r => {
      if (loud) dbg('msg', '后台返回 ' + type, briefResult(r));
      sendResponse(r);
    })
    .catch(e => {
      const err = String(e && e.message ? e.message : e);
      if (loud) dbg('msg', '后台异常 ' + type, err);
      sendResponse({ ok: false, error: err });
    });
  return true;   // 异步响应
});

/* ---------------------- 真实请求反馈（正式包也生效） ----------------------
 * MV3 里 webRequest 的**观察**事件仍可用（需要 webRequest 权限），但有一条实测硬约束：
 *   - 只给 raw.githubusercontent.com 权限时，被 DNR 改写到镜像域名的请求只有 onBeforeRequest，
 *     完成/错误事件根本不派发；
 *   - 对镜像域名也有 host 权限后，onCompleted 会以镜像 URL 派发、statusCode 可读。
 * 所以开启 raw 时会一并申请当前分片域名。没拿到的分片会留下「已发起但没结果」的 pending，
 * 超时后记为 unknown（不计入失败率分母），避免「观察不到」被误判成「失败」而反复重测。
 */
let rawChain = Promise.resolve();
function queueRaw(fn) {
  rawChain = rawChain.then(fn, fn).catch(() => {});
  return rawChain;
}

const isRawStart = u => /^https:\/\/raw\.githubusercontent\.com\//.test(String(u || ''));
const hasRawTrace = u => String(u || '').includes('raw.githubusercontent.com');

function expirePending(pending, now) {
  const live = (pending || []).filter(p => p && now - (p.t || 0) < RAW_PENDING_TTL_MS);
  return { live, expired: (pending || []).length - live.length };
}

/** 「无法观测」也按滑动窗口计数：否则长期运行会累加成天文数字，界面失去意义 */
function bumpUnknown(prev, add, now) {
  if (!add) return null;
  const p = typeof prev === 'number' ? { n: prev, at: now } : (prev || { n: 0, at: now });
  const base = (now - (p.at || 0) < RAW_SAMPLE_WINDOW_MS) ? (p.n || 0) : 0;
  return { n: base + add, at: now };
}

/** 结算一条 raw 请求：成功/失败写进滑动窗口，然后看是否该立刻重测分片 */
async function settleRaw(requestId, verdict) {
  const now = Date.now();
  const o = await ext.storage.local.get([K.rawSample, K.rawPending, K.rawUnknown, K.rawReprobeAt]);
  const { live, expired } = expirePending(o[K.rawPending], now);
  let idx = live.findIndex(p => p.id === requestId);
  if (idx < 0) idx = 0;                       // 镜像 URL 的 requestId 可能与原始请求不同 → 结算最老的一条
  if (!live.length) return;
  const hit = live[idx];
  live.splice(idx, 1);
  const unknownNext = bumpUnknown(o[K.rawUnknown], expired, now);
  const patch = { [K.rawPending]: live };
  if (unknownNext) patch[K.rawUnknown] = unknownNext;

  // 404/410 是「文件真的不存在」，不是镜像故障：不计成功也不计失败，直接丢弃
  if (verdict === 'ignore') {
    await ext.storage.local.set(patch);
    dbg('raw', '忽略 404/410（文件不存在，不算镜像故障）', { host: hit && hit.host });
    return;
  }

  const samples = MFL.pushRawSample(o[K.rawSample] || [], verdict === 'ok', now,
    { windowMs: RAW_SAMPLE_WINDOW_MS, max: RAW_PENDING_MAX });
  patch[K.rawSample] = samples;
  await ext.storage.local.set(patch);
  await maybeReprobe(samples, o[K.rawReprobeAt] || 0, unknownNext ? unknownNext.n : 0);
}

async function noteRawStart(requestId, url) {
  const now = Date.now();
  const o = await ext.storage.local.get(K.rawPending);
  const { live, expired } = expirePending(o[K.rawPending], now);
  let host = '';
  try { host = new URL(String(url || '')).host; } catch { /* 忽略 */ }
  live.push({ id: requestId, t: now, host });
  const patch = { [K.rawPending]: live.slice(-RAW_PENDING_MAX) };
  if (expired) {
    const u = await ext.storage.local.get(K.rawUnknown);
    const next = bumpUnknown(u[K.rawUnknown], expired, now);
    if (next) patch[K.rawUnknown] = next;
  }
  await ext.storage.local.set(patch);
}

/** 失败率达到阈值 → 立刻重测 raw 分片、重排 top5；冷却 + 清空样本防风暴 */
async function maybeReprobe(samples, lastAt, unknown) {
  const settings = await getSettings();
  const cfg = settings.raw || {};
  if (!cfg.enabled) return;
  const v = MFL.shouldReprobe(samples, {
    threshold: cfg.failureThreshold,
    minSamples: cfg.minSamples,
    cooldownMin: cfg.cooldownMin,
    lastAt,
  }, Date.now());
  dbg('raw', '失败率判定', { total: v.total, failures: v.failures, rate: v.rate + '%', reason: v.reason, unknown });
  if (!v.trigger) return;
  await ext.storage.local.set({ [K.rawReprobeAt]: Date.now(), [K.rawSample]: [] });
  dbg('raw', '失败率超阈值，立刻重测 raw 分片');
  await probeRawAll('failure-rate');
}

/**
 * webRequest 是 optional permission：默认根本不存在这个 API，只有用户在设置页点过「同时加速 raw」
 * 并同意授权后才出现。所以不能把 ext.webRequest 缓存成模块级常量，必须在授权后动态重取。
 */
let rawWatchersOn = false;
function ensureRawWatchers() {
  const WR = ext.webRequest;
  if (rawWatchersOn || !WR || !WR.onBeforeRequest || !WR.onCompleted || !WR.onErrorOccurred) return false;
  WR.onBeforeRequest.addListener(d => {
    if (!isRawStart(d.url)) return;
    queueRaw(async () => {
      const s = await getSettings();
      if (s.raw && s.raw.enabled) await noteRawStart(d.requestId, d.url);
    });
  }, { urls: ['https://raw.githubusercontent.com/*'], types: ['main_frame'] });

  WR.onCompleted.addListener(d => {
    if (!hasRawTrace(d.url)) return;
    queueRaw(async () => {
      const s = await getSettings();
      if (s.raw && s.raw.enabled) {
        await settleRaw(d.requestId, MFL.classifyRawStatus(d.statusCode));
      }
    });
  }, { urls: ['<all_urls>'], types: ['main_frame'] });

  WR.onErrorOccurred.addListener(d => {
    if (!hasRawTrace(d.url)) return;
    const err = String(d.error || '');
    // 用户主动取消/导航跳走不算镜像故障
    if (/ABORTED|USER_CANCELED/i.test(err)) return;
    queueRaw(async () => {
      const s = await getSettings();
      if (s.raw && s.raw.enabled) await settleRaw(d.requestId, 'fail');
    });
  }, { urls: ['<all_urls>'], types: ['main_frame'] });
  rawWatchersOn = true;
  dbg('raw', '已注册 webRequest 观察（可选权限已授予）');
  return true;
}
ensureRawWatchers();
if (ext.permissions && ext.permissions.onAdded) {
  ext.permissions.onAdded.addListener(() => { ensureRawWatchers(); });
}

/** 真实下载失败 → 给对应镜像记一次故障、自动换到下一个健康镜像 */
async function noteDownloadFailure(id, err) {
  let item;
  try {
    const arr = await ext.downloads.search({ id });
    item = arr && arr[0];
  } catch { return; }
  if (!item) return;
  const url = String(item.finalUrl || item.url || '');
  if (!/^https:\/\//.test(url)) return;   // 任务文件是 data:/blob:，不算
  const mirrors = await getMirrors();
  const hit = mirrors.find(m => {
    const h = MFL.hostOf(m.base);
    return h && (url.indexOf('https://' + h + '/') === 0);
  });
  if (!hit) return;
  const host = MFL.hostOf(hit.base);
  const now = Date.now();
  const o = await ext.storage.local.get(K.dlFailures);
  const all = o[K.dlFailures] || {};
  if (all[host] && now - all[host].lastAt < DL_FAILURE_COOLDOWN_MS) return;
  all[host] = { count: (all[host] && all[host].count || 0) + 1, lastAt: now };
  // 只保留最近 20 个 host，别让 storage 无限长
  const keep = Object.entries(all).sort((a, b) => b[1].lastAt - a[1].lastAt).slice(0, 20);
  await ext.storage.local.set({ [K.dlFailures]: Object.fromEntries(keep) });
  await mutateMirrors(list => list.map(m => {
    if (MFL.hostOf(m.base) !== host) return m;
    const failures = ((m.stats && m.stats.failures) || 0) + 1;
    return Object.assign({}, m, {
      healthy: failures < 3,
      stats: Object.assign({}, m.stats, {
        failures,
        lastError: '下载中断' + (err ? '（' + String(err).slice(0, 32) + '）' : ''),
      }),
    });
  }));
  await applyRules();
  dbg('download', '真实下载失败，已降权并换镜像', { host, count: all[host].count });
}

/** 手动「换镜像重试」：把当前 primary 记一次故障，让 chooseMirrors 选下一个 */
async function switchMirror() {
  const settings = await getSettings();
  const mirrors = await getMirrors();
  const ranked = mirrors.filter(m => m.enabled && m.healthy);
  // 只剩一个健康镜像时不要「换」——把它降权只会让规则变成 0 条，下载全部走主站
  if (ranked.length < 2) return { ok: false, reason: 'no-alternative' };
  const best = MFL.chooseMirrors(mirrors, settings).primary;
  if (!best) return { ok: false, reason: 'no-mirror' };
  const bestBase = MFL.mirrorKey(best);
  await mutateMirrors(list => list.map(m => MFL.mirrorKey(m) === bestBase
    ? Object.assign({}, m, {
      healthy: false,
      stats: Object.assign({}, m.stats, { failures: (m.stats.failures || 0) + 1, lastError: '手动换镜像' }),
    })
    : m));
  const rules = await applyRules();
  return { ok: true, from: best.name, to: rules.best && rules.best.name, rules };
}

/** 生产包没有日志，用户主动导出一份脱敏快照用于自查 */
async function buildDiagnostic() {
  const st = await getState();
  const s = st.settings || {};
  return {
    at: new Date().toISOString(),
    version: ext.runtime.getManifest().version,
    debug: !!ext.runtime.getManifest().debug,
    ua: (typeof navigator !== 'undefined' && navigator.userAgent) || '',
    settings: Object.assign({}, s, { token: s.token ? '***' : '' }),
    ruleInfo: st.ruleInfo,
    inWindow: st.inWindow,
    lastProbe: st.lastProbe,
    rawStats: st.rawStats,
    dlFailures: st.dlFailures,
    mirrors: (st.mirrors || []).map(m => ({
      name: m.name, base: m.base, source: m.source, enabled: m.enabled,
      permitted: m.permitted, healthy: m.healthy, score: m.score,
      note: m.note || '', seedKbps: m.seedKbps || 0,
      stats: m.stats || {}, rawStats: m.rawStats || {},
    })),
  };
}

/** 一键自检：把「规则 / 权限 / 镜像 / storage / 清单 / 最近探测」摊成分级结论 */
async function buildSelfCheck() {
  const st = await getState();
  const s = st.settings || {};
  const items = [];
  const push = (level, text) => items.push({ level, text });

  const ri = st.ruleInfo || {};
  if (ri.error) push('fail', '规则重建失败：' + ri.error);
  else if (!ri.count) push('warn', '当前没有生效规则' + (ri.active ? '' : '（不在生效时段）'));
  else push('ok', '规则 ' + ri.count + ' 条' + (ri.active ? '，生效中' : '，不在生效时段'));

  const mirrors = st.mirrors || [];
  const enabled = mirrors.filter(m => m.enabled);
  const usable = enabled.filter(m => m.healthy && m.permitted);
  push(usable.length ? 'ok' : 'fail', '可用镜像 ' + usable.length + ' / ' + mirrors.length + '（启用 ' + enabled.length + '）');
  const noPerm = enabled.filter(m => !m.permitted).length;
  if (noPerm) push('warn', noPerm + ' 个启用中的镜像未授权：能跳转，但无法测速/排序');
  const sick = enabled.filter(m => !m.healthy).length;
  if (sick) push('warn', sick + ' 个启用中的镜像当前不可用（探测会排到最后，仍保留 1 个复活名额）');
  if (!enabled.length) push('fail', '所有镜像都被停用了，下载会走主站');

  if (s.raw && s.raw.enabled) {
    const rawOk = await hasPermission('https://raw.githubusercontent.com');
    push(rawOk ? 'ok' : 'fail', rawOk ? 'raw 加速已开启，raw 主机权限正常' : 'raw 加速已开启，但缺少 raw.githubusercontent.com 权限（规则不会生成）');
    if (typeof ext.webRequest === 'undefined') {
      push('warn', '此浏览器没有可用的 webRequest 观察权限：raw 失败率统计不可用，加速本身不受影响');
    }
  }

  if (s.hash && s.hash.enabled) {
    let apiOk = false;
    try { apiOk = await ext.permissions.contains({ origins: ['https://api.github.com/*'] }); } catch { /* ignore */ }
    push(apiOk ? 'ok' : 'warn', apiOk ? '哈希校验权限正常' : '哈希校验已开启，但缺少 api.github.com 权限，取不到期望哈希');
  }

  if (s.hash && s.hash.enabled && s.hash.auto) {
    const st = await getDirectStatus(true);
    if (!st) push('fail', '本机 Mirror Fastlane 服务未连接：下载将恢复浏览器原生方式');
    else if (st.authError) push('fail', '本机服务密钥不匹配：请在设置页重新填入 client_secret');
    else if (st.needsSecret) push('fail', '本机服务尚未配置 client_secret');
    else if (!st.ready) push('warn', '本机服务未就绪（检查 Gopeed API 令牌与 Webhook）');
    else push('ok', '本机 Mirror Fastlane 服务已就绪（直连调度可用）');
  }

  const bytes = await ext.storage.local.getBytesInUse(null).catch(() => 0);
  push(bytes > 1024 * 1024 ? 'warn' : 'ok', 'storage 占用 ' + Math.round(bytes / 1024) + ' KB');
  push(st.mirrors.length > MFL.MAX_MIRRORS_TOTAL ? 'warn' : 'ok',
    '镜像条数 ' + st.mirrors.length + '（上限 ' + MFL.MAX_MIRRORS_TOTAL + '）');

  if (st.lastProbe) {
    const days = (Date.now() - st.lastProbe) / 86400000;
    push(days > 7 ? 'warn' : 'ok', '上次测速 ' + MFL.relativeTime(st.lastProbe));
  } else {
    push('warn', '从未测速：跳转仍可用，但没有速度排序');
  }

  if (s.remoteList && s.remoteList.enabled) {
    const lf = st.listFetched;
    if (lf && lf.ok) push('ok', '远程清单 ' + MFL.relativeTime(lf.at) + '获取成功（经 ' + (lf.via || '直连') + '）');
    else push('warn', '远程清单已启用，但没有一次成功获取：开启任意镜像授权可提高成功率');
  }

  const order = { fail: 0, warn: 1, ok: 2 };
  const sorted = items.slice().sort((a, b) => order[a.level] - order[b.level]);
  const ver = ext.runtime.getManifest().version;
  const tag = ext.runtime.getManifest().debug ? 'debug 构建' : '正式包';
  const text = ['镜像快车道自检 ' + ver + '（' + tag + '）']
    .concat(sorted.map(i => '[' + i.level.toUpperCase() + '] ' + i.text))
    .join('\n');
  return { at: Date.now(), version: ver, items: sorted, text };
}

/* ---------------------------- 下载事件（诊断） ----------------------------
 * 直连模式下 GitHub 下载由本机服务创建 Gopeed 任务，浏览器不会生成对应下载项；
 * 这里的事件主要用于诊断恢复原生下载后的路径与中断原因。
 */
const DEBUG_ON = (typeof DBG !== 'undefined' && DBG.enabled);
if (DEBUG_ON && ext.downloads && ext.downloads.onCreated) {
  ext.downloads.onCreated.addListener(item => {
    // DNR 重定向后下载项里可能已经是镜像 URL，这里顺手验证还原是否成功
    const raw = String(item.url || '');
    const gh = MFL.normalizeGitHubUrl(raw);
    dbg('download', '浏览器发起下载', {
      id: item.id,
      url: raw.slice(0, 140),
      restored: gh !== raw,
      ghUrl: gh !== raw ? gh.slice(0, 140) : undefined,
      filename: item.filename || '',
      mime: item.mime || '',
    });
  });
}
if (DEBUG_ON && ext.downloads && ext.downloads.onChanged) {
  ext.downloads.onChanged.addListener(delta => {
    if (delta.filename) dbg('download', '下载落盘路径', { id: delta.id, filename: delta.filename.current });
    if (delta.state) dbg('download', '下载状态 ' + delta.state.current, { id: delta.id });
    if (delta.error) dbg('download', '下载失败 ' + delta.error.current, { id: delta.id });
  });
}

// 真实下载失败的健康信号：正式包也注册（以前只在 debug 构建里挂），
// 用户主动取消 / 浏览器关机 / 页面跳走不算镜像故障。
if (ext.downloads && ext.downloads.onChanged) {
  ext.downloads.onChanged.addListener(delta => {
    if (!delta || !delta.state || delta.state.current !== 'interrupted') return;
    const err = String((delta.error && delta.error.current) || '');
    // 只认网络/服务端错误：USER_*、CRASHED、FILE_*（磁盘满/无权限）都不是镜像的错，
    // 用黑名单排除会漏掉 FILE_NO_SPACE 这类，把磁盘问题误算成镜像故障。
    if (!/^(NETWORK_|SERVER_)/.test(err)) return;
    noteDownloadFailure(delta.id, err).catch(() => {});
  });
}

/* ====================== 通用下载接管与资源嗅探 ====================== */

// 设置内存快照 + 冷启动共享加载 Promise：SW 被回收后第一次事件可能早于 bootstrap 完成，
// 事件回调必须能 await 设置而不是看到 null 就放弃。
let cachedSettings = null;
let settingsLoading = null;
let settingsEpoch = 0;
function setCachedSettings(s) {
  cachedSettings = s || null;
  settingsEpoch++;
  settingsLoading = s ? Promise.resolve(s) : null;
}
function loadSettingsCached() {
  if (cachedSettings) return Promise.resolve(cachedSettings);
  if (!settingsLoading) {
    const ep = settingsEpoch;
    settingsLoading = getSettings().then(s => {
      settingsLoading = null;
      if (ep === settingsEpoch) cachedSettings = s;
      return s;
    }, e => {
      settingsLoading = null;
      throw e;
    });
  }
  return settingsLoading;
}
function withSettings(fn) {
  if (cachedSettings) {
    try { fn(cachedSettings); } catch { /* ignore */ }
    return;
  }
  loadSettingsCached().then(fn).catch(() => {});
}
const headerCache = MFLHeaderCache.createHeaderCache({ ttlMs: 60000, maxEntries: 160 });
const sniffStore = MFLSniffStore.createSniffStore({ maxPerTab: 50, ttlMs: 30 * 60 * 1000 });
const SNIFF_SESSION_KEY = 'mflSniffCandidates';
const CTX_MENU_SESSION_KEY = 'mflContextMenuState';
const SNIFF_BRIDGE_ID = 'mfl-sniff-bridge';
const ownDownloadIds = new Set();
const recentDispatches = new Map();
const sniffSeen = new Map();
let sniffPersistTimer = null;
let sniffHydrated = false;
let sniffHydratePromise = null;
let sniffScriptsState = 'unknown';
let contextMenuWanted = null;
let takeoverWatchersOn = false;
let firefoxBlockingHandler = null;
const IS_GECKO = (typeof navigator !== 'undefined' && /Firefox\//i.test(navigator.userAgent || ''));
const SNIFF_NET_TYPES = ['media', 'xmlhttprequest', 'object', 'other'];

function baseNameOf(p) {
  return String(p || '').split(/[\\/]/).pop() || '';
}

function claimDispatch(url, windowMs) {
  const key = MFLHeaderCache.keyOf(url);
  if (!key) return false;
  const now = Date.now();
  for (const pair of recentDispatches) if (now - pair[1] > 15000) recentDispatches.delete(pair[0]);
  const prev = recentDispatches.get(key);
  if (prev && now - prev < (windowMs || 8000)) return false;
  recentDispatches.set(key, now);
  return true;
}

function sniffSeenRecently(key) {
  const now = Date.now();
  const t = sniffSeen.get(key);
  if (t && now - t < 3000) return true;
  sniffSeen.set(key, now);
  if (sniffSeen.size > 300) {
    for (const pair of sniffSeen) if (now - pair[1] > 15000) sniffSeen.delete(pair[0]);
  }
  return false;
}

async function notifyUser(title, body) {
  try {
    if (!ext.notifications || !ext.notifications.create) return;
    const can = await ext.permissions.contains({ permissions: ['notifications'] });
    if (!can) return;
    const p = ext.notifications.create('mfl-' + Date.now() + '-' + Math.random().toString(36).slice(2, 7), {
      type: 'basic',
      iconUrl: ext.runtime.getURL('icons/icon48.png'),
      title: '镜像快车道 · ' + title,
      message: String(body || '').slice(0, 200),
    });
    if (p && typeof p.catch === 'function') p.catch(() => {});
  } catch { /* ignore */ }
}

/** 通用下载：POST /dispatch { kind: 'generic', ... }；失败返回 fallback 供调用方恢复浏览器下载 */
async function dispatchGeneric(opts) {
  const o = opts || {};
  const url = String(o.url || '').trim();
  if (!/^https:\/\//i.test(url)) return { ok: false, reason: 'bad-url' };
  let u;
  try { u = new URL(url); } catch { return { ok: false, reason: 'bad-url' }; }
  if (u.username || u.password) return { ok: false, reason: 'bad-url' };
  const st = await getDirectStatus();
  if (!st || st.ready !== true) return { ok: false, fallback: true, reason: 'local-service-not-ready' };
  const caps = Array.isArray(st.capabilities) ? st.capabilities : [];
  if (caps.indexOf('dispatch-generic') < 0) return { ok: false, fallback: true, reason: 'service-too-old' };

  const rawHeaders = Object.assign({}, o.headers || {});
  if (o.referer && !rawHeaders.Referer && !rawHeaders.referer) rawHeaders.Referer = String(o.referer);
  const headers = MFL.sanitizeDispatchHeaders(rawHeaders);
  const name = String(o.name || MFL.fileNameFromUrl(url) || '').slice(0, 200);
  const payload = {
    kind: 'generic',
    finalUrl: url,
    name: name,
    headers: headers,
    source: String(o.source || 'downloads-api').slice(0, 32),
    size: Number.isFinite(Number(o.size)) ? Number(o.size) : 0,
    ts: Date.now(),
  };
  const ctrl = new AbortController();
  const timer = setTimeout(() => ctrl.abort(), 25000);
  try {
    const r = await fetch((await directHost()) + '/dispatch', {
      method: 'POST',
      headers: await directHeaders(),
      body: JSON.stringify(payload),
      signal: ctrl.signal, cache: 'no-store', credentials: 'omit',
    });
    clearTimeout(timer);
    const j = await r.json().catch(() => ({}));
    if (!r.ok || !j.taskId) throw new Error(j.error || ('HTTP ' + r.status));
    await ext.storage.local.set({ lastTask: { name: name, at: Date.now(), ok: true, taskId: j.taskId, generic: true } });
    await syncAlarmResult(true);
    dbg('generic', 'dispatch 成功', { taskId: j.taskId, name: name, source: payload.source, headers: Object.keys(headers) });
    return { ok: true, dispatched: true, taskId: j.taskId, name: name };
  } catch (e) {
    clearTimeout(timer);
    const why = String(e && e.message ? e.message : e);
    dbg('generic', 'dispatch 失败', { why: why, source: payload.source });
    return { ok: false, fallback: true, reason: why };
  }
}

/** Chrome / Edge：downloads 事件接管 → pause → /dispatch → cancel+erase / 失败 resume */
async function takeoverDownloadById(id) {
  if (ownDownloadIds.has(id)) return;
  let item;
  try {
    const arr = await ext.downloads.search({ id: id });
    item = arr && arr[0];
  } catch { return; }
  if (!item) return;
  const settings = cachedSettings || await loadSettingsCached();
  if (!settings) return;
  if (!(await isActiveNow(settings))) return;
  const url = String(item.finalUrl || item.url || '');
  const name = baseNameOf(item.filename) || MFL.fileNameFromUrl(url);
  const size = Number(item.totalBytes || item.fileSize || -1);
  const verdict = MFL.shouldTakeoverDownload({ url: url, filename: name, mime: item.mime || '', size: size }, settings);
  if (!verdict.take) return;
  if (!claimDispatch(url)) return;

  let paused = false;
  try { await ext.downloads.pause(id); paused = true; } catch { /* ignore */ }
  try {
    const arr2 = await ext.downloads.search({ id: id });
    const it2 = arr2 && arr2[0];
    if (it2) {
      const size2 = Number(it2.totalBytes || it2.fileSize || -1);
      const minB = Number((settings.takeover && settings.takeover.minBytes) || 0);
      if (size2 > 0 && minB > 0 && size2 < minB) {
        if (paused) { try { await ext.downloads.resume(id); } catch { /* ignore */ } }
        return;
      }
    }
  } catch { /* ignore */ }

  const headers = headerCache.takeByUrl(url) || {};
  if (!headers.referer && !headers.Referer && item.referrer) headers.Referer = item.referrer;
  const res = await dispatchGeneric({
    url: url, name: name, size: size > 0 ? size : 0,
    referer: item.referrer || '',
    headers: headers, source: 'downloads-api',
  });
  if (res && res.ok) {
    ownDownloadIds.add(id);
    try { await ext.downloads.cancel(id); } catch { /* ignore */ }
    try { await ext.downloads.erase({ id: id }); } catch { /* ignore */ }
    setTimeout(() => ownDownloadIds.delete(id), 30000);
    notifyUser('已交给 Gopeed 下载', name || url);
  } else {
    if (paused) { try { await ext.downloads.resume(id); } catch { /* ignore */ } }
    dbg('takeover', '接管失败，恢复浏览器下载', { url: url.slice(0, 140), reason: res && res.reason });
  }
}
if (ext.downloads && ext.downloads.onCreated) {
  ext.downloads.onCreated.addListener(item => {
    if (!item || item.id === undefined) return;
    if (ownDownloadIds.has(item.id)) return;
    // 不依赖内存快照：SW 冷启动时交给 takeoverDownloadById 内部 await 设置
    takeoverDownloadById(item.id).catch(e => dbg('takeover', 'downloads 接管异常', String(e && e.message ? e.message : e)));
  });
}

/* ------------------------ 请求头捕获与 Firefox 接管 ------------------------ */

function sniffableRequestUrl(url) {
  try {
    const u = new URL(String(url));
    if (u.protocol !== 'https:') return false;
    if (MFL.isPrivateHostLiteral(u.hostname)) return false;
    return !!MFL.sniffTypeFromUrl(url);
  } catch { return false; }
}

function normalizeEventHeaders(list) {
  const out = {};
  if (!Array.isArray(list)) return out;
  for (const h of list) {
    if (!h || !h.name) continue;
    const k = String(h.name).toLowerCase();
    if (k === 'cookie' || k === 'referer' || k === 'authorization' || k === 'user-agent' ||
        k === 'accept' || k === 'accept-language') {
      if (!(k in out)) out[k] = String(h.value === undefined ? '' : h.value);
    }
  }
  return out;
}

/** Firefox：阻塞式 onHeadersReceived；成功交给 Gopeed 时取消浏览器下载，失败放行（支持返回 Promise） */
function firefoxOnHeaders(details) {
  return (async () => {
    const settings = cachedSettings || await loadSettingsCached();
    if (!settings) return {};
    if (!(await isActiveNow(settings))) return {};
    const v = MFL.shouldTakeoverResponse(details, settings);
    if (!v.take) return {};
    if (!claimDispatch(details.url)) return {};
    const headers = headerCache.consumeByRequest(details.requestId) || headerCache.takeByUrl(details.url) || {};
    if (!headers.referer && !headers.Referer && details.originUrl && details.originUrl.startsWith("https://")) {
      headers.Referer = details.originUrl;
    }
    const r = await dispatchGeneric({
      url: details.url,
      name: v.fileName,
      size: v.size > 0 ? v.size : 0,
      referer: details.originUrl || "",
      headers: headers,
      source: "webrequest",
    });
    return (r && r.ok) ? { cancel: true } : {};
  })().catch(() => ({}));
}

function ensureTakeoverWatchers() {
  const WR = ext.webRequest;
  if (!WR) return;
  if (!takeoverWatchersOn && WR.onBeforeSendHeaders) {
    const captureTypes = ['main_frame'].concat(SNIFF_NET_TYPES);
    const onSend = details => {
      const isMain = details.type === 'main_frame';
      const h = normalizeEventHeaders(details.requestHeaders);
      if (!Object.keys(h).length) return;
      withSettings(s => {
        const sniffOn = !!(s.sniff && s.sniff.enabled);
        const allHttps = !!(s.takeover && s.takeover.mode === 'all-https');
        if (!sniffOn && !allHttps) return;
        if (isMain) {
          if (!allHttps) return;
        } else if (!sniffOn) {
          return;
        }
        // 嗅探开启时记录全部网络型候选请求（含 MIME 才识别出的无扩展名资源），
        // 只在内存保存 60 秒、上限 160 条，并在 /dispatch 时按 URL 消费一次。
        headerCache.put(details.requestId, details.url, h);
      });
    };
    let sendOk = false;
    if (IS_GECKO) {
      try {
        WR.onBeforeSendHeaders.addListener(onSend, { urls: ['https://*/*'], types: captureTypes }, ['requestHeaders']);
        sendOk = true;
      } catch (e) { dbg('takeover', '注册 onBeforeSendHeaders 失败', String(e && e.message ? e.message : e)); }
    } else {
      try {
        WR.onBeforeSendHeaders.addListener(onSend, { urls: ['https://*/*'], types: captureTypes }, ['requestHeaders', 'extraHeaders']);
        sendOk = true;
      } catch (e) {
        try {
          WR.onBeforeSendHeaders.addListener(onSend, { urls: ['https://*/*'], types: captureTypes }, ['requestHeaders']);
          sendOk = true;
        } catch (e2) { dbg('takeover', '注册 onBeforeSendHeaders 失败', String(e2 && e2.message ? e2.message : e2)); }
      }
    }

    if (WR.onBeforeRequest) {
      WR.onBeforeRequest.addListener(details => {
        if (details.tabId === undefined || details.tabId < 0) return;
        if (!sniffableRequestUrl(details.url) || sniffSeenRecently(details.url)) return;
        withSettings(s => {
          if (!s.sniff || !s.sniff.enabled) return;
          addSniffCandidate({ url: details.url, tabId: details.tabId, from: 'net' }).catch(() => {});
        });
      }, { urls: ['https://*/*'], types: SNIFF_NET_TYPES });
    }

    if (WR.onHeadersReceived) {
      WR.onHeadersReceived.addListener(details => {
        if (details.tabId === undefined || details.tabId < 0) return;
        withSettings(s => {
          if (!s.sniff || !s.sniff.enabled) return;
          const h = MFL.headersToLowerMap(details.responseHeaders);
          const mime = String(h['content-type'] || '').split(';')[0].trim().toLowerCase();
          if (mime === 'video/mp2t' || mime === 'video/iso.segment') return;
          // 分片请求（Content-Range）不作为候选，避免把分段挤出真正的媒体主文件
          if (h['content-range']) return;
          const ext = MFL.extOfUrl(details.url);
          if (ext === 'm4s' || ext === 'ts' || ext === 'm4f' || ext === 'm4i') return;
          const kind = MFL.sniffTypeFromMime(mime) || MFL.sniffTypeFromUrl(details.url);
          if (!kind) return;
          const size = Number(h['content-length'] || -1);
          // 仅 MIME 识别出的音视频：过小响应通常是分片，跳过（扩展名明确的容器由 onBeforeRequest 记录）
          if ((kind === 'video' || kind === 'audio') && size > 0 && size < 1024 * 1024) return;
          if (sniffSeenRecently(details.url + '|mime')) return;
          const cd = MFL.parseContentDisposition(h['content-disposition'] || '');
          addSniffCandidate({
            url: details.url, tabId: details.tabId, kind: kind, mime: mime,
            size: size > 0 ? size : -1, fileName: cd, from: 'net',
          }).catch(() => {});
        });
      }, { urls: ['https://*/*'], types: SNIFF_NET_TYPES });
    }
    if (sendOk) takeoverWatchersOn = true;
  }
  // Firefox 阻塞式 onHeadersReceived：先移除旧监听再按当前权限重挂，避免权限变化导致重复注册
  if (IS_GECKO && WR.onHeadersReceived) {
    if (firefoxBlockingHandler) {
      try { WR.onHeadersReceived.removeListener(firefoxBlockingHandler); } catch { /* ignore */ }
      firefoxBlockingHandler = null;
    }
    try {
      WR.onHeadersReceived.addListener(firefoxOnHeaders, { urls: ['https://*/*'], types: ['main_frame'] }, ['blocking', 'responseHeaders']);
      firefoxBlockingHandler = firefoxOnHeaders;
      dbg('takeover', '已注册 Firefox 阻塞式下载接管');
    } catch (e) {
      dbg('takeover', 'Firefox 阻塞式接管不可用，将退回 downloads 接管', String(e && e.message ? e.message : e));
    }
  }
}
ensureTakeoverWatchers();

/* -------------------------------- 右键菜单 -------------------------------- */

function removeAllContextMenus() {
  return new Promise(resolve => {
    let done = false;
    const fin = () => { if (!done) { done = true; resolve(); } };
    try {
      // Firefox 的 browser.* 只接受无回调/Promise 形式；Chrome 用回调避免未检查 lastError
      const r = IS_GECKO ? ext.contextMenus.removeAll() : ext.contextMenus.removeAll(fin);
      if (r && typeof r.then === 'function') r.then(fin, fin);
      setTimeout(fin, 500);
    } catch { fin(); }
  });
}

async function setupContextMenu(settings) {
  if (!ext.contextMenus) return;
  const want = !!(settings.contextMenu && settings.contextMenu.enabled);
  const wantState = want ? 'on' : 'off';
  let prev = null;
  try {
    const area = sniffSessionArea();
    if (area) {
      const o = await area.get(CTX_MENU_SESSION_KEY);
      prev = o && o[CTX_MENU_SESSION_KEY];
    }
  } catch { /* ignore */ }
  if (prev === wantState) { contextMenuWanted = want; return; }
  if (contextMenuWanted === want) {
    // 同一 SW 实例内正在/已经应用：只补写会话标记，避免重复 removeAll/create
    try { const area = sniffSessionArea(); if (area) await area.set({ [CTX_MENU_SESSION_KEY]: wantState }); } catch { /* ignore */ }
    return;
  }
  contextMenuWanted = want;
  await removeAllContextMenus();
  if (want) {
    let title = '用 Mirror Fastlane 下载（Gopeed）';
    try {
      const m = ext.i18n && ext.i18n.getMessage && ext.i18n.getMessage('ctxDownload');
      if (m) title = m;
    } catch { /* ignore */ }
    try {
      if (IS_GECKO) {
        const p = ext.contextMenus.create({ id: 'mfl-download', title: title, contexts: ['link', 'video', 'audio', 'image'] });
        if (p && typeof p.catch === 'function') p.catch(() => {});
      } else {
        ext.contextMenus.create({ id: 'mfl-download', title: title, contexts: ['link', 'video', 'audio', 'image'] }, () => { void (ext.runtime.lastError); });
      }
    } catch { /* ignore */ }
  }
  try {
    const area = sniffSessionArea();
    if (area) await area.set({ [CTX_MENU_SESSION_KEY]: wantState });
  } catch { /* ignore */ }
}
async function handleContextDownload(info) {
  const raw = String((info && (info.linkUrl || info.srcUrl)) || '');
  if (!/^https:\/\//i.test(raw)) {
    notifyUser('无法下载', '仅支持 https 链接；blob:/data: 资源无法直接交给 Gopeed');
    return;
  }
  const headers = {};
  if (info && info.pageUrl) headers.Referer = info.pageUrl;
  const res = await dispatchGeneric({
    url: raw,
    name: MFL.fileNameFromUrl(raw),
    referer: (info && info.pageUrl) || '',
    headers: headers,
    source: 'context-menu',
  });
  if (res && res.ok) notifyUser('已交给 Gopeed 下载', (res && res.name) || raw);
  else notifyUser('未能交给 Gopeed', (res && res.reason) || '本机服务未就绪或版本过旧');
}
if (ext.contextMenus && ext.contextMenus.onClicked) {
  ext.contextMenus.onClicked.addListener(info => {
    if (!info || info.menuItemId !== 'mfl-download') return;
    handleContextDownload(info).catch(e => dbg('context', '右键下载异常', String(e && e.message ? e.message : e)));
  });
}

/* ------------------------------- 资源嗅探 ------------------------------- */

function sniffSessionArea() {
  try { return (ext.storage && ext.storage.session) ? ext.storage.session : null; } catch { return null; }
}

function scheduleSniffPersist() {
  if (sniffPersistTimer) return;
  sniffPersistTimer = setTimeout(async () => {
    sniffPersistTimer = null;
    try {
      const area = sniffSessionArea();
      if (area) await area.set({ [SNIFF_SESSION_KEY]: sniffStore.serialize() });
    } catch { /* storage.session 不可用时仅保留内存 */ }
  }, 400);
}

function hydrateSniff() {
  if (sniffHydrated) return Promise.resolve();
  if (!sniffHydratePromise) {
    sniffHydratePromise = (async () => {
      try {
        const area = sniffSessionArea();
        if (area) {
          const o = await area.get(SNIFF_SESSION_KEY);
          const arr = o && o[SNIFF_SESSION_KEY];
          if (Array.isArray(arr) && arr.length) sniffStore.hydrate(arr);
        }
      } catch { /* ignore */ }
      sniffHydrated = true;
    })();
  }
  return sniffHydratePromise;
}

async function addSniffCandidate(c) {
  await hydrateSniff();
  const raw = c || {};
  const cls = MFL.classifySniffCandidate(raw);
  const kind = (cls.ok && cls.type) || String(raw.kind || '');
  if (!kind) return null;
  if (!cls.ok) {
    const url = String(raw.url || '').trim();
    if (!/^https:\/\//i.test(url) || url.length > 4096) return null;
    try {
      const u = new URL(url);
      if (u.username || u.password || MFL.isPrivateHostLiteral(u.hostname)) return null;
    } catch { return null; }
  }
  const tabId = Number(raw.tabId);
  if (!Number.isFinite(tabId) || tabId < 0) return null;
  const fileName = String(raw.fileName || cls.fileName || '').slice(0, 200);
  const size = Number(raw.size);
  const r = sniffStore.add({
    url: raw.url, tabId: tabId, kind: kind,
    mime: String(raw.mime || '').slice(0, 120),
    size: Number.isFinite(size) ? size : -1,
    fileName: fileName,
    pageUrl: String(raw.pageUrl || '').slice(0, 2048),
    pageTitle: String(raw.pageTitle || '').slice(0, 200),
    from: String(raw.from || 'net').slice(0, 12),
  }, Date.now());
  if (r && r.id) {
    scheduleSniffPersist();
    return r;
  }
  return null;
}

async function sniffRegisteredIds(scripting) {
  if (!scripting || !scripting.getRegisteredContentScripts) return null;
  let list;
  try { list = await scripting.getRegisteredContentScripts({ ids: [SNIFF_BRIDGE_ID] }); }
  catch {
    try { list = await scripting.getRegisteredContentScripts(); } catch { return null; }
  }
  if (!Array.isArray(list)) return null;
  return new Set(list.map(x => x && x.id).filter(Boolean));
}

async function syncSniffScripts(settings) {
  const want = !!(settings.sniff && settings.sniff.enabled);
  const scripting = ext.scripting;
  if (!scripting || !scripting.registerContentScripts) {
    sniffScriptsState = 'unavailable';
    return false;
  }
  if (!want) {
    const reg = await sniffRegisteredIds(scripting);
    if (reg === null || reg.has(SNIFF_BRIDGE_ID)) {
      if (scripting.unregisterContentScripts) {
        try { await scripting.unregisterContentScripts({ ids: [SNIFF_BRIDGE_ID] }); } catch { /* ignore */ }
      }
    }
    if (sniffScriptsState === 'on') dbg('sniff', '已注销嗅探内容脚本');
    sniffScriptsState = 'off';
    return false;
  }
  let hasPerm = false;
  try {
    hasPerm = !!await ext.permissions.contains({ permissions: ['scripting', 'webRequest'], origins: ['https://*/*'] });
  } catch { hasPerm = false; }
  if (!hasPerm) {
    // 权限被撤销时注销历史注册，避免重新授权后残留脚本继续运行
    try { if (scripting.unregisterContentScripts) await scripting.unregisterContentScripts({ ids: [SNIFF_BRIDGE_ID] }); } catch { /* ignore */ }
    sniffScriptsState = 'no-permission';
    return false;
  }
  const reg = await sniffRegisteredIds(scripting);
  if (reg && reg.has(SNIFF_BRIDGE_ID)) {
    sniffScriptsState = 'on';
    return true;
  }
  try {
    try { await scripting.unregisterContentScripts({ ids: [SNIFF_BRIDGE_ID] }); } catch { /* ignore */ }
    const def = {
      id: SNIFF_BRIDGE_ID,
      matches: ['https://*/*'],
      js: ['content/sniff-bridge.js'],
      runAt: 'document_idle',
      allFrames: false,
      persistAcrossSessions: false,
    };
    try {
      await scripting.registerContentScripts([def]);
    } catch (e) {
      // 个别浏览器版本不认 persistAcrossSessions：退化不带该字段重试一次
      const def2 = Object.assign({}, def);
      delete def2.persistAcrossSessions;
      await scripting.registerContentScripts([def2]);
    }
    sniffScriptsState = 'on';
    dbg('sniff', '嗅探内容脚本已注册');
    return true;
  } catch (e) {
    sniffScriptsState = 'error';
    dbg('sniff', '嗅探内容脚本注册失败', String(e && e.message ? e.message : e));
    return false;
  }
}

async function syncTakeover(settings) {
  const s = settings || await getSettings();
  setCachedSettings(s);
  await setupContextMenu(s).catch(() => {});
  await hydrateSniff().catch(() => {});
  await syncSniffScripts(s).catch(() => {});
  ensureTakeoverWatchers();
}

if (ext.tabs && ext.tabs.onRemoved) {
  ext.tabs.onRemoved.addListener(tabId => {
    if (sniffStore.clearTab(tabId)) scheduleSniffPersist();
  });
}
if (ext.permissions && ext.permissions.onAdded) {
  ext.permissions.onAdded.addListener(() => {
    ensureTakeoverWatchers();
    syncTakeover().catch(() => {});
  });
}
if (ext.permissions && ext.permissions.onRemoved) {
  ext.permissions.onRemoved.addListener(() => {
    sniffScriptsState = 'unknown';
    syncTakeover().catch(() => {});
  });
}
/* --------------------------------- 生命周期 ------------------------------- */

/**
 * full=true 只在安装/浏览器启动时跑：灌内置镜像 + 全量权限扫描 + 强制重建规则。
 * SW 每次被唤醒走轻量路径：只核对闹钟与规则指纹，规则没变就不碰 DNR。
 */
async function bootstrap(full) {
  dbg('boot', '后台启动/唤醒', {
    version: ext.runtime.getManifest().version,
    debug: !!(ext.runtime.getManifest().debug),
    full: !!full,
  });
  const raw = await ext.storage.local.get(K.settings);
  const first = !raw[K.settings];
  if (first) {
    await ext.storage.local.set({ [K.settings]: JSON.parse(JSON.stringify(MFL.DEFAULT_SETTINGS)) });
  }
  // 本机服务可能刚装好/刚换过密钥：发现没有密钥或鉴权失败时自动配对
  pairWithService(false).catch(() => {});
  await syncTakeover().catch(() => {});
  if (full || first) {
    await seedMirrors();
    await refreshPermissions();
    await applyRules(true);
  } else {
    await applyRules(false);
  }
  await syncAlarms();
  // 浏览器启动时顺带检查一次远程清单是否过期（被 24h 闸门挡着，不会每次都拉）
  maybeRefreshList(false).catch(() => {});
}

// 同一轮事件里可能同时触发顶层调用与 onInstalled/onStartup：
// 合并成一次调度，有 full 需求就让首次执行直接走 full，不再重复跑两遍。
let bootTimer = null;
let bootFullWanted = false;
let bootRunning = null;
function runScheduledBootstrap() {
  bootTimer = null;
  if (bootRunning) return bootRunning;
  bootRunning = (async () => {
    try {
      do {
        const full = bootFullWanted;
        bootFullWanted = false;
        try { await bootstrap(full); }
        catch (e) { dbg('boot', 'bootstrap 异常', String(e && e.message ? e.message : e)); }
      } while (bootFullWanted);
    } finally {
      bootRunning = null;
    }
  })();
  return bootRunning;
}
function scheduleBootstrap(full) {
  if (full) bootFullWanted = true;
  if (bootRunning || bootTimer) return;
  // 推迟一个宏任务，让同轮的 onInstalled / onStartup 事件先合并进来
  bootTimer = setTimeout(runScheduledBootstrap, 0);
}
ext.runtime.onInstalled.addListener(() => {
  try { const area = sniffSessionArea(); if (area) area.remove(CTX_MENU_SESSION_KEY).catch(() => {}); } catch { /* ignore */ }
  try { contextMenuWanted = null; } catch { /* ignore */ }
  scheduleBootstrap(true);
});
ext.runtime.onStartup.addListener(() => { scheduleBootstrap(true); });
scheduleBootstrap(false);
