/* 镜像快车道 - 哈希校验页 */
'use strict';

const ext = (typeof browser !== 'undefined' && browser.runtime) ? browser : chrome;
const dbg = (area, msg, data) => { if (typeof DBG !== 'undefined') DBG.log(area, msg, data); };
const $ = id => document.getElementById(id);

let expected = '';
let actual = '';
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

    // 直连模式下不再登记任务文件：用户点击下载链接时，内容脚本会把期望哈希送到本机服务
    const tail = url !== raw ? '（镜像地址已还原为官方直链）' : '';
    setExpectHint('已取得期望哈希；点击下载链接时由本机服务自动校验' + tail, false);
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
  error: { text: '未能校验', cls: 'tag warn', tip: '下载完成但未找到或无法读取落盘文件；稍后重试后会继续校验' },
  'download-fail': { text: '下载失败', cls: 'tag fail', tip: 'Gopeed 报告本次下载未完成，未做哈希校验' },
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
    // 下载失败的行 trust 为空，按 status=fail 兜底成“下载失败”标签，避免只剩文件名和时间
    const badgeTrust = e.trust || (e.status === 'fail' ? 'download-fail' : '');
    const badge = makeTrustBadge(badgeTrust);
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
}

async function loadHistory(preloaded) {
  const st = preloaded || await send('hash-state');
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
  // 手动刷新时先把本机结果拉回来，而不是只看扩展里的旧缓存
  await send('poll-outbox');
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
    v.textContent = '本机记录的哈希与期望值一致（' + b.dataset.name + '）';
  } else {
    v.className = 'verdict bad';
    v.textContent = '本机记录的哈希与期望值不一致（' + b.dataset.name + '）';
  }
});

/* --------------------------------- 启动 -------------------------------- */

(async () => {
  dbg('ui', '校验页已打开');
  const tick = async () => {
    // 主动催一次结果回流，打开页面就能看到，不用等后台 1 分钟闹钟
    const p = await send('poll-outbox');
    await refreshState();
    await loadHistory(p && p.hashState);
  };
  await tick();
  let busy = false;
  pollTimer = setInterval(async () => {
    if (document.visibilityState !== 'visible' || busy) return;
    busy = true;
    try { await tick(); } finally { busy = false; }
  }, 8000);
})();
