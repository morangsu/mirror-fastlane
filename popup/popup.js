/* 镜像快车道 - 弹窗 */
'use strict';

const ext = (typeof browser !== 'undefined' && browser.runtime) ? browser : chrome;
const dbg = (area, msg, data) => { if (typeof DBG !== 'undefined') DBG.log(area, msg, data); };

const $ = id => document.getElementById(id);

function dotClass(s) {
  if (!s.settings.enabled) return 'dot off';
  if (!s.inWindow) return 'dot warn';
  if (!s.ruleInfo || !s.ruleInfo.count) return 'dot warn';
  return 'dot on';
}

function renderVerify(h, direct) {
  const el = $('verify');
  // 以实时 /status 为准：服务停了/密钥错了立刻反映，不靠上次轮询留下的缓存
  if (!direct || direct.ready !== true) {
    el.textContent = !direct ? '本机服务未连接'
      : direct.authError ? '本机服务密钥不匹配'
      : direct.needsSecret ? '本机服务未配置密钥'
      : '本机服务未就绪';
    el.className = 'val muted';
    return;
  }
  const st = h && h.verifyStatus;
  const lt = h && h.lastTask;
  if (lt && lt.at && (!st || st.ts < lt.at - 60000)) {
    el.textContent = '等待本次校验…';
    el.className = 'val warn';
    return;
  }
  if (!st) {
    el.textContent = '暂无记录';
    el.className = 'val muted';
    return;
  }
  el.textContent = st.label + ' · ' + MFL.relativeTime(st.ts);
  el.className = 'val ' + (st.tone === 'ok' ? 'ok' : st.tone === 'fail' ? 'fail' : 'warn');
}

function render(s, h, direct) {
  $('dot').className = dotClass(s);
  $('best').textContent = (s.ruleInfo && s.ruleInfo.best)
    ? s.ruleInfo.best.name + ' · ' + MFL.formatKbps(bestKbps(s))
    : '未启用';
  $('rules').textContent = String((s.ruleInfo && s.ruleInfo.count) || 0);
  $('probe').textContent = MFL.relativeTime(s.lastProbe);
  renderVerify(h, direct);

  const enabled = !!s.settings.enabled;
  $('enabled').checked = enabled;

  const hints = [];
  if (direct && direct.updateAvailable && direct.latestVersion) {
    hints.push('发现新版本 v' + direct.latestVersion + '，去设置页查看更新说明');
  }
  if (!s.inWindow) hints.push('当前不在生效时段：' + s.settings.activeWindow.start + '–' + s.settings.activeWindow.end);
  const noPerm = s.mirrors.filter(m => m.enabled && !m.permitted).length;
  if (noPerm) hints.push(noPerm + ' 个镜像尚未授权访问，去设置页授权');
  if (!s.mirrors.some(m => m.enabled && m.healthy)) hints.push('没有可用镜像，下载将走主站');
  if (s.settings.probeMode === 'ondemand') hints.push('探测模式：仅按需（打开 GitHub 页面时）');
  if (direct && direct.ready !== true) hints.push('本机 Mirror Fastlane 服务未就绪，下载将走浏览器原生方式');
  else if (h && h.verifyStatus && (h.verifyStatus.trust === 'fail' || h.verifyStatus.trust === 'conflict')
    && (!h.lastTask || !h.lastTask.at || h.verifyStatus.ts >= h.lastTask.at - 60000)) {
    hints.push('校验未通过，建议点「换镜像」后重新下载');
  }
  $('hint').textContent = hints.join('；');
}

function bestKbps(s) {
  const base = s.ruleInfo && s.ruleInfo.best && s.ruleInfo.best.base;
  // 按 host 找，不用名字：用户可能给镜像改了名，也可能两个镜像同名
  const m = base ? s.mirrors.find(x => MFL.hostOf(x.base) === MFL.hostOf(base)) : null;
  return m && m.stats ? m.stats.kbps : 0;
}

let lastState = null;
async function refresh() {
  const [s, h, d] = await Promise.all([
    ext.runtime.sendMessage({ type: 'get-state' }),
    ext.runtime.sendMessage({ type: 'hash-state' }).catch(() => null),
    ext.runtime.sendMessage({ type: 'direct-status', force: true }).catch(() => null),
  ]);
  if (s && s.settings) { lastState = s; render(s, h, d); }
  // 打开弹窗顺带触发一次结果拉取，避免校验完成后要等最多 1 分钟的闹钟
  try {
    const p = await ext.runtime.sendMessage({ type: 'poll-outbox' });
    if (p && p.ok) {
      const [h2, d2] = await Promise.all([
        p.hashState ? Promise.resolve(p.hashState) : ext.runtime.sendMessage({ type: 'hash-state' }).catch(() => null),
        ext.runtime.sendMessage({ type: 'direct-status', force: true }).catch(() => null),
      ]);
      if (lastState) render(lastState, h2, d2);
    }
  } catch { /* 本机服务不可用时保持上面的未连接状态 */ }
}

$('enabled').addEventListener('change', async e => {
  dbg('ui', '弹窗 → 总开关', { checked: e.target.checked });
  await ext.runtime.sendMessage({ type: 'save-settings', patch: { enabled: e.target.checked } });
  refresh();
});

$('open').addEventListener('click', () => {
  dbg('ui', '弹窗 → 打开设置');
  ext.runtime.openOptionsPage();
});

$('probeNow').addEventListener('click', async () => {
  dbg('ui', '弹窗 → 立即测速');
  $('probeNow').disabled = true;
  $('probeNow').textContent = '测速中…';
  try {
    const r = await ext.runtime.sendMessage({ type: 'probe-all' });
    dbg('ui', '弹窗 → 测速结果', { probed: r && r.probed, rules: r && r.rules && r.rules.count });
  } catch (e) {
    dbg('ui', '弹窗 → 测速失败', String(e && e.message ? e.message : e));
  }
  $('probeNow').disabled = false;
  $('probeNow').textContent = '立即测速';
  refresh();
});

// 下载失败时手动把当前镜像降权，chooseMirrors 会立刻选下一个健康的
$('switchMirror').addEventListener('click', async () => {
  const btn = $('switchMirror');
  btn.disabled = true;
  try {
    const r = await ext.runtime.sendMessage({ type: 'switch-mirror' });
    if (r && r.ok) {
      $('hint').textContent = '已从 ' + r.from + ' 换到 ' + (r.to || '主站');
    } else {
      $('hint').textContent = r && r.reason === 'no-alternative'
        ? '只剩一个可用镜像，没有可换的'
        : '没有可切换的镜像';
    }
  } catch (e) {
    $('hint').textContent = '切换失败：' + String(e && e.message ? e.message : e);
  }
  btn.disabled = false;
  refresh();
});

dbg('ui', '弹窗已打开');
refresh();
