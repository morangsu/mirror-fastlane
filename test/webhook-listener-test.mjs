// tools/webhook-listener.mjs 回归测试（纯临时目录，不碰真实 outbox）
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import WL from '../tools/webhook-listener.mjs';

let pass = 0;
let fail = 0;
function t(name, fn) {
  try { fn(); pass++; }
  catch (e) { fail++; console.error('FAIL ' + name + ': ' + e.message); }
}

const MIRRORS = new Set(['ghfast.top', 'cdn.gh-proxy.org']);
const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'mfl-webhook-'));
const outbox = path.join(tmp, '_mfl-tasks', 'outbox.txt');
const emit = line => WL.appendOutboxLine(outbox, line);

function ev(event, opts = {}) {
  return JSON.stringify({
    event,
    time: opts.time || 1798176468817,
    payload: { task: {
      id: opts.id || 'task-1',
      name: opts.name || 'app.zip',
      status: event === 'DOWNLOAD_ERROR' ? 'error' : 'done',
      meta: {
        req: {
          rawUrl: opts.rawUrl === undefined ? 'https://github.com/o/r/releases/download/v1/app.zip' : opts.rawUrl,
          url: opts.url || 'https://ghfast.top/https://github.com/o/r/releases/download/v1/app.zip',
        },
        res: { size: 1048576, files: [{ name: opts.name || 'app.zip' }] },
        opts: { name: opts.name || 'app.zip', path: opts.dir || tmp },
      },
    }},
  });
}

t('parseEvent 接受三种事件', () => {
  assert.equal(WL.parseEvent(ev('DOWNLOAD_ERROR')).event, 'DOWNLOAD_ERROR');
  assert.equal(WL.parseEvent(ev('DOWNLOAD_DONE')).event, 'DOWNLOAD_DONE');
  assert.equal(WL.parseEvent(ev('DOWNLOAD_PAUSE')).event, 'DOWNLOAD_PAUSE');
});
t('parseEvent 拒绝坏 JSON / 空 task / 未知事件', () => {
  assert.equal(WL.parseEvent('{'), null);
  assert.equal(WL.parseEvent(JSON.stringify({ event: 'DOWNLOAD_DONE' })), null);
  assert.equal(WL.parseEvent(JSON.stringify({ event: 'WHAT', payload: { task: {} } })), null);
});

t('hostOf 提取小写主机名', () => {
  assert.equal(WL.hostOf('https://GhFast.Top/abc'), 'ghfast.top');
  assert.equal(WL.hostOf('not-a-url'), '');
});
t('isGitHubOrigin 认 GitHub 与内置镜像', () => {
  assert.equal(WL.isGitHubOrigin('https://github.com/o/r', MIRRORS), true);
  assert.equal(WL.isGitHubOrigin('https://ghfast.top/x', MIRRORS), true);
  assert.equal(WL.isGitHubOrigin('https://example.com/x', MIRRORS), false);
});
t('resolveOutboxPath 落在 _mfl-tasks', () => {
  assert.equal(WL.resolveOutboxPath('E:\\360Downloads'), path.join('E:\\360Downloads', '_mfl-tasks', 'outbox.txt'));
  assert.equal(WL.resolveOutboxPath('D:\\x', 'D:\\custom.txt'), 'D:\\custom.txt');
});

t('buildFailLine 格式与扩展 parseOutboxLine 兼容', () => {
  const line = WL.buildFailLine({ meta: { opts: { name: 'app.zip', path: tmp } } }, 1700000000000);
  assert.equal(line, path.join(tmp, 'app.zip') + '||fail|1700000000000');
  assert.equal(line.split('|')[2], 'fail');
});
t('buildFailLine 缺文件名或目录时返回 null', () => {
  assert.equal(WL.buildFailLine({ meta: { opts: { name: 'app.zip' } } }, 1), null);
  assert.equal(WL.buildFailLine({ meta: { opts: { path: tmp } } }, 1), null);
});
t('buildFailLine 过滤路径里的竖线', () => {
  const line = WL.buildFailLine({ meta: { opts: { name: 'a|b.zip', path: tmp } } }, 1);
  assert.equal(line.split('|').length, 4);
});

t('DOWNLOAD_ERROR 写 fail 行并累加镜像失败', () => {
  const st = WL.emptyState();
  const r = WL.applyEvent(st, ev('DOWNLOAD_ERROR'), { mirrorHosts: MIRRORS, emit });
  assert.equal(r.reason, 'written');
  assert.equal(r.host, 'ghfast.top');
  assert.equal(st.mirrors['ghfast.top'].failures, 1);
  const lines = fs.readFileSync(outbox, 'utf8').trim().split('\n');
  assert.equal(lines[0].split('|')[2], 'fail');
  assert.equal(lines[0].split('|')[1], '');
});
t('同一 task.id 的重复错误不重复写', () => {
  const st = WL.emptyState();
  assert.equal(WL.applyEvent(st, ev('DOWNLOAD_ERROR', { id: 'dup-1' }), { mirrorHosts: MIRRORS, emit }).reason, 'written');
  const before = fs.readFileSync(outbox, 'utf8').trim().split('\n').length;
  const r = WL.applyEvent(st, ev('DOWNLOAD_ERROR', { id: 'dup-1' }), { mirrorHosts: MIRRORS, emit });
  assert.equal(r.reason, 'duplicate');
  assert.equal(fs.readFileSync(outbox, 'utf8').trim().split('\n').length, before);
  assert.equal(st.mirrors['ghfast.top'].failures, 1);
});
t('非 GitHub 下载不写 outbox、不统计', () => {
  const st = WL.emptyState();
  const before = fs.readFileSync(outbox, 'utf8').trim().split('\n').length;
  const r = WL.applyEvent(st, ev('DOWNLOAD_ERROR', { rawUrl: 'https://example.com/a.zip', url: 'https://example.com/a.zip' }), { mirrorHosts: MIRRORS, emit });
  assert.equal(r.reason, 'not-github');
  assert.equal(fs.readFileSync(outbox, 'utf8').trim().split('\n').length, before);
  assert.equal(Object.keys(st.mirrors).length, 0);
});
t('DOWNLOAD_DONE 清零该镜像失败计数并触发隐藏校验', () => {
  const st = WL.emptyState();
  WL.applyEvent(st, ev('DOWNLOAD_ERROR', { id: 'task-2' }), { mirrorHosts: MIRRORS, emit });
  assert.equal(st.mirrors['ghfast.top'].failures, 1);
  const calls = [];
  const r = WL.applyEvent(st, ev('DOWNLOAD_DONE', { id: 'task-2' }), {
    mirrorHosts: MIRRORS, emit, onDone: x => calls.push(x),
  });
  assert.equal(r.reason, 'done');
  assert.equal(st.mirrors['ghfast.top'].failures, 0);
  assert.equal(calls.length, 1);
  assert.equal(calls[0].filePath, WL.taskFilePath(JSON.parse(ev('DOWNLOAD_DONE', { id: 'task-2' })).payload.task));
});
t('DOWNLOAD_DONE 同一 task.id 不重复触发校验', () => {
  const st = WL.emptyState();
  const calls = [];
  const o = { mirrorHosts: MIRRORS, emit, onDone: x => calls.push(x) };
  assert.equal(WL.applyEvent(st, ev('DOWNLOAD_DONE', { id: 'done-dup' }), o).reason, 'done');
  assert.equal(WL.applyEvent(st, ev('DOWNLOAD_DONE', { id: 'done-dup' }), o).reason, 'duplicate');
  assert.equal(calls.length, 1);
});
t('测试按钮模拟事件不触发哈希校验', () => {
  const st = WL.emptyState();
  const calls = [];
  const fake = JSON.stringify({
    event: 'DOWNLOAD_DONE', time: Date.now(),
    payload: { task: { id: 'test', meta: { req: { rawUrl: '', url: 'https://example.com/test-file.zip' },
      opts: { name: 'test-file.zip', path: '/downloads' } } } },
  });
  assert.equal(WL.applyEvent(st, fake, { mirrorHosts: MIRRORS, onDone: x => calls.push(x) }).reason, 'not-github');
  assert.equal(calls.length, 0);
});
t('DOWNLOAD_PAUSE 忽略', () => {
  const st = WL.emptyState();
  const r = WL.applyEvent(st, ev('DOWNLOAD_PAUSE'), { mirrorHosts: MIRRORS, emit });
  assert.equal(r.reason, 'pause');
});
t('loadMirrorHosts 读内置清单', () => {
  const list = path.resolve('data/builtin-mirrors.json');
  if (fs.existsSync(list)) assert.ok(WL.loadMirrorHosts(list).size > 0);
});

t('trimOutbox 保留 7 天内且不超过 200 行', () => {
  const p = path.join(tmp, 'trim.txt');
  const now = Date.now();
  const lines = ['old||fail|' + (now - 8 * 86400000), 'new||fail|' + now];
  for (let i = 0; i < 210; i++) lines.push('f' + i + '||fail|' + now);
  fs.writeFileSync(p, lines.join('\n') + '\n', 'utf8');
  WL.trimOutbox(p);
  const out = fs.readFileSync(p, 'utf8').trim().split('\n');
  assert.equal(out.length, 200);
  assert.ok(!out.some(l => l.startsWith('old|')));
});

t('downloadDirFromConfigText 从嵌套 BadgerDB 配置提取下载目录', () => {
  const fake = 'junk{"downloadDir":"E:\\\\360Downloads","proxy":{"enable":false},"deep":{"a":{"b":1}}}tail';
  assert.equal(WL.downloadDirFromConfigText(fake), 'E:\\360Downloads');
});
t('downloadDirFromConfigText 兼容字段不在开头', () => {
  assert.equal(WL.downloadDirFromConfigText('{"x":1,"downloadDir":"D:\\\\Downloads"}'), 'D:\\Downloads');
});

t('state 序列化往返', () => {
  const f = path.join(tmp, 'state.json');
  const st = WL.emptyState();
  st.mirrors['ghfast.top'] = { failures: 2 };
  WL.saveState(f, st);
  assert.equal(WL.loadState(f).mirrors['ghfast.top'].failures, 2);
});

fs.rmSync(tmp, { recursive: true, force: true });
console.log('webhook-listener: ' + pass + ' 通过, ' + fail + ' 失败');
if (fail) process.exitCode = 1;
