// Gopeed Webhook 本地监听：失败闭环 + 隐藏调度哈希校验（全程零弹窗）
//
// 设计边界：
//   - 只处理 GitHub 来源的下载（与浏览器扩展的接管范围一致），普通下载不打扰；
//   - DOWNLOAD_ERROR 写一行 "<完整路径>||fail|<毫秒时间戳>"，现有扩展 parseOutboxLine
//     直接识别为「下载失败」，popup 显示 + 浏览器通知 + 15 分钟看门狗退休；
//   - DOWNLOAD_DONE 用 windowsHide:true 隐藏调用 hash-hook.ps1 完成 SHA-256 + 回源复核，
//     可关闭 Gopeed「脚本执行」，消除每次下载闪一下的命令框；
//   - 顺带把 meta.req.url 映射回内置镜像，记录真实失败次数（不自动降权）。
//
// 用法：node tools/webhook-listener.mjs [--port 19317] [--download-dir "..."] [--hook "..."]
// 仅绑定 127.0.0.1，零依赖。

import http from 'node:http';
import fs from 'node:fs';
import path from 'node:path';
import os from 'node:os';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';

const HERE = path.dirname(fileURLToPath(import.meta.url));
const KEEP_DAYS = 7;
const MAX_OUTBOX_LINES = 200;
const MAX_BODY = 1024 * 1024;
const MAX_RECENT = 50;
const MAX_ERROR_IDS = 200;
const GITHUB_ORIGIN = /^https?:\/\/(?:[^/]+\.)?(?:github\.com|githubusercontent\.com)(?:\/|$)/i;

/* ------------------------------ 纯逻辑 ------------------------------ */

function hostOf(url) {
  try { return new URL(String(url || '')).hostname.toLowerCase(); }
  catch { return ''; }
}

function isGitHubOrigin(rawUrl, mirrorHosts) {
  const s = String(rawUrl || '');
  if (!s) return false;
  return GITHUB_ORIGIN.test(s) || mirrorHosts.has(hostOf(s));
}

function parseEvent(raw) {
  let j;
  try { j = typeof raw === 'string' ? JSON.parse(raw) : raw; }
  catch { return null; }
  if (!j || typeof j !== 'object') return null;
  const event = String(j.event || '');
  if (!['DOWNLOAD_DONE', 'DOWNLOAD_ERROR', 'DOWNLOAD_PAUSE'].includes(event)) return null;
  const task = j.payload && j.payload.task ? j.payload.task : null;
  if (!task || typeof task !== 'object') return null;
  return { event, task, time: Number(j.time) || Date.now() };
}

function resolveOutboxPath(downloadDir, explicit) {
  if (explicit) return explicit;
  if (!downloadDir) return '';
  return path.join(downloadDir, '_mfl-tasks', 'outbox.txt');
}

function taskFilePath(task) {
  const opts = (task && task.meta && task.meta.opts) || {};
  const res = (task && task.meta && task.meta.res) || {};
  const dir = String(opts.path || '').trim();
  const name = String(opts.name || task.name || (res.files && res.files[0] && res.files[0].name) || '').trim();
  if (!dir || !name) return '';
  return path.join(dir, name).replace(/\|/g, '_');
}

function buildFailLine(task, now) {
  const filePath = taskFilePath(task);
  if (!filePath) return null;
  return filePath + '||fail|' + (Number(now) || Date.now());
}

function loadMirrorHosts(file) {
  const set = new Set();
  try {
    const list = JSON.parse(fs.readFileSync(file, 'utf8')).mirrors || [];
    for (const m of list) { const h = hostOf(m.base || m.url); if (h) set.add(h); }
  } catch {}
  return set;
}

function emptyState() {
  return { updatedAt: 0, mirrors: {}, recent: [], errorIds: [], doneIds: [] };
}

/** 处理一条解析后的事件；返回 { handled, line, host, reason } */
function applyEvent(state, raw, opts) {
  const ev = parseEvent(raw);
  if (!ev) return { handled: false, reason: 'bad-payload' };
  const { event, task, time } = ev;
  if (event === 'DOWNLOAD_PAUSE') return { handled: false, reason: 'pause' };

  const req = (task.meta && task.meta.req) || {};
  const rawUrl = String(req.rawUrl || '');
  const url = String(req.url || rawUrl);
  const host = hostOf(url);
  const mirrorHosts = opts.mirrorHosts || new Set();
  if (!isGitHubOrigin(rawUrl, mirrorHosts) && !isGitHubOrigin(url, mirrorHosts)) {
    return { handled: false, reason: 'not-github' };
  }

  const st = state && typeof state === 'object' ? state : emptyState();
  st.mirrors = st.mirrors || {};
  st.recent = Array.isArray(st.recent) ? st.recent : [];
  st.errorIds = Array.isArray(st.errorIds) ? st.errorIds : [];
  st.doneIds = Array.isArray(st.doneIds) ? st.doneIds : [];
  const id = String(task.id || '');
  const name = String((task.meta && task.meta.opts && task.meta.opts.name) || task.name || '');

  if (event === 'DOWNLOAD_DONE') {
    if (id && st.doneIds.includes(id)) {
      return { handled: false, event, host, reason: 'duplicate' };
    }
    if (mirrorHosts.has(host)) {
      const m = st.mirrors[host] || { failures: 0, lastAt: 0, lastName: '', lastUrl: '' };
      m.failures = 0;
      m.lastSuccessAt = time;
      st.mirrors[host] = m;
    }
    const filePath = taskFilePath(task);
    if (filePath && typeof opts.onDone === 'function') opts.onDone({ filePath, task, time });
    if (id) {
      st.doneIds.push(id);
      if (st.doneIds.length > MAX_ERROR_IDS) st.doneIds = st.doneIds.slice(-MAX_ERROR_IDS);
    }
    st.recent.unshift({ ts: time, event, name, host, url });
    st.recent = st.recent.slice(0, MAX_RECENT);
    st.updatedAt = time;
    return { handled: true, event, host, reason: filePath ? 'done' : 'done-no-path' };
  }

  // DOWNLOAD_ERROR
  if (id && st.errorIds.includes(id)) {
    return { handled: false, event, host, reason: 'duplicate' };
  }
  const line = buildFailLine(task, time);
  if (line && typeof opts.emit === 'function') opts.emit(line);
  if (id) {
    st.errorIds.push(id);
    if (st.errorIds.length > MAX_ERROR_IDS) st.errorIds = st.errorIds.slice(-MAX_ERROR_IDS);
  }
  if (mirrorHosts.has(host)) {
    const m = st.mirrors[host] || { failures: 0, lastAt: 0, lastName: '', lastUrl: '' };
    m.failures = (m.failures || 0) + 1;
    m.lastAt = time;
    m.lastName = name;
    m.lastUrl = url;
    st.mirrors[host] = m;
  }
  st.recent.unshift({ ts: time, event, name, host, url });
  st.recent = st.recent.slice(0, MAX_RECENT);
  st.updatedAt = time;
  return { handled: true, event, host, line, reason: line ? 'written' : 'no-path' };
}

/* ------------------------------ 文件 IO ------------------------------ */

function appendOutboxLine(outbox, line) {
  if (!outbox || !line) return false;
  const dir = path.dirname(outbox);
  try { fs.mkdirSync(dir, { recursive: true }); } catch {}
  for (let i = 0; i < 6; i++) {
    try {
      fs.appendFileSync(outbox, line + '\n', { encoding: 'utf8', flag: 'a' });
      trimOutbox(outbox);
      return true;
    } catch { /* 短时重试，与 hash-hook.ps1 一致 */ }
  }
  return false;
}

function trimOutbox(outbox) {
  try {
    const lines = fs.readFileSync(outbox, 'utf8').split(/\r?\n/).filter(Boolean);
    const cut = Date.now() - KEEP_DAYS * 86400000;
    const kept = lines.filter(l => {
      const p = l.split('|');
      const ts = Number(p[3]);
      return !ts || ts >= cut;
    });
    const out = kept.length > MAX_OUTBOX_LINES ? kept.slice(-MAX_OUTBOX_LINES) : kept;
    if (out.length !== lines.length) {
      fs.writeFileSync(outbox, out.join('\n') + '\n', 'utf8');
    }
  } catch {}
}

function loadState(file) {
  try { return JSON.parse(fs.readFileSync(file, 'utf8')); }
  catch { return emptyState(); }
}

function saveState(file, state) {
  try {
    const tmp = file + '.tmp';
    fs.writeFileSync(tmp, JSON.stringify(state, null, 2) + '\n', 'utf8');
    fs.renameSync(tmp, file);
  } catch {}
}

function appendLog(file, msg) {
  const line = '[' + new Date().toISOString() + '] ' + msg;
  try {
    fs.appendFileSync(file, line + '\n', 'utf8');
    const lines = fs.readFileSync(file, 'utf8').split(/\r?\n/).filter(Boolean);
    if (lines.length > 200) fs.writeFileSync(file, lines.slice(-200).join('\n') + '\n', 'utf8');
  } catch {}
  console.log(line);
}

/* --------------------------- 环境自动探测 --------------------------- */

function parseConfigObject(txt, marker) {
  const starts = [];
  let pos = 0;
  while ((pos = txt.indexOf(marker, pos)) >= 0) { starts.push(pos); pos += marker.length; }
  for (let k = starts.length - 1; k >= 0; k--) {
    const i = starts[k];
    let depth = 0, inStr = false, esc = false, end = -1;
    for (let p = i; p < txt.length; p++) {
      const c = txt[p];
      if (inStr) {
        if (esc) esc = false;
        else if (c === '\\') esc = true;
        else if (c === '"') inStr = false;
      } else {
        if (c === '"') inStr = true;
        else if (c === '{') depth++;
        else if (c === '}') { depth--; if (depth === 0) { end = p + 1; break; } }
      }
    }
    if (end > 0) {
      try { return JSON.parse(txt.slice(i, end)); }
      catch { /* 试上一个匹配 */ }
    }
  }
  return null;
}

function downloadDirFromConfigText(txt) {
  const obj = parseConfigObject(txt, '{"downloadDir"');
  if (obj && obj.downloadDir) return String(obj.downloadDir).trim().replace(/^"|"$/g, '');
  const m = txt.match(/"downloadDir"\s*:\s*"((?:[^"\\]|\\.)*)"/);
  if (m) {
    try { return JSON.parse('"' + m[1] + '"'); } catch { return m[1]; }
  }
  return '';
}

function discoverDownloadDir() {
  const cands = [
    path.join(process.env.APPDATA || '', 'Gopeed', 'gopeed.json'),
    path.join(process.env.LOCALAPPDATA || '', 'Gopeed', 'gopeed.json'),
    path.join(os.homedir(), '.gopeed', 'gopeed.json'),
    path.join(os.homedir(), '.gopeed', 'storage', 'gopeed.db'),
    'D:/scoop/persist/gopeed/storage/gopeed.db',
    'D:/scoop/apps/gopeed/current/storage/gopeed.db',
  ];
  for (const p of cands) {
    try {
      const d = downloadDirFromConfigText(fs.readFileSync(p, 'utf8'));
      if (d && fs.existsSync(d)) return d;
    } catch {}
  }
  return path.join(os.homedir(), 'Downloads');
}

function argValue(name, fallback) {
  const i = process.argv.indexOf(name);
  return i >= 0 && process.argv[i + 1] ? process.argv[i + 1] : fallback;
}

/* ------------------------ 隐藏调用哈希校验 ------------------------ */

async function waitForFile(filePath, ms = 3000) {
  const tries = Math.max(1, Math.ceil(ms / 200));
  for (let i = 0; i < tries; i++) {
    try { if (fs.statSync(filePath).size > 0) return true; } catch {}
    await new Promise(r => setTimeout(r, 200));
  }
  return false;
}

function runHashHook(hookFile, filePath, downloadDir) {
  if (!hookFile || !fs.existsSync(hookFile)) return Promise.resolve(false);
  const args = ['-NoProfile', '-WindowStyle', 'Hidden', '-ExecutionPolicy', 'Bypass',
    '-File', hookFile, '-Arg0', filePath, '-DownloadDir', downloadDir];
  return new Promise(resolve => {
    const child = spawn('powershell.exe', args, { windowsHide: true, stdio: 'ignore' });
    child.on('error', () => resolve(false));
    child.on('exit', code => resolve(code === 0));
  });
}

/* ------------------------------ HTTP 服务 ------------------------------ */

function createServer(ctx) {
  let hookQueue = Promise.resolve();
  const onDone = ({ filePath }) => {
    hookQueue = hookQueue.then(async () => {
      if (!(await waitForFile(filePath))) {
        return appendLog(ctx.logFile, 'DONE skipped (file not ready) ' + filePath);
      }
      const ran = await runHashHook(ctx.hookFile, filePath, ctx.downloadDir);
      appendLog(ctx.logFile, 'DONE hook ' + (ran ? 'ok' : 'failed') + ' ' + filePath);
    }).catch(e => appendLog(ctx.logFile, 'DONE hook ERROR ' + String(e && e.message ? e.message : e)));
  };
  return http.createServer((req, res) => {
    if (req.method !== 'POST') {
      res.writeHead(405, { 'content-type': 'text/plain' });
      return res.end('POST only');
    }
    const chunks = [];
    let size = 0;
    req.on('data', c => {
      size += c.length;
      if (size > MAX_BODY) return req.destroy();
      chunks.push(c);
    });
    req.on('end', () => {
      const raw = Buffer.concat(chunks).toString('utf8');
      try {
        const r = applyEvent(ctx.state, raw, {
          mirrorHosts: ctx.mirrorHosts,
          emit: line => appendOutboxLine(ctx.outbox, line),
          onDone,
        });
        saveState(ctx.stateFile, ctx.state);
        appendLog(ctx.logFile, r.event + ' ' + r.reason + ' host=' + (r.host || '-') +
          (r.line ? ' outbox=' + r.line : ''));
      } catch (e) {
        appendLog(ctx.logFile, 'ERROR ' + String(e && e.message ? e.message : e));
      }
      res.writeHead(200, { 'content-type': 'text/plain' });
      res.end('ok');
    });
    req.on('error', () => {});
  });
}

function main() {
  const port = Number(argValue('--port', '19317')) || 19317;
  const downloadDir = path.resolve(argValue('--download-dir', discoverDownloadDir()));
  const outbox = path.resolve(argValue('--outbox', resolveOutboxPath(downloadDir)));
  const stateFile = argValue('--state', path.join(HERE, 'webhook-state.json'));
  const logFile = argValue('--log', path.join(HERE, 'webhook-listener.log'));
  const mirrorFile = argValue('--mirrors', path.join(HERE, 'builtin-mirrors.json'));
  const hookFile = argValue('--hook', path.join(HERE, 'hash-hook.ps1'));
  const ctx = {
    downloadDir, outbox, stateFile, logFile, hookFile,
    mirrorHosts: loadMirrorHosts(mirrorFile),
    state: loadState(stateFile),
  };
  const server = createServer(ctx);
  server.once('error', e => {
    if (e.code === 'EADDRINUSE') {
      console.error('[webhook] 端口 ' + port + ' 已被占用，监听可能已在运行');
    } else {
      console.error('[webhook] 启动失败：' + e.message);
    }
    process.exitCode = 1;
  });
  server.listen(port, '127.0.0.1', () => {
    appendLog(logFile, 'listening http://127.0.0.1:' + port +
      ' outbox=' + outbox + ' mirrors=' + ctx.mirrorHosts.size);
  });
}

const api = {
  hostOf, isGitHubOrigin, parseEvent, resolveOutboxPath, taskFilePath, buildFailLine,
  loadMirrorHosts, emptyState, applyEvent, appendOutboxLine, trimOutbox,
  loadState, saveState, downloadDirFromConfigText, discoverDownloadDir,
  waitForFile, runHashHook, createServer,
};
export default api;
export {
  hostOf, isGitHubOrigin, parseEvent, resolveOutboxPath, taskFilePath, buildFailLine,
  loadMirrorHosts, emptyState, applyEvent, appendOutboxLine, trimOutbox,
  loadState, saveState, downloadDirFromConfigText, discoverDownloadDir,
  waitForFile, runHashHook, createServer,
};

// 被 import 做单测时不自动启动
if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) main();
