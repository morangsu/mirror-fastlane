/* 镜像快车道 - 共享纯逻辑层
 * 同时用于：浏览器扩展（挂到 globalThis.MFL）、Node 测试（module.exports）
 */
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.MFL = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  const DEFAULT_SETTINGS = {
    enabled: true,
    markLinks: true,
    clickToast: true,
    probeMode: 'ondemand',        // ondemand | interval
    probeIntervalMin: 60,
    probeCacheHours: 2,
    activeWindow: { enabled: false, start: '20:00', end: '02:00' },
    codeload: { enabled: false, probeOn: false },
    split: { enabled: true },      // 直链与源码包分走不同镜像
    // raw 单文件（raw.githubusercontent.com）：独立选镜像并分片到前 5 个，只作用于直接打开/下载
    // 默认关闭：Chrome 要求「被改写的请求 URL」有 host 权限才会应用 redirect，
    // raw.githubusercontent.com 是可选权限，必须由用户在设置页点一次才能拿到
    raw: {
      enabled: false,
      // 真实 raw 请求失败率达到阈值时立刻重测 raw 分片（阈值=百分比，minSamples 防小样本误判）
      failureThreshold: 30,
      minSamples: 5,
      cooldownMin: 5,
    },
    // 默认指向仓库里已经在维护的清单：不发新版也能改；被墙时后台会先经镜像取再直连
    remoteList: {
      enabled: false,
      url: 'https://raw.githubusercontent.com/morangsu/mirror-fastlane/main/data/builtin-mirrors.json',
      lastFetched: 0,
      lastSource: '',
      // 镜像管理开关（启用远程清单后默认生效；显式 false 才关闭）
      allowDelete: true,     // 允许按清单删除镜像（连续 24h 取不到才删，迟滞防抖）
    },
    hash: { enabled: false, auto: false },
    token: '',
    // GitHub-only：私有仓库的 release/archive/raw 不改写、不走镜像
    privateRepoProtection: { enabled: true },
    // GitHub 页面增强：在下载链接旁新增「镜像下载」链接（不改原链接）、Code 弹窗显示镜像 clone 地址
    pageLinks: { mirrorLink: true, clone: true },
    contextMenu: { enabled: true },
  };

  // 远程清单签名（ECDSA P-256 / SHA-256）：公钥内置在扩展里，私钥只在发布方本地与 CI Secret。
  // 签名覆盖除顶层 sig 之外整份文档的规范化 JSON（键递归排序、无空白），格式变动不影响验签。
  const LIST_SIGNING_ALG = 'ECDSA-P256-SHA256';
  const LIST_SIGNING_KEY_ID = 'mfl-list-p256-2026-12';
  const LIST_SIGNING_PUBLIC_JWK = {
    kty: 'EC',
    crv: 'P-256',
    x: 'BhlFFO_0yJIDYD-RKKV86LSiFUa9JKWPEOt5T5LbTRI',
    y: 'cyUnlh3Ybd8bE2hO4lWSRI9FGk7dh81BQgqjPctbteg',
  };
  // 远程清单输入与镜像总量上限：防止异常/恶意响应无限膨胀本地列表
  const MAX_MIRRORS_TOTAL = 100;
  const MAX_REMOTE_LIST_ITEMS = 200;

  // 镜像能力标签：缺省（旧清单/旧镜像）按 release/archive/raw 处理；clone/gist 必须显式声明
  const MIRROR_CAPABILITIES = ['release', 'archive', 'raw', 'clone', 'gist'];
  const DEFAULT_MIRROR_CAPABILITIES = ['release', 'archive', 'raw'];

  function normalizeCapabilities(caps) {
    if (!Array.isArray(caps)) return DEFAULT_MIRROR_CAPABILITIES.slice();
    const out = [];
    for (const c of caps) {
      const s = String(c || '').trim().toLowerCase();
      if (MIRROR_CAPABILITIES.indexOf(s) >= 0 && out.indexOf(s) < 0) out.push(s);
    }
    return out;
  }

  function mirrorSupports(m, cap) {
    if (!m) return false;
    return normalizeCapabilities(m.capabilities).indexOf(String(cap || '').trim().toLowerCase()) >= 0;
  }

  /** 拼镜像 URL：https://mirror/https://github.com/...（与 DNR regexSubstitution 一致） */
  function buildMirrorUrl(base, officialUrl) {
    const b = normalizeBase(base);
    if (!b || !officialUrl) return '';
    return b + '/' + String(officialUrl);
  }

  const PRIVATE_RULE_ID_BASE = 900000;
  function privateRepoRuleId(tabId) {
    const n = Number(tabId);
    return Number.isInteger(n) && n >= 0 ? PRIVATE_RULE_ID_BASE + n : 0;
  }

  /** 私有仓库保护：会话级 allow 规则，仅对指定标签页的 GitHub 请求生效（优先级高于改写规则） */
  function buildPrivateRepoAllowRule(tabId) {
    const id = privateRepoRuleId(tabId);
    if (!id) return null;
    return {
      id,
      priority: 500,
      action: { type: 'allow' },
      condition: {
        tabIds: [Number(tabId)],
        regexFilter: '^https://(github\\.com|codeload\\.github\\.com|raw\\.githubusercontent\\.com)/',
        resourceTypes: ['main_frame', 'sub_frame', 'xmlhttprequest', 'object', 'other'],
      },
    };
  }

  // release 直链（下载时走 main_frame，下载器捕获也用这个）
  const RELEASE_REGEX = '^https://github\\.com/[^/]+/[^/]+/releases/download/.+$';
  // 源码包
  const CODELOAD_REGEX = '^https://codeload\\.github\\.com/.+$';

  // raw 单文件：按 owner 首字符分成 5 组，每条规则绑一个镜像，避免所有 raw 挤同一个镜像
  // 只用于 main_frame（见 buildRules）：镜像的 CORS 头与 GitHub 不同，改 xmlhttprequest 会弄坏页面里的 fetch
  const RAW_REGEXES = [
    '^https://raw\\.githubusercontent\\.com/[a-eA-E0-9][^/]*/.+$',
    '^https://raw\\.githubusercontent\\.com/[f-jF-J][^/]*/.+$',
    '^https://raw\\.githubusercontent\\.com/[k-oK-O][^/]*/.+$',
    '^https://raw\\.githubusercontent\\.com/[p-tP-T][^/]*/.+$',
    '^https://raw\\.githubusercontent\\.com/[u-zU-Z._-][^/]*/.+$',
  ];
  // raw 探测用的固定小文件（2 KB 级，主要看 TTFB）
  const RAW_PROBE_URL =
    'https://raw.githubusercontent.com/morangsu/mirror-fastlane/main/data/builtin-mirrors.json';

  const TEST_ASSET =
    'https://github.com/BurntSushi/ripgrep/releases/download/14.1.1/ripgrep-14.1.1-x86_64-pc-windows-msvc.zip';

  /** 把用户输入规范成 https 根地址：ghfast.top / https://ghfast.top/ -> https://ghfast.top */
  function normalizeBase(input) {
    if (!input) return null;
    let s = String(input).trim();
    if (!s) return null;
    if (!/^https?:\/\//i.test(s)) s = 'https://' + s;
    let u;
    try { u = new URL(s); } catch { return null; }
    if (u.protocol !== 'https:') return null;
    if (!/^[a-z0-9.-]+$/i.test(u.hostname)) return null;
    if (u.hostname.indexOf('.') < 0) return null;
    return 'https://' + u.hostname + (u.port ? ':' + u.port : '');
  }

  function hostOf(base) {
    try { return new URL(base).host; } catch { return ''; }
  }

  function originPattern(base) {
    const h = hostOf(base);
    return h ? 'https://' + h + '/*' : null;
  }

  function idFromBase(base) {
    return hostOf(base).replace(/[^a-z0-9]+/gi, '-').toLowerCase();
  }

  /** 同一 id 已被别的镜像占用时追加序号（a-b.com 与 a.b.com 会撞车） */
  function uniqueMirrorId(existing, base) {
    const baseId = idFromBase(base);
    const used = new Set();
    (existing || []).forEach(x => {
      if (typeof x === 'string') used.add(x);
      else if (x && x.id) used.add(x.id);
    });
    if (!used.has(baseId)) return baseId;
    let i = 2;
    while (used.has(baseId + '-' + i)) i++;
    return baseId + '-' + i;
  }

  /** 镜像在所有队列/探测/合并里的唯一键：规范化后的 base（host 在 sync 层已去重） */
  function mirrorKey(m) {
    return normalizeBase(typeof m === 'string' ? m : (m && m.base)) || '';
  }

  /** 远程清单地址白名单：只接受 https、无内嵌凭据、合法域名且至少含一个点 */
  function parseRemoteListUrl(raw) {
    if (typeof raw !== 'string') return null;
    const s = raw.trim();
    if (!s) return null;
    let u;
    try { u = new URL(s); } catch { return null; }
    if (u.protocol !== 'https:') return null;
    if (u.username || u.password) return null;
    if (!u.hostname || !/^[a-z0-9.-]+$/i.test(u.hostname) || u.hostname.indexOf('.') < 0) return null;
    return u.href;
  }

  /** 规范化 JSON：对象键按字典序递归排序、数组保序、无多余空白 */
  function canonicalizeJson(v) {
    if (v === null) return 'null';
    const t = typeof v;
    if (t !== 'object') return JSON.stringify(v);
    if (Array.isArray(v)) {
      return '[' + v.map(x => canonicalizeJson(x === undefined ? null : x)).join(',') + ']';
    }
    const parts = [];
    for (const k of Object.keys(v).sort()) {
      const val = v[k];
      if (val === undefined) continue;
      parts.push(JSON.stringify(k) + ':' + canonicalizeJson(val));
    }
    return '{' + parts.join(',') + '}';
  }

  /** 待签名文本：整份清单文档去掉顶层 sig 后的规范化 JSON */
  function listSigningPayload(doc) {
    const copy = {};
    for (const k of Object.keys(doc || {})) if (k !== 'sig') copy[k] = doc[k];
    return canonicalizeJson(copy);
  }

  function base64ToBytes(b64) {
    const s = String(b64 || '');
    if (!s || s.length % 4 !== 0 || !/^[A-Za-z0-9+/]+={0,2}$/.test(s)) return null;
    try {
      const bin = atob(s);
      const out = new Uint8Array(bin.length);
      for (let i = 0; i < bin.length; i++) out[i] = bin.charCodeAt(i);
      return out;
    } catch { return null; }
  }

  /**
   * 校验远程清单签名。默认使用内置公钥；测试可用 opts 覆盖公钥/kid。
   * 返回 { ok: true } 或 { ok: false, reason: 'unsigned'|'bad-alg'|'unknown-key'|'bad-signature'|'crypto-unavailable'|'bad-shape' }
   */
  async function verifyListSignature(doc, opts) {
    if (!doc || typeof doc !== 'object' || Array.isArray(doc)) return { ok: false, reason: 'bad-shape' };
    const o = opts || {};
    const alg = o.alg || LIST_SIGNING_ALG;
    const kid = o.kid || LIST_SIGNING_KEY_ID;
    const jwk = o.jwk || LIST_SIGNING_PUBLIC_JWK;
    const sig = doc.sig;
    if (!sig || typeof sig !== 'object' || Array.isArray(sig)) return { ok: false, reason: 'unsigned' };
    if (sig.alg !== alg) return { ok: false, reason: 'bad-alg' };
    if (sig.kid !== kid) return { ok: false, reason: 'unknown-key' };
    const sigBytes = base64ToBytes(sig.value);
    if (!sigBytes || sigBytes.length !== 64) return { ok: false, reason: 'bad-signature' };
    const subtle = globalThis.crypto && globalThis.crypto.subtle;
    if (!subtle || typeof subtle.importKey !== 'function' || typeof subtle.verify !== 'function') {
      return { ok: false, reason: 'crypto-unavailable' };
    }
    try {
      const key = await subtle.importKey('jwk', jwk, { name: 'ECDSA', namedCurve: 'P-256' }, false, ['verify']);
      const payload = new TextEncoder().encode(listSigningPayload(doc));
      const ok = await subtle.verify({ name: 'ECDSA', hash: 'SHA-256' }, key, sigBytes, payload);
      return ok ? { ok: true } : { ok: false, reason: 'bad-signature' };
    } catch {
      return { ok: false, reason: 'bad-signature' };
    }
  }

  /** HH:MM -> 分钟数，非法返回 null */
  function parseHHMM(s) {
    const m = /^(\d{1,2}):(\d{2})$/.exec(String(s || '').trim());
    if (!m) return null;
    const h = +m[1], mi = +m[2];
    if (h > 23 || mi > 59) return null;
    return h * 60 + mi;
  }

  /** 生效时段判断，支持跨天（20:00-02:00） */
  function isWithinWindow(win, nowMinutes) {
    if (!win || !win.enabled) return true;
    const a = parseHHMM(win.start);
    const b = parseHHMM(win.end);
    if (a === null || b === null) return true;
    if (a === b) return true;
    return a < b ? (nowMinutes >= a && nowMinutes < b) : (nowMinutes >= a || nowMinutes < b);
  }

  /**
   * 挑出真正会被用到的镜像。
   *
   * DNR 一个请求只会命中一条规则，规则之间**没有**"这个失败了再试下一个"的链式回退；
   * 以前给每个镜像都建一条优先级递减的规则，实际只有最高那条会生效，其余永远轮不到。
   * 所以改成：只给"会被用到"的目标建规则。
   *
   *   primary —— 得分最高的健康镜像，直链都走它
   *   archive —— 分流开启时换一个不同的镜像跑源码包（codeload），避免同一条链路挤在一起；
   *              只有一个可用镜像时分流退化成同一个
   */
  function chooseMirrors(mirrors, settings) {
    const rankedAll = (mirrors || [])
      .filter(m => m && m.enabled && m.healthy)
      .slice()
      .sort((x, y) => (y.score || 0) - (x.score || 0));
    // release 路线只选声明支持 release 的镜像；旧数据缺 capabilities 时按默认（release/archive/raw）处理
    const ranked = rankedAll.filter(m => mirrorSupports(m, 'release'));

    if (!ranked.length) return { ranked: [], primary: null, archive: null, clone: null, split: false };

    const split = !!(settings && settings.split && settings.split.enabled);
    const primary = ranked[0];
    const archiveCandidates = ranked.filter(m => mirrorSupports(m, 'archive'));
    const other = archiveCandidates.find(m => hostOf(m.base) && hostOf(m.base) !== hostOf(primary.base));
    const archive = split
      ? (other || archiveCandidates[0] || null)
      : (mirrorSupports(primary, 'archive') ? primary : (archiveCandidates[0] || null));
    const clone = rankedAll.find(m => mirrorSupports(m, 'clone')) || null;

    return { ranked, primary, archive, clone, split };
  }

  /** raw 分片候选：启用、健康且声明 raw 能力，按「raw 自己测出来的」失败次数与 TTFB 排序 */
  function pickRawMirrors(mirrors, max) {
    const list = (mirrors || []).filter(m => m && m.enabled && m.healthy && hostOf(m.base) && mirrorSupports(m, 'raw'));
    const measured = m => !!(m.rawStats && m.rawStats.lastProbe && m.rawStats.ttfb > 0);
    list.sort((a, b) => {
      if (measured(a) !== measured(b)) return measured(a) ? -1 : 1;       // 测过 raw 的排前面
      const fa = (a.rawStats && a.rawStats.failures) || 0;
      const fb = (b.rawStats && b.rawStats.failures) || 0;
      if (fa !== fb) return fa - fb;
      const ta = (a.rawStats && a.rawStats.ttfb) || 1e9;
      const tb = (b.rawStats && b.rawStats.ttfb) || 1e9;
      if (ta !== tb) return ta - tb;
      return (b.score || 0) - (a.score || 0);
    });
    return list.slice(0, Math.max(1, max || RAW_REGEXES.length));
  }

  /**
   * 轮转挑选探测目标：健康镜像优先，坏镜像每轮**最多 1 个名额**（最久没测的那个）。
   * 不永久跳过坏镜像：全跳过的话它一坏就永远轮不到，再也没机会恢复；
   * 也不让它们占满并发位，否则 5 个坏镜像就能把一轮探测拖成 60 秒。
   */
  function pickProbeTargets(mirrors, max, now) {
    const limit = Math.max(1, max || 6);
    const list = (mirrors || []).filter(m => m && m.enabled);
    const lastOf = m => (m.stats && m.stats.lastProbe) || 0;
    const healthy = list.filter(m => m.healthy).sort((a, b) => lastOf(a) - lastOf(b));
    const sick = list.filter(m => !m.healthy).sort((a, b) => lastOf(a) - lastOf(b));
    const quota = sick.length ? 1 : 0;
    return healthy.slice(0, limit - quota).concat(sick.slice(0, quota));
  }

  /** 生成 DNR 动态规则：直链一条、源码包一条（各自绑定到挑选出来的镜像） */
  function buildRules(mirrors, settings, opts) {
    const picked = chooseMirrors(mirrors, settings);
    const primary = picked.primary;
    if (!primary) return [];

    const types = ['main_frame', 'sub_frame', 'xmlhttprequest', 'object', 'other'];
    const out = [];

    const p = normalizeBase(primary.base);
    if (p) {
      out.push({
        id: 1,
        priority: 100,
        action: { type: 'redirect', redirect: { regexSubstitution: p + '/\\0' } },
        condition: { regexFilter: RELEASE_REGEX, resourceTypes: types },
      });
    }

    if (settings && settings.codeload && settings.codeload.enabled && picked.archive && mirrorSupports(picked.archive, 'archive')) {
      const a = normalizeBase(picked.archive.base);
      if (a) {
        out.push({
          id: out.length + 1,
          priority: 90,
          action: { type: 'redirect', redirect: { regexSubstitution: a + '/\\0' } },
          condition: { regexFilter: CODELOAD_REGEX, resourceTypes: types },
        });
      }
    }

    // raw：5 组正则各绑一个镜像（不足 5 个就循环复用），priority 低于直链、高于源码包
    // resourceTypes 只有 main_frame——只改「直接打开/下载」，不动页面里的 fetch 与图片
    // 没拿到 raw.githubusercontent.com 的 host 权限时不生成：那种规则注册了也不会生效
    const rawAllowed = !opts || opts.rawAllowed !== false;
    if (rawAllowed && settings && settings.raw && settings.raw.enabled) {
      const shards = pickRawMirrors(mirrors, RAW_REGEXES.length);
      RAW_REGEXES.forEach((re, i) => {
        const m = shards[i % (shards.length || 1)];
        const host = m && normalizeBase(m.base);
        if (!host) return;
        out.push({
          id: out.length + 1,
          priority: 95,
          action: { type: 'redirect', redirect: { regexSubstitution: host + '/\\0' } },
          condition: { regexFilter: re, resourceTypes: ['main_frame'] },
        });
      });
    }

    return out;
  }

  /** 把 DNR 的 regexSubstitution 语义在本地算出来（\0 = 整段匹配），供测试断言 */
  function applyRegexSubstitution(regex, subst, url) {
    const re = new RegExp(regex);
    if (!re.test(url)) return null;
    const pattern = String(subst).split('\\0').join('$&');
    return url.replace(re, pattern);
  }

  /** 打分：吞吐 70% + 延迟 30%；全都没测过则按数组顺序保留优先级 */
  function scoreMirrors(items) {
    const measured = items.filter(m => m.stats && m.stats.kbps > 0 && m.stats.ttfb > 0);
    if (!measured.length) {
      const n = Math.max(items.length, 1);
      items.forEach((m, i) => { m.score = Math.round(((n - i) / n) * 1000) / 1000; });
      return items;
    }
    const maxK = Math.max.apply(null, measured.map(m => m.stats.kbps).concat([1]));
    const minT = Math.min.apply(null, measured.map(m => m.stats.ttfb).concat([999999]));
    items.forEach(m => {
      if (m.stats && m.stats.kbps > 0 && m.stats.ttfb > 0) {
        const k = m.stats.kbps / maxK;
        const t = minT / m.stats.ttfb;
        m.score = Math.round((k * 0.7 + t * 0.3) * 1000) / 1000;
      } else {
        m.score = 0;
      }
    });
    return items;
  }

  /** 探测至少读到这么多字节才算「真的拿到了文件」，挡住 200 的 HTML 错误页 */
  const PROBE_MIN_BYTES = 8192;

  /**
   * 判定一次探测结果是否健康。
   * 两个方向都要守：
   *  - 只判「有字节」会把 2~3 KB 的 HTML 限流页当成健康，且因为传得快而分数最高；
   *  - 超时就一律失败也不对：已经读到 150 KB 只是没读满 256 KB，说明链路是通的。
   *    probeOne 会把这种情况标成 partial，这里按「成功但速度数据偏低」处理（自然降权）。
   */
  function evaluateProbe(result) {
    const MIN_KBPS = 20;
    if (!result) return { ok: false, reason: 'error' };
    if (result.html) return { ok: false, reason: 'html' };
    if (result.error && !result.partial) {
      return { ok: false, reason: result.reason || 'error' };
    }
    if (result.status !== 200 && result.status !== 206) {
      return { ok: false, reason: 'http-' + result.status };
    }
    if (!result.bytes || result.bytes < PROBE_MIN_BYTES) {
      return { ok: false, reason: result.bytes ? 'too-small' : 'empty' };
    }
    if (result.partial) return { ok: true, reason: 'partial' };
    if (result.kbps < MIN_KBPS) return { ok: false, reason: 'too-slow' };
    return { ok: true, reason: 'ok' };
  }

  /** 规则指纹：SW 每次唤醒都要算一次，相同就跳过 DNR 的全删全加 */
  function fingerprintRules(rules, active) {
    const s = JSON.stringify({ active: !!active, rules: rules || [] });
    let h = 2166136261;
    for (let i = 0; i < s.length; i++) { h ^= s.charCodeAt(i); h = Math.imul(h, 16777619); }
    return (h >>> 0).toString(16);
  }

  /**
   * raw 请求状态码分类。
   * 404/410 是「文件真的不存在」，不是镜像故障——算进失败率会冤枉镜像；
   * 429（限流）与 5xx（源站/镜像错误）才是该换分片的信号；其余 4xx 按失败处理。
   */
  function classifyRawStatus(code) {
    const c = Number(code) || 0;
    if (c >= 200 && c < 400) return 'ok';
    if (c === 404 || c === 410) return 'ignore';
    return 'fail';   // 含 0/未知状态、1xx、429、5xx 与其余 4xx
  }

  /** 追加一条「已观测到结果」的 raw 请求样本，按时间窗与条数双重裁剪 */
  function pushRawSample(samples, ok, now, opts) {
    const o = opts || {};
    const windowMs = o.windowMs || 30 * 60 * 1000;
    const max = o.max || 40;
    const t = typeof now === 'number' ? now : Date.now();
    const list = (samples || []).filter(s => s && typeof s.ok === 'boolean' && t - (s.t || 0) < windowMs);
    list.push({ t, ok: !!ok });
    return list.slice(-max);
  }

  /** 失败率是否达到「立刻重测 raw」的门槛；冷却期内不重复触发 */
  function shouldReprobe(samples, opts, now) {
    const o = opts || {};
    const threshold = (Number.isFinite(o.threshold) ? o.threshold : 30) / 100;
    const minSamples = o.minSamples || 5;
    const cooldownMs = (o.cooldownMin || 5) * 60 * 1000;
    const t = typeof now === 'number' ? now : Date.now();
    const list = (samples || []).filter(s => s && typeof s.ok === 'boolean');
    const failures = list.filter(s => !s.ok).length;
    const rate = list.length ? failures / list.length : 0;
    const base = { total: list.length, failures, rate: Math.round(rate * 1000) / 10 };
    if (list.length < minSamples) return Object.assign(base, { trigger: false, reason: 'samples' });
    if (o.lastAt && t - o.lastAt < cooldownMs) return Object.assign(base, { trigger: false, reason: 'cooldown' });
    return Object.assign(base, { trigger: rate >= threshold, reason: rate >= threshold ? 'threshold' : 'healthy' });
  }

  function isValidSha256(s) {
    return /^[a-f0-9]{64}$/i.test(String(s || '').trim());
  }

  function stripSha256Prefix(s) {
    return String(s || '').trim().replace(/^sha256:/i, '').toLowerCase();
  }

  function formatKbps(kbps) {
    if (!kbps) return '—';
    if (kbps >= 1024) return (kbps / 1024).toFixed(1) + ' MB/s';
    return Math.round(kbps) + ' KB/s';
  }

  function formatMs(ms) {
    if (!ms) return '—';
    return Math.round(ms) + ' ms';
  }

  function relativeTime(ts, now) {
    if (!ts) return '从未';
    const d = Math.max(0, (now || Date.now()) - ts);
    if (d < 60000) return '刚刚';
    if (d < 3600000) return Math.floor(d / 60000) + ' 分钟前';
    if (d < 86400000) return Math.floor(d / 3600000) + ' 小时前';
    return Math.floor(d / 86400000) + ' 天前';
  }

  /**
   * 把「镜像前缀 + GitHub 原链」还原成 GitHub 官方直链。
   *
   * DNR 的 regexSubstitution 生成的是 https://<mirror>/https://github.com/... ，
   * 不少代理还支持 https://<mirror>/github.com/... 或 ?url=<encoded>。
   * 下载器、浏览器下载项、用户复制过来的地址都可能是这种形式；
   * 而 parseReleaseUrl 只认 github.com 域名，不还原就取不到官方 digest。
   *
   * 只有能明确还原出 github.com / codeload.github.com 原链时才改写，其余原样返回，
   * 避免把任意第三方地址误当成 GitHub 链接。
   */
  function normalizeGitHubUrl(input) {
    const raw = String(input == null ? '' : input).trim();
    if (!raw) return raw;
    const GH = '(?:github\\.com|codeload\\.github\\.com)';
    try {
      const p = new URL(raw);
      if (/(^|\.)github\.com$/.test(p.hostname)) return raw;

      // 1) 查询参数里带原链：?url= / ?u= / ?target= / ?q=，可能经过 encodeURIComponent
      for (const key of ['url', 'u', 'target', 'q']) {
        let v = p.searchParams.get(key);
        if (!v) continue;
        try { v = decodeURIComponent(v); } catch { /* 保持原样 */ }
        const m = new RegExp('^(https?://' + GH + '/.+)$', 'i').exec(v);
        if (m) return m[1].split('#')[0];
      }

      // 2) 路径里嵌了完整原链：/https://github.com/... （或整体被编码过）
      let path = p.pathname;
      try { path = decodeURIComponent(path); } catch { /* 保持原样 */ }
      const full = new RegExp('(https?://' + GH + '/[^\\s"\'<>]+)', 'i');
      const m2 = full.exec(raw) || full.exec(path);
      if (m2) return m2[1].split('#')[0];

      // 3) 路径里是 github.com/... 但没有 scheme：/github.com/owner/repo/...
      const m3 = new RegExp('(?:^|/)' + GH + '(/[^\\s"\'<>]+)', 'i').exec(path);
      if (m3) {
        const host = /codeload/i.test(m3[0]) ? 'codeload.github.com' : 'github.com';
        return 'https://' + host + m3[1];
      }
    } catch { return raw; }
    return raw;
  }

  /** 按数字段拆版本号：取每段开头的数字，缺段/非数字按 0 处理 */
  function versionParts(v) {
    return String(v == null ? '' : v).trim().split('.').map(seg => {
      const m = /^\d+/.exec(String(seg).trim());
      return m ? parseInt(m[0], 10) : 0;
    });
  }

  /** a 是否小于 b（1.4.9 < 1.4.14；缺段补 0；非数字段按 0） */
  function versionLt(a, b) {
    const pa = versionParts(a);
    const pb = versionParts(b);
    const n = Math.max(pa.length, pb.length);
    for (let i = 0; i < n; i++) {
      const x = pa[i] || 0;
      const y = pb[i] || 0;
      if (x !== y) return x < y;
    }
    return false;
  }

  /**
   * 从 release 相关 URL 推断 API 查询方式。
   * 支持四种形态：
   *   /owner/repo/releases/tag/v1.0.0            页面，带 tag
   *   /owner/repo/releases/latest                页面，取最新
   *   /owner/repo/releases/download/v1.0.0/a.zip 直链，带 tag（tag 在 seg[4]，不能丢）
   *   /owner/repo/releases/latest/download/a.zip 直链，取最新
   *
   * tag 为空 = 查最新 release；latest 标记用于区分"显式最新"和"没写 tag"。
   */
  function parseReleaseUrl(u) {
    try {
      const url = new URL(normalizeGitHubUrl(u));
      if (!/(^|\.)github\.com$/.test(url.hostname)) return null;
      const seg = url.pathname.split('/').filter(Boolean);
      if (seg.length < 4) return null;
      if (seg[2] !== 'releases') return null;
      const owner = seg[0], repo = seg[1];

      if (seg[3] === 'tag' && seg[4]) {
        return { owner, repo, tag: seg.slice(4).join('/'), kind: 'page' };
      }
      if (seg[3] === 'latest' && seg[4] === 'download') {
        return { owner, repo, tag: null, latest: true, kind: 'download' };
      }
      if (seg[3] === 'latest') {
        return { owner, repo, tag: null, latest: true, kind: 'page' };
      }
      if (seg[3] === 'download') {
        // 直链的 tag 在 seg[4]；含斜杠的 tag 会占多段，最后一段是文件名
        const t = seg.slice(4, -1).join('/');
        if (!t) return null;
        if (t === 'latest') return { owner, repo, tag: null, latest: true, kind: 'download' };
        return { owner, repo, tag: t, kind: 'download' };
      }
      return null;
    } catch { return null; }
  }

  /** 从下载直链里取出文件名 */
  function fileNameFromUrl(u) {
    try {
      const url = new URL(normalizeGitHubUrl(u));
      const seg = url.pathname.split('/').filter(Boolean);
      return decodeURIComponent(seg[seg.length - 1] || '');
    } catch { return ''; }
  }


  /* ---------------------- 下载接管 / 嗅探 纯逻辑 ---------------------- */

  const GITHUB_TAKEOVER_HOSTS = ['github.com', 'codeload.github.com', 'raw.githubusercontent.com', 'api.github.com'];

  /** 取 URL pathname 的扩展名（小写、不带点；取不到返回空串） */
  function extOfUrl(u) {
    try {
      const path = new URL(String(u)).pathname;
      const leaf = path.split('/').pop() || '';
      const i = leaf.lastIndexOf('.');
      if (i <= 0 || i === leaf.length - 1) return '';
      return leaf.slice(i + 1).toLowerCase();
    } catch { return ''; }
  }

  /** 取文件名的扩展名 */
  function extOfName(name) {
    const leaf = String(name || '').split(/[\\/]/).pop() || '';
    const i = leaf.lastIndexOf('.');
    if (i <= 0 || i === leaf.length - 1) return '';
    return leaf.slice(i + 1).toLowerCase();
  }

  /** 域名是否匹配用户配置（精确或 *.example.com，后者同时匹配根域名） */
  function hostMatchesPatterns(host, patterns) {
    const h = String(host || '').toLowerCase();
    if (!h || !Array.isArray(patterns)) return false;
    for (const raw of patterns) {
      let p = String(raw || '').trim().toLowerCase();
      if (!p) continue;
      p = p.replace(/^https?:\/\//, '').replace(/\/.*$/, '').replace(/:\d+$/, '');
      if (p.startsWith('*.')) {
        const base = p.slice(2);
        if (base && (h === base || h.endsWith('.' + base))) return true;
      } else if (h === p) return true;
    }
    return false;
  }

  /** 字面量私网/回环/单标签主机判断（与 Rust 端 SSRF 校验语义一致） */
  function isPrivateHostLiteral(host) {
    let h = String(host || '').trim().toLowerCase().replace(/^\[|\]$/g, '').replace(/\.+$/, '');
    if (!h) return true;
    if (h === 'localhost' || h.endsWith('.localhost') || h.endsWith('.local') || h === '0.0.0.0') return true;
    if (h.includes(':')) {
      if (h === '::' || h === '::1') return true;
      if (/^(fc|fd|fe8|fe9|fea|feb)/.test(h)) return true;
      const m = h.match(/::ffff:(\d{1,3}(?:\.\d{1,3}){3})$/);
      if (m) return isPrivateHostLiteral(m[1]);
      if (h.startsWith('::ffff:')) return true;
      return false;
    }
    // 数字/十六进制简写（127.1、0x7f.0.0.1、0177.0.0.1 等）严格按四段十进制 IPv4 处理，否则一律拒绝
    const labels = h.split('.');
    if (labels.some(l => !l)) return true;
    const numericish = labels.every(l => /^\d+$/.test(l) || /^0x[0-9a-f]+$/i.test(l));
    if (numericish) {
      if (labels.length !== 4) return true;
      if (labels.some(l => !/^(0|[1-9]\d{0,2})$/.test(l))) return true;
      const p = labels.map(Number);
      if (p.some(n => n > 255)) return true;
      if (p[0] === 0 || p[0] === 10 || p[0] === 127) return true;
      if (p[0] === 169 && p[1] === 254) return true;
      if (p[0] === 192 && p[1] === 168) return true;
      if (p[0] === 172 && p[1] >= 16 && p[1] <= 31) return true;
      if (p[0] === 100 && p[1] >= 64 && p[1] <= 127) return true;
      return false;
    }
    // 单标签主机（内网机器名）不作为公网下载目标
    return !h.includes('.');
  }

  /** 当前时间是否允许接管（总开关 + 生效时段）；minutes 可注入便于测试 */
  function isTakeoverAllowedNow(settings, minutes) {
    if (!settings || settings.enabled === false) return false;
    const aw = settings.activeWindow;
    if (aw && aw.enabled) {
      const now = Number.isFinite(minutes) ? minutes : (new Date().getHours() * 60 + new Date().getMinutes());
      return isWithinWindow(aw, now);
    }
    return true;
  }

  /**
   * 通用下载接管过滤（Chrome downloads 与 Firefox webRequest 共用）。
   * info: { url, filename, mime, size }；返回 { take, reason }
   */
  function shouldTakeoverDownload(info, settings) {
    const i = info || {};
    const st = (settings && settings.takeover) || {};
    const mode = st.mode || 'github-only';
    if (mode !== 'all-https') return { take: false, reason: 'mode' };
    if (!isTakeoverAllowedNow(settings)) return { take: false, reason: 'inactive' };
    const rawUrl = String(i.url || '');
    if (!/^https:\/\//i.test(rawUrl)) return { take: false, reason: 'scheme' };
    let u;
    try { u = new URL(rawUrl); } catch { return { take: false, reason: 'bad-url' }; }
    if (u.username || u.password) return { take: false, reason: 'credentials' };
    // GitHub 相关下载继续走既有镜像 + 哈希校验链路（normalizeGitHubUrl 会还原镜像前缀）
    let norm = rawUrl;
    try { norm = normalizeGitHubUrl(rawUrl); } catch { /* ignore */ }
    let nh = '';
    try { nh = new URL(norm).hostname.toLowerCase(); } catch { /* ignore */ }
    if (GITHUB_TAKEOVER_HOSTS.includes(nh) || GITHUB_TAKEOVER_HOSTS.includes(u.hostname.toLowerCase())) {
      return { take: false, reason: 'github' };
    }
    if (hostMatchesPatterns(u.hostname, st.excludeHosts)) return { take: false, reason: 'excluded-host' };
    if (isPrivateHostLiteral(u.hostname)) return { take: false, reason: 'private-host' };
    const ext = (extOfName(i.filename) || extOfUrl(rawUrl)).toLowerCase();
    const exts = Array.isArray(st.excludeExts) ? st.excludeExts.map(x => String(x || '').replace(/^\./, '').toLowerCase()) : [];
    if (ext && exts.includes(ext)) return { take: false, reason: 'excluded-ext' };
    const mime = String(i.mime || '').toLowerCase().split(';')[0].trim();
    if (/^(text\/html|text\/plain|application\/json|application\/xml|text\/xml|application\/javascript|text\/javascript|text\/css|image\/svg)/.test(mime)) {
      return { take: false, reason: 'excluded-mime' };
    }
    const size = Number(i.size);
    const minBytes = Number(st.minBytes);
    if (Number.isFinite(size) && size > 0 && Number.isFinite(minBytes) && minBytes > 0 && size < minBytes) {
      return { take: false, reason: 'too-small' };
    }
    return { take: true, reason: '' };
  }

  const DISPATCH_HEADER_WHITELIST = {
    cookie: 'Cookie', referer: 'Referer', authorization: 'Authorization',
    'user-agent': 'User-Agent', accept: 'Accept', 'accept-language': 'Accept-Language',
  };

  /** 清洗将交给本机服务的请求头：白名单、去换行、限条数与总长；未知头与超限一律丢弃 */
  function sanitizeDispatchHeaders(headers) {
    const out = {};
    if (!headers || typeof headers !== 'object') return out;
    let total = 0, n = 0;
    for (const k of Object.keys(headers)) {
      const canon = DISPATCH_HEADER_WHITELIST[String(k).toLowerCase()];
      if (!canon) continue;
      let v = headers[k];
      if (Array.isArray(v)) v = v.join('; ');
      if (typeof v !== 'string') continue;
      v = v.replace(/[\r\n]+/g, ' ').trim();
      if (!v || v.length > 4096) continue;
      if (n >= 16 || total + v.length > 8192) break;
      out[canon] = v;
      total += v.length;
      n++;
    }
    return out;
  }

  /* ---------------------------- 资源嗅探 ---------------------------- */

  const SNIFF_EXT_TYPES = {
    m3u8: 'hls', mpd: 'dash',
    mp4: 'video', m4v: 'video', webm: 'video', mov: 'video', mkv: 'video', avi: 'video',
    mp3: 'audio', m4a: 'audio', flac: 'audio', aac: 'audio', ogg: 'audio', wav: 'audio', opus: 'audio',
    zip: 'archive', rar: 'archive', '7z': 'archive', tar: 'archive', gz: 'archive', tgz: 'archive',
    bz2: 'archive', xz: 'archive', iso: 'archive', apk: 'archive', exe: 'archive', msi: 'archive', dmg: 'archive',
  };

  function sniffTypeFromExt(ext) {
    return SNIFF_EXT_TYPES[String(ext || '').toLowerCase()] || '';
  }

  function sniffTypeFromUrl(u) {
    try {
      const url = new URL(String(u));
      if (url.protocol !== 'https:') return '';
      return sniffTypeFromExt(extOfUrl(u));
    } catch { return ''; }
  }

  function sniffTypeFromMime(mime) {
    const m = String(mime || '').toLowerCase().split(';')[0].trim();
    if (!m) return '';
    if (m === 'application/vnd.apple.mpegurl' || m === 'application/x-mpegurl' || m === 'audio/mpegurl') return 'hls';
    if (m === 'application/dash+xml') return 'dash';
    if (m.startsWith('video/')) return 'video';
    if (m.startsWith('audio/')) return 'audio';
    if (m === 'application/zip' || m === 'application/x-zip-compressed' || m === 'application/x-rar-compressed' ||
        m === 'application/x-7z-compressed' || m === 'application/gzip' || m === 'application/x-tar' ||
        m === 'application/x-msdownload' || m === 'application/vnd.android.package-archive' ||
        m === 'application/x-iso9660-image' || m === 'application/x-apple-diskimage') return 'archive';
    return '';
  }

  /** 嗅探候选分类：URL 扩展名优先，其次 MIME；URL 仅 https。返回 { ok, type, fileName } */
  function classifySniffCandidate(info) {
    const i = info || {};
    const rawUrl = String(i.url || '').trim();
    if (!/^https:\/\//i.test(rawUrl) || rawUrl.length > 4096) return { ok: false, type: '', fileName: '' };
    let u;
    try { u = new URL(rawUrl); } catch { return { ok: false, type: '', fileName: '' }; }
    if (u.username || u.password || isPrivateHostLiteral(u.hostname)) return { ok: false, type: '', fileName: '' };
    const type = sniffTypeFromUrl(rawUrl) || sniffTypeFromMime(i.mime);
    if (!type) return { ok: false, type: '', fileName: '' };
    const fileName = (i.fileName && String(i.fileName).trim()) || fileNameFromUrl(rawUrl);
    return { ok: true, type, fileName: fileName.slice(0, 200) };
  }

  /** 从 Content-Disposition 提取文件名（支持 filename* 与 filename） */
  function parseContentDisposition(v) {
    const s = String(v || '');
    const star = s.match(/filename\*\s*=\s*([^']*)'[^']*'?([^;]+)/i);
    if (star) {
      try { return decodeURIComponent(star[2].trim().replace(/^"|"$/g, '')); } catch { /* fallthrough */ }
    }
    const plain = s.match(/filename\s*=\s*"([^"]+)"/i) || s.match(/filename\s*=\s*([^;]+)/i);
    return plain ? plain[1].trim() : '';
  }

  /** 把 webRequest 的 responseHeaders（数组或对象）归一化为小写键对象 */
  function headersToLowerMap(headers) {
    const out = {};
    if (!headers) return out;
    if (Array.isArray(headers)) {
      for (const h of headers) {
        if (!h || !h.name) continue;
        const k = String(h.name).toLowerCase();
        if (out[k] === undefined) out[k] = h.value === undefined ? '' : String(h.value);
      }
    } else if (typeof headers === 'object') {
      for (const k of Object.keys(headers)) {
        const v = headers[k];
        out[String(k).toLowerCase()] = Array.isArray(v) ? v.join('; ') : String(v === undefined || v === null ? '' : v);
      }
    }
    return out;
  }

  /**
   * Firefox webRequest 接管判断：主框架 200 响应且明显是附件/二进制下载时返回接管信息。
   * detail: { url, statusCode, responseHeaders, tabId }；返回 { take, reason, fileName, size }
   */
  function shouldTakeoverResponse(detail, settings) {
    const d = detail || {};
    const mode = (settings && settings.takeover && settings.takeover.mode) || 'github-only';
    if (mode !== 'all-https') return { take: false, reason: 'mode', fileName: '', size: -1 };
    if (!isTakeoverAllowedNow(settings)) return { take: false, reason: 'inactive', fileName: '', size: -1 };
    if (Number(d.statusCode) !== 200) return { take: false, reason: 'status', fileName: '', size: -1 };
    const rawUrl = String(d.url || '');
    if (!/^https:\/\//i.test(rawUrl)) return { take: false, reason: 'scheme', fileName: '', size: -1 };
    let u;
    try { u = new URL(rawUrl); } catch { return { take: false, reason: 'bad-url', fileName: '', size: -1 }; }
    if (u.username || u.password) return { take: false, reason: 'credentials', fileName: '', size: -1 };
    if (GITHUB_TAKEOVER_HOSTS.includes(u.hostname.toLowerCase())) return { take: false, reason: 'github', fileName: '', size: -1 };
    const st = (settings && settings.takeover) || {};
    if (hostMatchesPatterns(u.hostname, st.excludeHosts)) return { take: false, reason: 'excluded-host', fileName: '', size: -1 };
    if (isPrivateHostLiteral(u.hostname)) return { take: false, reason: 'private-host', fileName: '', size: -1 };
    const h = headersToLowerMap(d.responseHeaders);
    const cd = h['content-disposition'] || '';
    const mime = (h['content-type'] || '').toLowerCase().split(';')[0].trim();
    const isAttachment = /\battachment\b/i.test(cd);
    const binaryMime = /^(application\/octet-stream|application\/zip|application\/x-zip-compressed|application\/x-7z-compressed|application\/x-rar-compressed|application\/gzip|application\/x-tar|application\/x-msdownload|application\/vnd\.android\.package-archive|application\/x-iso9660-image|application\/x-apple-diskimage)$/.test(mime);
    if (!isAttachment && !binaryMime) return { take: false, reason: 'not-attachment', fileName: '', size: -1 };
    const fileName = parseContentDisposition(cd) || fileNameFromUrl(rawUrl);
    const size = Number(h['content-length']);
    const dep = { url: rawUrl, filename: fileName, mime, size: Number.isFinite(size) && size > 0 ? size : -1 };
    const base = shouldTakeoverDownload(dep, settings);
    if (!base.take) return { take: false, reason: base.reason, fileName, size: dep.size };
    return { take: true, reason: '', fileName: String(fileName || '').slice(0, 200), size: dep.size };
  }

  /** 远程清单同步：增 + 删（带迟滞，避免偶发抖动误删）
   *  - current: 现有镜像数组（每项含 base/source/stats…）
   *  - incoming: 最新「成功」清单（[{name,base}] 或 [base字符串]）
   *  - opts: { allowDelete, maxAdd, deleteAfterMs, offlineGapMs }
   *  - missing: { host: {since,last} }（传入上次的，返回更新后的副本）
   *  删除策略：仅 source=remote；source=builtin / source=user 永不因缺失删除。
   *  连续缺失未满 deleteAfterMs → 保留并记录时间；满后移除（离线间隔过大则重新计时）。
   */
  function syncMirrors(current, incoming, opts, now, missing) {
    const o = opts || {};
    const allowDelete = o.allowDelete !== false;
    const deleteAfter = o.deleteAfterMs || 24 * 3600 * 1000;
    const offlineGap = o.offlineGapMs || 48 * 3600 * 1000;   // 相邻两次「缺失观测」间隔超过此值 → 视为离线，重新计时
    const t = typeof now === 'number' ? now : Date.now();
    const miss = Object.assign({}, missing || {});
    const list = (current || []).map(m => Object.assign({}, m));
    const byHost = new Map();
    list.forEach(m => { const h = hostOf(m.base); if (h) byHost.set(h, m); });

    const maxAdd = Number.isFinite(o.maxAdd) ? o.maxAdd : 60;
    const maxTotal = Number.isFinite(o.maxTotal) ? Math.max(0, o.maxTotal) : MAX_MIRRORS_TOTAL;

    // 1) 存在集合：用「全部」incoming（不截断）——避免「列表被截断 → 误判缺失 → 误删」
    const incomingHosts = new Set();
    const inc = Array.isArray(incoming) ? incoming : [];
    inc.forEach(item => {
      const base = normalizeBase(typeof item === 'string' ? item : (item && item.base));
      if (base) { const h = hostOf(base); if (h) incomingHosts.add(h); }
    });

    // 1.5) 空清单保护：一次坏响应/空数组不能等于「所有镜像都挂了」。
    //      否则 24h 后会把本地所有 source=remote 的镜像静默删光（远端异常 → 本地删数据）。
    //      本轮不做任何增删判定，并把缺失记录清空，等下一份非空清单重新计时。
    if (!incomingHosts.size) return { list, added: 0, removed: 0, missing: {} };

    // 2) 新增最多 maxAdd 条，且总量不超过 maxTotal（已有超限列表不再新增，也不强制删）
    let added = 0;
    for (const item of inc) {
      if (added >= maxAdd || list.length >= maxTotal) break;
      const base = normalizeBase(typeof item === 'string' ? item : (item && item.base));
      if (!base) continue;
      const h = hostOf(base);
      if (!h || byHost.has(h)) continue;
      const nm = {
        id: uniqueMirrorId(list, base),
        name: String((item && item.name) || h).slice(0, 64),
        base,
        enabled: true,
        source: 'remote',
        note: String((item && item.note) || '').slice(0, 160),
        capabilities: normalizeCapabilities(item && item.capabilities),
        healthy: true,
        permitted: false,
        // lastError 留空：未授权由 permitted 表达（状态列显示「需授权」），
        // 以前这里写「未授权」，会在已授权的行上留下一条误导性的红字
        stats: { kbps: 0, ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        rawStats: { ttfb: 0, failures: 0, lastProbe: 0, lastError: '' },
        score: 0,
      };
      list.push(nm);
      byHost.set(h, nm);
      added++;
    }

    // 3) 删除：只删「显式 source=remote」且当前缺失的。
    //    source 缺失/未知一律按受保护处理（删除不可逆，默认值必须偏保守）。
    let removed = 0;
    const kept = [];
    const normMiss = rec => {
      if (rec == null) return null;
      if (typeof rec === 'number') return { since: rec, last: rec };
      const since = typeof rec.since === 'number' ? rec.since : rec.last;
      const last = typeof rec.last === 'number' ? rec.last : rec.since;
      return (since == null || last == null) ? null : { since, last };
    };
    for (const m of list) {
      const h = hostOf(m.base);
      if (incomingHosts.has(h)) { delete miss[h]; kept.push(m); continue; }
      const deletable = m.source === 'remote';   // 内置(builtin)与手动(user)永不因缺失删除
      if (!allowDelete || !deletable) { delete miss[h]; kept.push(m); continue; }
      const rec = normMiss(miss[h]);
      if (!rec) { miss[h] = { since: t, last: t }; kept.push(m); continue; }
      // 间隔过大（关机/离线）或记录来自未来（时钟被改过）→ 重新计时，不删
      if (t < rec.since || t - rec.last > offlineGap) { miss[h] = { since: t, last: t }; kept.push(m); continue; }
      rec.last = t; miss[h] = rec;
      if (t - rec.since >= deleteAfter) { removed++; delete miss[h]; continue; }
      kept.push(m);
    }

    // 4) 收尾：清掉已经没有对应镜像的缺失记录，避免 storage 里留无主 key
    const live = new Set();
    kept.forEach(m => { const h = hostOf(m.base); if (h) live.add(h); });
    Object.keys(miss).forEach(h => { if (!live.has(h)) delete miss[h]; });

    return { list: kept, added, removed, missing: miss };
  }

  return {
    DEFAULT_SETTINGS,
    RELEASE_REGEX,
    CODELOAD_REGEX,
    RAW_REGEXES,
    RAW_PROBE_URL,
    TEST_ASSET,
    PROBE_MIN_BYTES,
    normalizeBase,
    normalizeGitHubUrl,
    hostOf,
    originPattern,
    idFromBase,
    uniqueMirrorId,
    mirrorKey,
    parseRemoteListUrl,
    canonicalizeJson,
    listSigningPayload,
    verifyListSignature,
    LIST_SIGNING_ALG,
    LIST_SIGNING_KEY_ID,
    LIST_SIGNING_PUBLIC_JWK,
    MAX_MIRRORS_TOTAL,
    MAX_REMOTE_LIST_ITEMS,
    MIRROR_CAPABILITIES,
    DEFAULT_MIRROR_CAPABILITIES,
    normalizeCapabilities,
    mirrorSupports,
    buildMirrorUrl,
    privateRepoRuleId,
    buildPrivateRepoAllowRule,
    parseHHMM,
    isWithinWindow,
    buildRules,
    chooseMirrors,
    pickRawMirrors,
    pickProbeTargets,
    applyRegexSubstitution,
    scoreMirrors,
    syncMirrors,
    evaluateProbe,
    fingerprintRules,
    classifyRawStatus,
    pushRawSample,
    shouldReprobe,
    isValidSha256,
    stripSha256Prefix,
    formatKbps,
    formatMs,
    relativeTime,
    versionParts,
    versionLt,
    parseReleaseUrl,
    fileNameFromUrl,
    extOfUrl,
    extOfName,
    hostMatchesPatterns,
    isPrivateHostLiteral,
    isTakeoverAllowedNow,
    shouldTakeoverDownload,
    sanitizeDispatchHeaders,
    sniffTypeFromUrl,
    sniffTypeFromMime,
    classifySniffCandidate,
    parseContentDisposition,
    headersToLowerMap,
    shouldTakeoverResponse,
  };
});
