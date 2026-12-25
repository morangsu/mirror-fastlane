/* 镜像快车道 - 哈希校验页 */
'use strict';

const ext = (typeof browser !== 'undefined' && browser.runtime) ? browser : chrome;
const dbg = (area, msg, data) => { if (typeof DBG !== 'undefined') DBG.log(area, msg, data); };
const $ = id => document.getElementById(id);

let expected = '';
let actual = '';
let dirHandle = null;
let fileHandle = null;
const FILE_KEY = 'outboxFile';
let lastResults = [];
let pollTimer = null;

/* ------------------------------ 期望哈希 ------------------------------ */

async function ensureApiPermission() {
  const origins = ['https://api.github.com/*'];
  let ok = false;
  try {
    // 不要先 contains 再 request：Firefox 只要在 request 之前 await 过，用户手势就丢了；
    // 已授予时 request 会立即返回 true 且不弹窗，省掉预检没有副作用
    ok = await ext.permissions.request({ origins });
  } catch (e) {
    dbg('perm', '校验页 api.github.com 授权异常', String(e && e.message ? e.message : e));
  }
  dbg('perm', '校验页 api.github.com 权限', { granted: ok });
  return ok;
}

async function getToken() {
  const s = await ext.runtime.sendMessage({ type: 'get-state' });
  const on = s && s.settings && s.settings.hash && s.settings.hash.enabled;
  if (!on) return { enabled: false, token: '' };
  return { enabled: true, token: (s.settings.token || '').trim() };
}

$('fetchExpect').addEventListener('click', async () => {
  // 同步检查地址后再申请权限：permissions.request 必须是点击回调里的第一个 await，
  // 否则 Firefox 会丢手势、不弹授权框（与设置页的问题同源）
  const raw = $('releaseUrl').value.trim();
  if (!raw) return setExpectHint('请先填地址', true);
  if (!(await ensureApiPermission())) return setExpectHint('未获得 api.github.com 访问授权', true);
  // 允许直接粘贴下载项里显示的镜像地址，先还原成 GitHub 官方直链
  const url = MFL.normalizeGitHubUrl(raw);
  dbg('ui', '校验页 → 取哈希', { url, restored: url !== raw });
  $('fetchExpect').disabled = true;
  setExpectHint('正在取…');
  try {
    const { enabled, token } = await getToken();
    dbg('verify', '哈希开关/Token', { enabled, hasToken: !!token });
    if (!enabled) throw new Error('请先在设置页开启「哈希校验」');
    const r = await GHH.resolveExpected(url, token, MFL);
    expected = r.hash;
    $('expectHash').value = expected;
    $('expectName').textContent = r.name || '—';
    $('expectSource').textContent = r.source;
    $('expectInfo').style.display = 'grid';
    dbg('verify', '取到期望哈希', { hash: expected, name: r.name, source: r.source });

    // 顺带登记一次校验任务。下载器会把下载完全接走，浏览器既没有
    // 页面点击事件、也没有 downloads 事件，扩展无从感知；但只要在这里填过
    // 地址，本地脚本就能按文件名把落盘文件（含 foo_2.zip 这类副本）对回来。
    const reg = await send('hash-task', {
      url,
      name: r.name || MFL.fileNameFromUrl(url) || '',
      expected: r.hash,
      source: r.source || '',
      sourceKind: r.sourceKind || '',
      repo: r.repo || '', tag: r.tag || '',
      assetId: r.assetId || 0, size: r.size || 0,
    });
    dbg('verify', '登记自动校验任务', {
      ok: !!(reg && reg.ok), name: r.name, reason: reg && (reg.reason || reg.error),
    });
    const tail = url !== raw ? '（镜像地址已还原为官方直链）' : '';
    setExpectHint((reg && reg.ok ? '已取得期望哈希，并已登记自动校验' : '已取得期望哈希（任务登记失败）') + tail, !(reg && reg.ok));
    compare();
  } catch (e) {
    dbg('verify', '取哈希失败', String(e && e.message ? e.message : e));
    setExpectHint('失败：' + (e && e.message ? e.message : e), true);
  } finally {
    $('fetchExpect').disabled = false;
  }
});

$('expectHash').addEventListener('input', () => {
  const v = MFL.stripSha256Prefix($('expectHash').value);
  expected = MFL.isValidSha256(v) ? v : '';
  compare();
});

function setExpectHint(msg, bad) {
  const el = $('expectHint');
  el.textContent = msg;
  el.style.color = bad ? '#cf222e' : '';
}

/* ------------------------------ 本地文件 ------------------------------ */

$('fileInput').addEventListener('change', async ev => {
  const file = ev.target.files && ev.target.files[0];
  if (!file) return;
  dbg('verify', '选择本地文件', { name: file.name, size: file.size });
  actual = '';
  $('actualName').textContent = file.name;
  $('actualSize').textContent = (file.size / 1048576).toFixed(2) + ' MB';
  $('fileInfo').style.display = 'grid';
  $('actualHash').textContent = '计算中…';
  const prog = $('prog');
  prog.style.display = 'block';
  prog.value = 0;
  try {
    actual = await SHA256.hashFile(file, (done, total) => {
      prog.value = total ? Math.round((done / total) * 100) : 0;
    });
    $('actualHash').textContent = actual;
    dbg('verify', '本地哈希算完', { hash: actual, verdict: expected ? (expected === actual ? '一致' : '不一致') : '无期望值' });
  } catch (e) {
    dbg('verify', '本地哈希计算失败', String(e && e.message ? e.message : e));
    $('actualHash').textContent = '计算失败：' + (e && e.message ? e.message : e);
  } finally {
    prog.style.display = 'none';
  }
  compare();
});

function compare() {
  const v = $('verdict');
  if (!expected) { v.className = 'verdict'; v.textContent = ''; return; }
  if (!actual) {
    v.className = 'verdict unknown';
    v.textContent = '已取得期望哈希，等待选择本地文件';
    return;
  }
  if (expected === actual) {
    v.className = 'verdict ok';
    v.textContent = '哈希一致，文件完整';
  } else {
    v.className = 'verdict bad';
    v.textContent = '哈希不一致！文件可能损坏或被篡改，建议重新下载';
  }
}

/* ------------------------------ 后台状态 ------------------------------ */

async function send(type, extra) {
  try {
    return await ext.runtime.sendMessage(Object.assign({ type }, extra || {}));
  } catch (e) {
    return { ok: false, error: String(e && e.message ? e.message : e) };
  }
}

let lastTaskStamp = null;   // 8 秒轮询一次，只在任务状态真的变了才记日志

async function refreshState() {
  const st = await send('hash-state');
  if (!st || st.ok === false) return;
  const stamp = st.lastTask ? String(st.lastTask.at) + ':' + st.lastTask.name : 'none';
  if (stamp !== lastTaskStamp) {
    lastTaskStamp = stamp;
    dbg('verify', '后台任务状态变化', { intents: st.intents || 0, lastTask: st.lastTask || null });
  }

  const task = st.lastTask;
  if (task && task.at) {
    $('autoState').textContent = '最近接管：' + task.name;
    $('autoScan').textContent = MFL.relativeTime(task.at) + `，共 ${st.intents || 0} 条下载记录`;
  } else {
    $('autoState').textContent = '暂无接管记录';
    $('autoScan').textContent = `${st.intents || 0} 条下载记录`;
  }
}

/* ------------------------------ outbox ------------------------------ */

// 可信度标签：告诉用户这次"通过"到底是回源核对过的，还是只信了扩展传入的期望值
const TRUST_META = {
  pass: { text: '已回源复核', cls: 'tag ok', tip: '本机服务重新问了 api.github.com，官方摘要与期望哈希一致' },
  'pass-unverified': { text: '未复核', cls: 'tag warn', tip: '没能回源核对，只信了扩展传入的期望哈希' },
  conflict: { text: '来源冲突', cls: 'tag fail', tip: '期望哈希与 GitHub API 不一致，文件可能被改过' },
  fail: { text: '哈希不符', cls: 'tag fail', tip: '本地文件哈希与期望值不一致，文件可能损坏或被篡改' },
  none: { text: '仅本地值', cls: 'tag muted', tip: '没拿到官方哈希，只算了本地值' },
};

function makeTrustBadge(trust) {
  const m = TRUST_META[trust];
  if (!m) return null;
  const s = document.createElement('span');
  s.className = m.cls;
  s.textContent = m.text;
  s.title = m.tip;
  s.style.marginLeft = '6px';
  return s;
}

function renderResults(list) {
  const wrap = $('resultWrap');
  const body = $('resultBody');
  body.textContent = '';
  if (!list.length) { wrap.style.display = 'none'; return; }
  wrap.style.display = 'block';

  for (const e of list) {
    const tr = document.createElement('tr');

    const tdName = document.createElement('td');
    const code = document.createElement('code');
    code.textContent = e.name;
    tdName.appendChild(code);
    const badge = makeTrustBadge(e.trust);
    if (badge) tdName.appendChild(badge);
    const p = document.createElement('div');
    p.style.color = 'var(--muted)';
    p.style.fontSize = '11px';
    p.textContent = e.path;
    tdName.appendChild(p);
    tr.appendChild(tdName);

    const tdHash = document.createElement('td');
    const hc = document.createElement('code');
    hc.textContent = e.hash ? e.hash.slice(0, 12) + '…' : '—';
    hc.style.fontSize = '11px';
    tdHash.appendChild(hc);
    tr.appendChild(tdHash);

    const tdTime = document.createElement('td');
    tdTime.textContent = MFL.relativeTime(e.ts);
    tr.appendChild(tdTime);

    const tdAct = document.createElement('td');
    if (e.hash) {
      const btn = document.createElement('button');
      btn.dataset.hash = e.hash;
      btn.dataset.name = e.name;
      btn.textContent = '比对';
      tdAct.appendChild(btn);
    }
    tr.appendChild(tdAct);

    body.appendChild(tr);
  }
  lastResults = list;
}

async function loadHistory() {
  const st = await send('hash-state');
  const rows = Array.isArray(st && st.recent) ? st.recent : [];
  renderResults(rows.map(r => Object.assign({}, r, {
    path: r.path || r.name || '', name: r.name || '',
    status: r.status || 'ok', trust: r.trust || '', hash: r.hash || '', ts: r.ts || 0,
  })));
}

/* ------------------------------ 历史操作 ------------------------------ */

let hintNodes = null;

function toast(msg) {
  const el = $('autoHint');
  if (!el) return;
  if (!hintNodes) hintNodes = Array.from(el.childNodes).map(n => n.cloneNode(true));
  el.textContent = msg;
  clearTimeout(el._t);
  el._t = setTimeout(() => {
    el.replaceChildren(...hintNodes.map(n => n.cloneNode(true)));
  }, 5000);
}

$('reloadOutbox').addEventListener('click', async () => {
  dbg('ui', '校验页 → 刷新历史');
  await loadHistory();
  toast('已刷新本机校验历史');
});

$('forgetDir').addEventListener('click', async () => {
  dbg('ui', '校验页 → 清空历史');
  if (!confirm('清空扩展里保存的校验历史？本机服务的记录不会删除。')) return;
  await send('hash-forget');
  renderResults([]);
  toast('已清空历史');
});

$('resultBody').addEventListener('click', ev => {
  const b = ev.target.closest('button[data-hash]');
  if (!b) return;
  dbg('ui', '校验页 → 比对历史记录', { name: b.dataset.name });
  if (!expected) return setExpectHint('请先取得或填写期望哈希', true);
  const v = $('verdict');
  if (b.dataset.hash === expected) {
    v.className = 'verdict ok';
    v.textContent = '脚本记录的哈希与期望值一致（' + b.dataset.name + '）';
  } else {
    v.className = 'verdict bad';
    v.textContent = '脚本记录的哈希与期望值不一致（' + b.dataset.name + '）';
  }
});

/* --------------------------------- 启动 -------------------------------- */

(async () => {
  dbg('ui', '校验页已打开');
  await refreshState();
  await loadHistory();
  pollTimer = setInterval(() => {
    if (document.visibilityState !== 'visible') return;
    refreshState().catch(() => {});
    loadHistory().catch(() => {});
  }, 8000);
})();
