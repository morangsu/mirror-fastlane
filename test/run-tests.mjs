/* 测试：纯逻辑 + 清单完整性 + 合规扫描。运行： node test/run-tests.mjs */
import { readFileSync, existsSync, readdirSync, statSync } from 'node:fs';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';

const coreMod = await import('../lib/core.js');
await import('../lib/sha256.js');
const ghMod = await import('../lib/gh-hash.js');

const MFL = coreMod.default || globalThis.MFL;
const SHA256 = globalThis.SHA256;
const GHH = ghMod.default || globalThis.GHH;
const ROOT = join(dirname(fileURLToPath(import.meta.url)), '..');

let pass = 0, fail = 0;
const failures = [];

function ok(name, cond, extra) {
  if (cond) { pass++; return; }
  fail++;
  failures.push(name + (extra ? '  →  ' + extra : ''));
}
function eq(name, actual, expected) {
  ok(name, actual === expected, 'got=' + JSON.stringify(actual) + ' want=' + JSON.stringify(expected));
}
function group(title) { console.log('\n' + title); }

/* ------------------------------ 1. SHA-256 ------------------------------ */

group('1. SHA-256');
const VECTORS = [
  ['', 'e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855'],
  ['abc', 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad'],
  ['abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq',
    '248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1'],
  ['The quick brown fox jumps over the lazy dog',
    'd7a8fbb307d7809469ca9abcb0082e4f8d5651e46d3cdb762d02d0bf37c9e592'],
];
for (const [input, want] of VECTORS) {
  eq('向量 "' + (input.slice(0, 18) || '(空)') + '"', SHA256.hashText(input), want);
}

// 分块一致性：随机长度切片累加，结果必须与一次性相同
const big = 'x'.repeat(100000);
const oneShot = SHA256.hashText(big);
const h = SHA256.create();
let idx = 0;
const sizes = [1, 7, 63, 64, 65, 127, 1000];
let s = 0;
while (idx < big.length) {
  const n = sizes[s++ % sizes.length];
  h.update(new TextEncoder().encode(big.slice(idx, idx + n)));
  idx += n;
}
eq('分块累加结果一致', h.hex(), oneShot);

/* ---------------------------- 2. 地址规范化 ---------------------------- */

group('2. 地址规范化');
eq('裸域名补协议', MFL.normalizeBase('ghfast.top'), 'https://ghfast.top');
eq('带尾斜杠', MFL.normalizeBase('https://ghfast.top/'), 'https://ghfast.top');
eq('带路径被截断', MFL.normalizeBase('https://ghfast.top/abc/def'), 'https://ghfast.top');
eq('大写协议', MFL.normalizeBase('HTTPS://GHFAST.TOP'), 'https://ghfast.top');
eq('http 被拒绝', MFL.normalizeBase('http://ghfast.top'), null);
eq('无点域名被拒绝', MFL.normalizeBase('localhost'), null);
eq('空值', MFL.normalizeBase('   '), null);
eq('host 提取', MFL.hostOf('https://ghfast.top'), 'ghfast.top');
eq('origin 模式', MFL.originPattern('https://ghfast.top'), 'https://ghfast.top/*');

/* ---------------------------- 3. 生效时段 ---------------------------- */

group('3. 生效时段');
const win = { enabled: true, start: '20:00', end: '02:00' };
eq('19:59 时段外', MFL.isWithinWindow(win, 19 * 60 + 59), false);
eq('20:00 时段内', MFL.isWithinWindow(win, 20 * 60), true);
eq('23:30 时段内', MFL.isWithinWindow(win, 23 * 60 + 30), true);
eq('01:00 跨天仍在内', MFL.isWithinWindow(win, 60), true);
eq('02:00 边界外', MFL.isWithinWindow(win, 120), false);
const day = { enabled: true, start: '09:00', end: '18:00' };
eq('同日 12:00 在内', MFL.isWithinWindow(day, 12 * 60), true);
eq('同日 18:00 在外', MFL.isWithinWindow(day, 18 * 60), false);
eq('未启用时永远在内', MFL.isWithinWindow({ enabled: false }, 3 * 60), true);
eq('非法时间视为在内', MFL.isWithinWindow({ enabled: true, start: 'xx', end: 'yy' }, 0), true);

/* ---------------------------- 4. 规则与替换 ---------------------------- */

group('4. DNR 规则');
const mirrors = [
  { id: 'a', name: 'A', base: 'https://a.example.com', enabled: true, healthy: true, permitted: true, score: 0.5 },
  { id: 'b', name: 'B', base: 'https://b.example.com', enabled: true, healthy: true, permitted: true, score: 0.9 },
  { id: 'c', name: 'C', base: 'https://c.example.com', enabled: false, healthy: true, permitted: true, score: 1 },
  { id: 'd', name: 'D', base: 'https://d.example.com', enabled: true, healthy: false, permitted: true, score: 1 },
  { id: 'e', name: 'E', base: 'https://e.example.com', enabled: true, healthy: true, permitted: false, score: 0.1 },
];
const rules = MFL.buildRules(mirrors, { codeload: { enabled: false }, split: { enabled: true } });
eq('只建一条直链规则（DNR 没有链式回退，多建的规则永远轮不到）', rules.length, 1);
eq('最高分镜像胜出', MFL.hostOf(rules[0].action.redirect.regexSubstitution), 'b.example.com');

const sample = 'https://github.com/obsproject/obs-studio/releases/download/33.0.1/OBS-Studio-33.0.1-macOS-Apple.dmg';
const r0 = rules[0];
const rewritten = MFL.applyRegexSubstitution(r0.condition.regexFilter, r0.action.redirect.regexSubstitution, sample);
eq('release 链接替换结果', rewritten, 'https://b.example.com/' + sample);

ok('非 release 链接不匹配',
  MFL.applyRegexSubstitution(r0.condition.regexFilter, r0.action.redirect.regexSubstitution,
    'https://github.com/owner/repo') === null);
ok('已是镜像的链接不匹配',
  MFL.applyRegexSubstitution(r0.condition.regexFilter, r0.action.redirect.regexSubstitution,
    'https://b.example.com/' + sample) === null);

const pick = MFL.chooseMirrors(mirrors, { split: { enabled: true } });
eq('首选是得分最高的健康镜像', pick.primary.id, 'b');
eq('分流时源码包换另一个镜像', pick.archive.id, 'a');
ok('停用与不健康的镜像不参与',
  pick.ranked.every(m => m.id !== 'c' && m.id !== 'd'), pick.ranked.map(m => m.id).join(','));
ok('未授权但健康的镜像仍可作为改写目标',
  pick.ranked.some(m => m.id === 'e'), pick.ranked.map(m => m.id).join(','));

const single = MFL.chooseMirrors(
  [{ id: 'x', base: 'https://x.example.com', enabled: true, healthy: true, score: 1 }],
  { split: { enabled: true } });
eq('只有一个镜像时分流退化为同一个', single.archive.id, 'x');

const withCodeload = MFL.buildRules(mirrors, { codeload: { enabled: true }, split: { enabled: true } });
eq('开启源码包后两条规则', withCodeload.length, 2);
const codeloadRule = withCodeload.find(r => r.condition.regexFilter.includes('codeload'));
eq('源码包走第二个镜像', MFL.hostOf(codeloadRule.action.redirect.regexSubstitution), 'a.example.com');
ok('直链优先级高于源码包', withCodeload[0].priority > codeloadRule.priority);
eq('规则 id 唯一', new Set(withCodeload.map(r => r.id)).size, 2);
const archiveUrl = 'https://codeload.github.com/owner/repo/tar.gz/refs/tags/v1.0.0';
eq('源码包替换结果',
  MFL.applyRegexSubstitution(codeloadRule.condition.regexFilter, codeloadRule.action.redirect.regexSubstitution, archiveUrl),
  'https://a.example.com/' + archiveUrl);

const noSplit = MFL.buildRules(mirrors, { codeload: { enabled: true }, split: { enabled: false } });
eq('关闭分流时源码包也走主镜像',
  MFL.hostOf(noSplit.find(r => r.condition.regexFilter.includes('codeload')).action.redirect.regexSubstitution),
  'b.example.com');
eq('无可用镜像时返回空规则', MFL.buildRules([], {}).length, 0);
eq('没有可用镜像时不选任何目标', MFL.chooseMirrors([], {}).primary, null);

/* ------------------------------ 5. 打分 ------------------------------ */

group('5. 打分');
const scored = MFL.scoreMirrors([
  { id: '1', stats: { kbps: 200, ttfb: 100 } },
  { id: '2', stats: { kbps: 100, ttfb: 100 } },
  { id: '3', stats: { kbps: 100, ttfb: 400 } },
]);
ok('吞吐高的分更高', scored[0].score > scored[1].score);
ok('延迟低的分更高', scored[1].score > scored[2].score);
const noStats = MFL.scoreMirrors([{ id: 'a', stats: { kbps: 0, ttfb: 0 } }, { id: 'b', stats: { kbps: 0, ttfb: 0 } }]);
ok('未测速时按顺序给分', noStats[0].score > noStats[1].score);

/* ------------------------------ 6. 探测判定 ------------------------------ */

group('6. 探测判定');
eq('正常', MFL.evaluateProbe({ status: 206, bytes: 262144, kbps: 300 }).ok, true);
eq('200 也算正常', MFL.evaluateProbe({ status: 200, bytes: 262144, kbps: 300 }).ok, true);
eq('429 失败', MFL.evaluateProbe({ status: 429, bytes: 0, kbps: 0 }).ok, false);
eq('过慢失败', MFL.evaluateProbe({ status: 206, bytes: 262144, kbps: 5 }).ok, false);
eq('空响应失败', MFL.evaluateProbe({ status: 206, bytes: 0, kbps: 0 }).ok, false);
eq('超时失败', MFL.evaluateProbe({ error: true, reason: 'timeout' }).reason, 'timeout');
eq('200 的 HTML 错误页失败', MFL.evaluateProbe({ status: 200, bytes: 2000, kbps: 900, html: true }).ok, false);
eq('只读到几个字节失败', MFL.evaluateProbe({ status: 200, bytes: 100, kbps: 900 }).reason, 'too-small');
eq('超时但已读够字节算部分成功',
  MFL.evaluateProbe({ status: 206, bytes: 150000, kbps: 5, partial: true }).reason, 'partial');
eq('部分成功不会被慢速阈值误杀',
  MFL.evaluateProbe({ status: 206, bytes: 150000, kbps: 5, partial: true }).ok, true);

/* ------------------------------ 8. URL 解析 ------------------------------ */

group('8. URL 解析');
const H = 'a'.repeat(64);
const rel = MFL.parseReleaseUrl('https://github.com/obsproject/obs-studio/releases/tag/33.0.1');
eq('owner', rel.owner, 'obsproject');
eq('repo', rel.repo, 'obs-studio');
eq('tag', rel.tag, '33.0.1');
eq('非 release 页返回 null', MFL.parseReleaseUrl('https://github.com/obsproject/obs-studio'), null);
eq('取文件名', MFL.fileNameFromUrl('https://x/y/OBS-Studio-33.0.1.dmg'), 'OBS-Studio-33.0.1.dmg');
eq('校验值前缀剥离', MFL.stripSha256Prefix('sha256:' + H), H);
eq('校验值合法判断', MFL.isValidSha256(H), true);
eq('校验值长度不足', MFL.isValidSha256('abc'), false);

// 下载直链里的 tag 必须留住，否则会退化成"最新版"，老版本被拿新版的哈希去比
const dl = MFL.parseReleaseUrl('https://github.com/o/r/releases/download/v1.0.0/foo-1.0.0.zip');
eq('直链 owner', dl.owner, 'o');
eq('直链保留 tag', dl.tag, 'v1.0.0');
eq('直链标记为 download', dl.kind, 'download');
const dlLatest = MFL.parseReleaseUrl('https://github.com/o/r/releases/latest/download/foo.zip');
eq('latest 直链 tag 为空', dlLatest.tag, null);
eq('latest 直链标记为 download', dlLatest.kind, 'download');
eq('页面 URL 标记为 page', rel.kind, 'page');
eq('latest 页面可识别',
  MFL.parseReleaseUrl('https://github.com/o/r/releases/latest') !== null, true);
eq('含斜杠的 tag 也能还原',
  MFL.parseReleaseUrl('https://github.com/o/r/releases/download/release/1.0/a.zip').tag, 'release/1.0');

/* -------------------- 8.1 镜像地址还原 -------------------- */
group('8.1 镜像地址还原');
const GH_DL = 'https://github.com/keepassxreboot/keepassxc/releases/download/2.8.0/KeePassXC-2.8.0-x64.msi';
eq('官方直链原样返回', MFL.normalizeGitHubUrl(GH_DL), GH_DL);
eq('DNR 形式：镜像前缀 + 完整原链', MFL.normalizeGitHubUrl('https://gh.monlor.com/' + GH_DL), GH_DL);
eq('另一个镜像域名同样可还原', MFL.normalizeGitHubUrl('https://gh.dpik.top/' + GH_DL), GH_DL);
eq('镜像路径不带 scheme', MFL.normalizeGitHubUrl(
  'https://gh.monlor.com/github.com/keepassxreboot/keepassxc/releases/download/2.8.0/KeePassXC-2.8.0-x64.msi'), GH_DL);
eq('?url= 编码形式', MFL.normalizeGitHubUrl('https://gh.monlor.com/?url=' + encodeURIComponent(GH_DL)), GH_DL);
eq('?url= 明文形式', MFL.normalizeGitHubUrl('https://gh.monlor.com/?url=' + GH_DL), GH_DL);
eq('codeload 镜像可还原', MFL.normalizeGitHubUrl(
  'https://gh.monlor.com/https://codeload.github.com/o/r/zip/refs/tags/v1'),
  'https://codeload.github.com/o/r/zip/refs/tags/v1');
eq('普通第三方地址不动', MFL.normalizeGitHubUrl('https://example.com/a.zip'), 'https://example.com/a.zip');
eq('仿冒域名不误判', MFL.normalizeGitHubUrl(
  'https://github.com.evil.com/o/r/releases/download/v1/a.zip'),
  'https://github.com.evil.com/o/r/releases/download/v1/a.zip');
eq('空值', MFL.normalizeGitHubUrl(''), '');
// 还原之后，取 tag / 取文件名 / 查官方 digest 的整套逻辑必须照常工作
eq('镜像地址能解析出 tag', MFL.parseReleaseUrl('https://gh.monlor.com/' + GH_DL).tag, '2.8.0');
eq('镜像地址能解析出 repo', MFL.parseReleaseUrl('https://gh.monlor.com/' + GH_DL).repo, 'keepassxc');
eq('镜像地址能取到文件名', MFL.fileNameFromUrl('https://gh.monlor.com/' + GH_DL), 'KeePassXC-2.8.0-x64.msi');

/* ----------------------- 8.5 期望哈希的资产定位 ----------------------- */

group('8.5 资产定位');

// 用一个假的 fetch 路由，验证"认 tag"和"拒绝猜"这两件事
const realFetch = globalThis.fetch;
const calls = [];
globalThis.fetch = async (url) => {
  const u = String(url);
  calls.push(u);
  const json = (obj) => ({ ok: true, status: 200, json: async () => obj, text: async () => JSON.stringify(obj) });
  if (u.includes('/releases/tags/v1.0.0')) {
    return json({
      tag_name: 'v1.0.0',
      assets: [
        { id: 101, name: 'foo-1.0.0.zip', size: 1234, digest: 'sha256:' + H },
        { id: 102, name: 'foo-1.0.0.zip.sha256', size: 90, digest: 'sha256:' + 'b'.repeat(64) },
      ],
    });
  }
  if (u.includes('/releases/tags/v2.0.0')) {
    return json({ tag_name: 'v2.0.0', assets: [{ id: 201, name: 'foo-2.0.0.zip', size: 4321, digest: 'sha256:' + 'c'.repeat(64) }] });
  }
  if (u.includes('/releases?per_page=')) {
    return json([{ tag_name: 'v2.0.0', assets: [{ id: 201, name: 'foo-2.0.0.zip', size: 4321, digest: 'sha256:' + 'c'.repeat(64) }] }]);
  }
  return { ok: false, status: 404, json: async () => null, text: async () => '' };
};

try {
  const r1 = await GHH.resolveExpected('https://github.com/o/r/releases/download/v1.0.0/foo-1.0.0.zip', '', MFL);
  eq('老版本直链取到的是该 tag 的哈希', r1.hash, H);
  eq('回源锚点带 tag', r1.tag, 'v1.0.0');
  eq('回源锚点带资产 id', r1.assetId, 101);
  eq('回源锚点带字节数', r1.size, 1234);
  ok('查的是 /releases/tags/v1.0.0 而不是最新版',
    calls.some(u => u.includes('/releases/tags/v1.0.0')) && !calls.some(u => u.includes('per_page')),
    calls.join(' | '));

  // 用户从下载项复制来的往往是 DNR 重定向后的镜像地址，
  // 整条「取官方 digest」链路也必须能吃下这种输入
  const r1m = await GHH.resolveExpected(
    'https://gh.monlor.com/https://github.com/o/r/releases/download/v1.0.0/foo-1.0.0.zip', '', MFL);
  eq('镜像地址也能取到官方 digest', r1m.hash, H);
  eq('镜像地址也能带回 tag 锚点', r1m.tag, 'v1.0.0');
  eq('镜像地址也能带回资产 id', r1m.assetId, 101);

  const r2 = await GHH.resolveExpected('https://github.com/o/r/releases/tag/v2.0.0', '', MFL);
  eq('单个资产的页面可以定位', r2.hash, 'c'.repeat(64));

  let e1 = null;
  try { await GHH.resolveExpected('https://github.com/o/r/releases/tag/v1.0.0', '', MFL); } catch (e) { e1 = e; }
  ok('多资产页面拒绝瞎猜', !!e1 && /2 个资产/.test(e1.message), e1 && e1.message);

  let e2 = null;
  try { await GHH.resolveExpected('https://github.com/o/r/releases/download/v1.0.0/nope.zip', '', MFL); } catch (e) { e2 = e; }
  ok('文件名对不上时明确报错', !!e2 && /没有名为 nope\.zip/.test(e2.message), e2 && e2.message);
} finally {
  globalThis.fetch = realFetch;
}

/* --------------------------- 9. 清单与文件完整性 --------------------------- */

group('9. 清单与文件');
const mf = JSON.parse(readFileSync(join(ROOT, 'manifest.json'), 'utf8'));
eq('manifest_version', mf.manifest_version, 3);
// 名称/简介走 _locales，商店才能识别出「简体中文」这个可选语言
eq('名称走本地化占位符', mf.name, '__MSG_extName__');
eq('简介走本地化占位符', mf.description, '__MSG_extDescription__');
eq('声明 default_locale', mf.default_locale, 'en');

const locDir = join(ROOT, '_locales');
const locales = existsSync(locDir) ? readdirSync(locDir).filter(n => statSync(join(locDir, n)).isDirectory()) : [];
ok('至少中英两套文案', locales.includes('zh_CN') && locales.includes('en'), locales.join(','));
for (const loc of ['zh_CN', 'en']) {
  const msgPath = join(locDir, loc, 'messages.json');
  if (!existsSync(msgPath)) { ok(`${loc} 有 messages.json`, false); continue; }
  const msg = JSON.parse(readFileSync(msgPath, 'utf8'));
  ok(`${loc} 有 extName / extDescription`,
    !!(msg.extName && msg.extName.message && msg.extDescription && msg.extDescription.message));
  ok(`${loc} 的简介不超过 132 字符（商店上限）`,
    (msg.extDescription.message || '').length <= 132,
    String((msg.extDescription.message || '').length));
}
ok('同时声明 service_worker 与 scripts',
  !!(mf.background && mf.background.service_worker && Array.isArray(mf.background.scripts)));
ok('Firefox 必填 data_collection_permissions',
  mf.browser_specific_settings && mf.browser_specific_settings.gecko &&
  mf.browser_specific_settings.gecko.data_collection_permissions.required[0] === 'none');
ok('有 gecko.id', !!(mf.browser_specific_settings && mf.browser_specific_settings.gecko.id));
ok('gecko.id 是正式 id（不是 example.com 占位）',
  /^[a-z0-9-]+@morangsu\.github\.io$/.test(
    (mf.browser_specific_settings.gecko.id || '')),
  mf.browser_specific_settings.gecko.id);
ok('声明 DNR 权限', mf.permissions.includes('declarativeNetRequest'));
ok('镜像域名走 optional', Array.isArray(mf.optional_host_permissions) && mf.optional_host_permissions.length > 0);
ok('未申请 tabs/webRequest 等敏感权限',
  !mf.permissions.includes('tabs') && !mf.permissions.includes('webRequest') && !mf.permissions.includes('clipboardRead'));

const refs = [];
const bgScripts = mf.background.scripts || [];
bgScripts.forEach(s => refs.push(s));
refs.push(mf.background.service_worker);
refs.push(mf.action.default_popup);
refs.push(mf.options_ui.page);
(mf.content_scripts || []).forEach(cs => { (cs.js || []).forEach(s => refs.push(s)); (cs.css || []).forEach(s => refs.push(s)); });
Object.values(mf.icons || {}).forEach(s => refs.push(s));
refs.push('data/builtin-mirrors.json');

for (const r of [...new Set(refs)]) {
  ok('文件存在: ' + r, existsSync(join(ROOT, r)));
}

/* ------------------------------ 10. 合规扫描 ------------------------------ */

group('10. 合规扫描');
function walk(dir, out = []) {
  for (const n of readdirSync(dir)) {
    if (n === 'dist' || n === 'node_modules' || n === '.git') continue;
    const p = join(dir, n);
    if (statSync(p).isDirectory()) walk(p, out);
    else out.push(p);
  }
  return out;
}
const files = walk(ROOT).filter(f => /\.(js|html|json|mjs|ps1|cmd)$/.test(f));

const bad = [];
for (const f of files) {
  const src = readFileSync(f, 'utf8');
  if (/\beval\s*\(/.test(src)) bad.push([f, 'eval']);
  if (/new\s+Function\s*\(/.test(src)) bad.push([f, 'new Function']);
  if (/<script[^>]+src\s*=\s*["']https?:/i.test(src)) bad.push([f, '远程脚本']);
  if (/github_pat_[A-Za-z0-9_]{20,}/.test(src)) bad.push([f, '疑似硬编码 Token']);
  if (/ghp_[A-Za-z0-9]{30,}/.test(src)) bad.push([f, '疑似硬编码经典 Token']);
  if (/document\.write\s*\(/.test(src)) bad.push([f, 'document.write']);
}
ok('无远程代码 / eval / 硬编码 Token', bad.length === 0, JSON.stringify(bad));

// 哈希功能依赖 api.github.com 的权限；设置页必须自己申请，否则任务文件里永远没有 expected
const optJs = readFileSync(join(ROOT, 'options', 'options.js'), 'utf8');
ok('设置页会为哈希功能申请 api.github.com 权限',
  /api\.github\.com\/\*/.test(optJs) && /permissions\.request/.test(optJs));
ok('manifest 未申请 tabs / webRequest 等宽权限',
  !JSON.parse(readFileSync(join(ROOT, 'manifest.json'), 'utf8')).permissions
    .some(p => ['tabs', 'webRequest', 'history', 'cookies'].includes(p)));
// raw 失败率统计需要观察请求，但绝不能默认申请宽权限：只能作为可选权限、由设置页在用户手势里申请
ok('webRequest 只能出现在 optional_permissions 且由设置页按需申请',
  Array.isArray(mf.optional_permissions) && mf.optional_permissions.includes('webRequest') &&
  /webRequest/.test(optJs) && /permissions\.request/.test(optJs));
ok('设置页与两种语言字典都覆盖关键标签', (() => {
  const keys = ['optTitle', 'secMirrors', 'btnGrant', 'btnProbe', 'btnRemove',
    'stNeedPerm', 'stAvailable', 'srcRemote', 'btnRawReprobe', 'btnDiagnostic'];
  return ['en', 'zh_CN'].every(loc => {
    const p = join(ROOT, '_locales', loc, 'messages.json');
    if (!existsSync(p)) return false;
    const j = JSON.parse(readFileSync(p, 'utf8'));
    return keys.every(k => j[k] && typeof j[k].message === 'string' && j[k].message.length);
  });
})());

/* ------------------------------ 10b. 发布防呆 ------------------------------ */

group('10b. 发布防呆');
const ignoreLines = readFileSync(join(ROOT, '.gitignore'), 'utf8').split(/\r?\n/).map(l => l.trim());
for (const pat of ['auth.txt', 'outbox.txt', '_mfl-tasks/', '*.task.json', '.env']) {
  ok('.gitignore 忽略 ' + pat, ignoreLines.includes(pat));
}
const pkgVer = JSON.parse(readFileSync(join(ROOT, 'package.json'), 'utf8')).version;
eq('package.json 与 manifest 同版本', pkgVer, mf.version);
ok('SOURCE.md 写明当前版本',
  readFileSync(join(ROOT, 'SOURCE.md'), 'utf8').includes('`' + pkgVer + '`'), pkgVer);
const releaseDoc = (() => {
  try { return readFileSync(join(ROOT, 'docs', 'development.md'), 'utf8'); } catch { return ''; }
})();
ok('打包命令使用当前版本',
  (releaseDoc + readFileSync(join(ROOT, 'README.md'), 'utf8')).includes(pkgVer + '.zip'));

const edgeDbg = join(ROOT, 'dist', 'edge', 'lib', 'debug-log.js');
if (existsSync(edgeDbg)) {
  const e = readFileSync(edgeDbg, 'utf8');
  const f = readFileSync(join(ROOT, 'dist', 'firefox', 'lib', 'debug-log.js'), 'utf8');
  const d = readFileSync(join(ROOT, 'dist', 'debug', 'lib', 'debug-log.js'), 'utf8');
  ok('正式包调试模块是 no-op stub', /Production build stub/.test(e) && /Production build stub/.test(f));
  ok('正式包不含调试面板',
    !/MFL_DEBUG_PANEL_START/.test(readFileSync(join(ROOT, 'dist', 'edge', 'options', 'options.html'), 'utf8')));
  ok('debug 目标保留完整实现', /SECRET_VAL/.test(d) && !/Production build stub/.test(d));
  eq('dist/edge manifest 版本',
    JSON.parse(readFileSync(join(ROOT, 'dist', 'edge', 'manifest.json'), 'utf8')).version, pkgVer);
} else {
  ok('dist 已构建（先跑 npm run build）', false, '缺少 dist/edge/lib/debug-log.js');
}

/* ------------------------------ 11. 打包产物 ------------------------------ */

const H1 = 'a'.repeat(64);
const H2 = 'b'.repeat(64);

/* 校验文件解析 */
eq('单值边车文件', GHH.parseChecksumText(H1 + '\n', 'whatever.zip'), H1);
eq('清单取匹配行', GHH.parseChecksumText(H1 + '  a.zip\n' + H2 + '  b.zip', 'b.zip'), H2);
eq('清单支持星号前缀', GHH.parseChecksumText(H1 + ' *c.zip', 'c.zip'), H1);
eq('清单不匹配返回 null', GHH.parseChecksumText(H1 + '  a.zip', 'zzz.zip'), null);
eq('空文本返回 null', GHH.parseChecksumText('', 'a.zip'), null);

group('8.7 镜像清单同步（增删 + 24h 迟滞）');
(() => {
  const H = 3600 * 1000;
  const t0 = 1000;
  const mk = (base, source) => ({
    id: MFL.idFromBase(base), name: base, base, source,
    enabled: true, healthy: true,
    stats: { kbps: 0, ttfb: 0, failures: 0, lastProbe: 0, lastError: '' }, score: 0,
  });
  const cur = [mk('https://a.example', 'builtin'), mk('https://b.example', 'user'),
    mk('https://c.example', 'remote'), mk('https://d.example', 'remote')];
  const inA = [{ name: 'A', base: 'https://a.example' }, { name: 'C', base: 'https://c.example' }];
  // 「某镜像缺失」要用「清单里还有别的、就是没有它」来表达；
  // 注意不能用 incoming=[]，那是「空清单」的语义，现在会被保护（见下面的用例）
  const OTHER = [{ name: 'O', base: 'https://other.example' }];

  let r = MFL.syncMirrors(cur, inA, { allowDelete: true }, t0, {});
  eq('同步：已有项不重复新增', r.added, 0);
  eq('同步：首次缺失不删', r.removed, 0);
  ok('同步：记录首次缺失时间', r.missing && r.missing['d.example'] && r.missing['d.example'].since === t0);
  ok('同步：手动添加(user)受保护仍在', r.list.some(m => m.base.includes('b.example')));

  let r2 = MFL.syncMirrors(r.list, inA, { allowDelete: true }, t0 + 23 * H, r.missing);
  eq('同步：未满 24h 不删', r2.removed, 0);

  let r3 = MFL.syncMirrors(r2.list, inA, { allowDelete: true }, t0 + 24 * H, r2.missing);
  eq('同步：满 24h 删 1 个', r3.removed, 1);
  ok('同步：被删的是长期缺失项', !r3.list.some(m => m.base.includes('d.example')));

  // 离线超过 48h 再回来：不应把「墙钟间隔」当成连续缺失而误删，应重新计时
  let ro = MFL.syncMirrors([mk('https://d.example', 'remote')], OTHER, { allowDelete: true }, t0 + 72 * H, { 'd.example': { since: t0, last: t0 } });
  eq('离线超过48h：不删除', ro.removed, 0);
  ok('离线回来：重新计时', ro.missing['d.example'] && ro.missing['d.example'].since === t0 + 72 * H);
  let ro2 = MFL.syncMirrors(ro.list, OTHER, { allowDelete: true }, t0 + 96 * H, ro.missing);
  eq('重新计时后再连续缺失24h才删', ro2.removed, 1);

  let r4 = MFL.syncMirrors(cur, inA, { allowDelete: false }, t0 + 24 * H, { 'd.example': t0 });
  eq('关闭删除：不删任何', r4.removed, 0);
  ok('关闭删除：缺失项仍保留', r4.list.some(m => m.base.includes('d.example')));

  let r5 = MFL.syncMirrors(cur, [{ base: 'https://b.example' }, { base: 'https://c.example' }],
    { allowDelete: true }, t0 + 24 * H, { 'a.example': t0, 'd.example': t0 });
  ok('内置受保护：不因缺失删除', r5.list.some(m => m.base.includes('a.example')));
  ok('远程可删：远程照删', !r5.list.some(m => m.base.includes('d.example')));
  eq('远程删 1 个', r5.removed, 1);

  let r6 = MFL.syncMirrors(cur, [{ base: 'https://new.example' }], { allowDelete: false }, t0, {});
  eq('新增：新 host 计 1', r6.added, 1);
  ok('新增：已加入列表', r6.list.some(m => m.base.includes('new.example')));

  let r7 = MFL.syncMirrors([mk('https://d.example', 'remote')], [{ base: 'https://d.example' }], { allowDelete: true }, t0 + 5 * H, { 'd.example': t0 });
  ok('重新出现：清除缺失记录', !r7.missing['d.example']);

  // 内置(builtin)永不因缺失删除
  let rb = MFL.syncMirrors([mk('https://b1.example', 'builtin')], OTHER, { allowDelete: true }, t0 + 24 * H, { 'b1.example': { since: t0, last: t0 } });
  eq('内置：缺失超24h也不删', rb.removed, 0);
  ok('内置：仍保留', rb.list.some(m => m.base.includes('b1.example')));

  // 内置即使曾被源列出、随后消失，也永不因缺失删除
  let s1 = MFL.syncMirrors([mk('https://b2.example', 'builtin')], [{ base: 'https://b2.example' }], { allowDelete: true }, t0, {});
  let s2 = MFL.syncMirrors(s1.list, OTHER, { allowDelete: true }, t0 + 24 * H, s1.missing);
  eq('内置：曾被源列出后消失也不删', s2.removed, 0);

  // 超过 maxAdd 的条目仍算「存在」（存在集合不截断），不误删
  const many = Array.from({ length: 70 }, (_, i) => ({ base: 'https://m' + i + '.example' }));
  let rt = MFL.syncMirrors([mk('https://m65.example', 'remote')], many, { allowDelete: true, maxAdd: 60 }, t0 + 24 * H, { 'm65.example': { since: t0, last: t0 } });
  ok('超 maxAdd 的也存在集合里（不误删）', rt.list.some(m => m.base.includes('m65.example')));
  eq('超限不删', rt.removed, 0);

  // 空清单 = 坏响应/形状不认识，绝不能被当成「所有镜像都缺失」
  let rz = MFL.syncMirrors([mk('https://d.example', 'remote')], [], { allowDelete: true }, t0 + 24 * H, { 'd.example': { since: t0, last: t0 } });
  eq('空清单：不删任何镜像', rz.removed, 0);
  ok('空清单：镜像仍在', rz.list.some(m => m.base.includes('d.example')));
  eq('空清单：缺失记录被清空', Object.keys(rz.missing).length, 0);

  // source 缺字段时按「受保护」处理（删除不可逆，默认值必须偏保守）
  let rn = MFL.syncMirrors([{ id: 'x', name: 'x', base: 'https://nosrc.example', enabled: true, healthy: true }],
    OTHER, { allowDelete: true }, t0 + 24 * H, { 'nosrc.example': { since: t0, last: t0 } });
  eq('source 缺失：不删', rn.removed, 0);
  ok('source 缺失：仍保留', rn.list.some(m => m.base.includes('nosrc.example')));

  // 时钟被改到未来后又改回来：不能让该 host 永久删不掉
  let rc = MFL.syncMirrors([mk('https://d.example', 'remote')], OTHER, { allowDelete: true }, t0,
    { 'd.example': { since: t0 + 100 * H, last: t0 + 100 * H } });
  eq('记录来自未来：不删', rc.removed, 0);
  eq('记录来自未来：重新计时', rc.missing['d.example'].since, t0);

  // maxAdd 按「真正新增的条数」截断：前 60 条都已存在时，第 61 条新项仍要能加进来
  const known = Array.from({ length: 60 }, (_, i) => mk('https://k' + i + '.example', 'remote'));
  const inKnown = known.map(m => ({ base: m.base })).concat([{ base: 'https://brand-new.example' }]);
  let ra = MFL.syncMirrors(known, inKnown, { allowDelete: true, maxAdd: 60 }, t0, {});
  eq('maxAdd：前缀全已知时仍能加新项', ra.added, 1);
  ok('maxAdd：新项已加入', ra.list.some(m => m.base.includes('brand-new.example')));

  // 已不存在的 host 的缺失记录要被清掉，不能无限残留
  let rp = MFL.syncMirrors([mk('https://a.example', 'builtin')], OTHER, { allowDelete: true }, t0,
    { 'gone.example': { since: 1, last: 1 } });
  ok('无主缺失记录被清理', !rp.missing['gone.example']);
})();

group('8.8 raw 分片规则');
(() => {
  const mk = (base, extra) => Object.assign({
    id: MFL.idFromBase(base), name: base, base, source: 'builtin',
    enabled: true, healthy: true,
    stats: { kbps: 100, ttfb: 100, failures: 0, lastProbe: 1, lastError: '' }, score: 0,
  }, extra || {});
  const on = Object.assign({}, MFL.DEFAULT_SETTINGS, { raw: { enabled: true } });
  const off = Object.assign({}, MFL.DEFAULT_SETTINGS, { raw: { enabled: false } });

  const list = ['a', 'b', 'c', 'd', 'e', 'f', 'g'].map(x => mk('https://' + x + '.example'));
  const rules = MFL.buildRules(list, on);
  const raw = rules.filter(r => r.priority === 95);

  eq('raw：生成 5 条分片规则', raw.length, 5);
  ok('raw：只作用于 main_frame', raw.every(r => JSON.stringify(r.condition.resourceTypes) === '["main_frame"]'));
  ok('raw：关闭开关后不生成', MFL.buildRules(list, off).filter(r => r.priority === 95).length === 0);
  ok('raw：没拿到 host 权限时不生成（注册了也不生效）',
    MFL.buildRules(list, on, { rawAllowed: false }).filter(r => r.priority === 95).length === 0);

  // 分片正则必须覆盖各种 owner 首字符，且每条 URL 只命中一条
  const hit = url => raw.filter(r => new RegExp(r.condition.regexFilter).test(url)).length;
  const owners = ['alice', 'bob', 'frank', 'kate', 'peter', 'zoe', '9lives', '_weird', 'UPPER'];
  for (const o of owners) {
    eq('raw 分片覆盖 owner=' + o, hit('https://raw.githubusercontent.com/' + o + '/repo/main/a.md'), 1);
  }
  eq('raw：不会命中 release 直链',
    hit('https://github.com/o/r/releases/download/v1/a.zip'), 0);
  eq('raw：不会命中 codeload',
    hit('https://codeload.github.com/o/r/tar.gz/v1'), 0);

  // 重定向目标是「镜像 base + 原 URL」
  const u = 'https://raw.githubusercontent.com/alice/repo/main/x.json';
  const r0 = raw.find(r => new RegExp(r.condition.regexFilter).test(u));
  eq('raw：重定向结果为镜像前缀 + 原地址',
    MFL.applyRegexSubstitution(r0.condition.regexFilter, r0.action.redirect.regexSubstitution, u),
    r0.action.redirect.regexSubstitution.split('\\0')[0] + u);

  // 只有 2 个镜像时仍然生成 5 条，循环复用
  const two = [mk('https://x.example'), mk('https://y.example')];
  const raw2 = MFL.buildRules(two, on).filter(r => r.priority === 95);
  eq('raw：镜像不足 5 个仍覆盖 5 个分片', raw2.length, 5);
  const hosts2 = new Set(raw2.map(r => r.action.redirect.regexSubstitution.split('/')[2]));
  eq('raw：循环复用这两个镜像', hosts2.size, 2);

  // 排序：测过 raw 的、失败少的、延迟低的优先
  const withRaw = [
    mk('https://slow.example', { rawStats: { ttfb: 900, failures: 0, lastProbe: 1, lastError: '' } }),
    mk('https://fast.example', { rawStats: { ttfb: 120, failures: 0, lastProbe: 1, lastError: '' } }),
    mk('https://bad.example', { rawStats: { ttfb: 0, failures: 2, lastProbe: 1, lastError: 'timeout' } }),
    mk('https://never.example'),
  ];
  const picked = MFL.pickRawMirrors(withRaw, 5);
  eq('raw 排序：最快的排第一', picked[0].base, 'https://fast.example');
  eq('raw 排序：失败多的排最后（未测过的在其前）', picked[picked.length - 1].base, 'https://bad.example');
  ok('raw 排序：上限生效', MFL.pickRawMirrors(withRaw, 2).length === 2);
  ok('raw 排序：不健康的被排除',
    !MFL.pickRawMirrors([mk('https://ok.example'), mk('https://dead.example', { healthy: false })], 5)
      .some(m => m.base.includes('dead')));
})();

group('12. 构建产物');
const edgeMf = join(ROOT, 'dist/edge/manifest.json');
const ffMf = join(ROOT, 'dist/firefox/manifest.json');
if (existsSync(edgeMf) && existsSync(ffMf)) {
  const em = JSON.parse(readFileSync(edgeMf, 'utf8'));
  const fm = JSON.parse(readFileSync(ffMf, 'utf8'));
  ok('edge 不含 browser_specific_settings', !em.browser_specific_settings);
  ok('firefox 不含 minimum_chrome_version', !fm.minimum_chrome_version);
  ok('firefox 保留 data_collection_permissions',
    !!(fm.browser_specific_settings && fm.browser_specific_settings.gecko.data_collection_permissions));
  ok('edge 图标已生成', existsSync(join(ROOT, 'dist/edge/icons/icon128.png')));
} else {
  ok('构建产物存在（先运行 node build.mjs）', false, '未找到 dist/');
}

/* ----------------------- 13. 规则指纹 / raw 失败率 ----------------------- */

group('13. 规则指纹与 raw 失败率');

const fpA = MFL.fingerprintRules([{ id: 1, priority: 100 }], true);
eq('规则指纹稳定可复现', fpA, MFL.fingerprintRules([{ id: 1, priority: 100 }], true));
ok('规则内容变化 → 指纹变化', fpA !== MFL.fingerprintRules([{ id: 2, priority: 100 }], true));
ok('生效状态变化 → 指纹变化', fpA !== MFL.fingerprintRules([{ id: 1, priority: 100 }], false));

const T0 = 1700000000000;
let smp = [];
for (let i = 0; i < 4; i++) smp = MFL.pushRawSample(smp, true, T0 + i * 1000);
smp = MFL.pushRawSample(smp, false, T0 + 5000);
smp = MFL.pushRawSample(smp, false, T0 + 6000);
eq('样本按时间窗累计', smp.length, 6);
eq('超窗样本被裁掉', MFL.pushRawSample([{ t: T0 - 31 * 60 * 1000, ok: true }], true, T0).length, 1);
eq('样本条数有上限', MFL.pushRawSample(
  Array.from({ length: 60 }, (_, i) => ({ t: T0 + i, ok: true })), true, T0 + 61, { max: 40 }).length, 40);

const mkSamples = (okN, failN) => [
  ...Array.from({ length: okN }, (_, i) => ({ t: T0 + i, ok: true })),
  ...Array.from({ length: failN }, (_, i) => ({ t: T0 + 100 + i, ok: false })),
];
const OPTS = { threshold: 30, minSamples: 5, cooldownMin: 5, lastAt: 0 };
ok('失败率 2/6=33% 达到 30% 阈值 → 触发重测', MFL.shouldReprobe(mkSamples(4, 2), OPTS, T0).trigger);
ok('失败率 1/6=17% 不触发', !MFL.shouldReprobe(mkSamples(5, 1), OPTS, T0).trigger);
eq('样本不足不触发', MFL.shouldReprobe(mkSamples(3, 1), OPTS, T0).reason, 'samples');
eq('冷却期内不重复触发',
  MFL.shouldReprobe(mkSamples(4, 2), Object.assign({}, OPTS, { lastAt: T0 - 1000 }), T0).reason, 'cooldown');
eq('失败率按百分比返回', MFL.shouldReprobe(mkSamples(4, 2), OPTS, T0).rate, 33.3);
eq('200 算成功', MFL.classifyRawStatus(200), 'ok');
eq('206 算成功', MFL.classifyRawStatus(206), 'ok');
eq('404 忽略（文件不存在，不是镜像故障）', MFL.classifyRawStatus(404), 'ignore');
eq('410 忽略', MFL.classifyRawStatus(410), 'ignore');
eq('429 失败（限流该换分片）', MFL.classifyRawStatus(429), 'fail');
eq('500 失败', MFL.classifyRawStatus(500), 'fail');
eq('403 失败', MFL.classifyRawStatus(403), 'fail');
eq('0 / 未知状态失败', MFL.classifyRawStatus(0), 'fail');
eq('默认阈值 30%', MFL.DEFAULT_SETTINGS.raw.failureThreshold, 30);
eq('远程清单默认关（有内置镜像就够）', MFL.DEFAULT_SETTINGS.remoteList.enabled, false);
eq('raw 默认关（可选权限，需用户点一次）', MFL.DEFAULT_SETTINGS.raw.enabled, false);
eq('探测预算降到 64 KB', (() => {
  const bg = readFileSync(join(ROOT, 'background.js'), 'utf8');
  return /const PROBE_BYTES = 65536/.test(bg);
})(), true);
eq('探测并发提到 6（慢镜像不再逐个排队）', (() => {
  const bg = readFileSync(join(ROOT, 'background.js'), 'utf8');
  return /const PROBE_CONCURRENCY = 6/.test(bg) && /runProbe\(targets, PROBE_CONCURRENCY\)/.test(bg);
})(), true);
ok('镜像表写入已串行化（mutateMirrors 存在且探测收尾不再整表覆盖）', (() => {
  const bg = readFileSync(join(ROOT, 'background.js'), 'utf8');
  return /function mutateMirrors\(/.test(bg) && /mutateMirrors\(latest => latest\.map/.test(bg);
})());

/* 轮转挑目标：健康优先、坏镜像最多 1 个名额（不能全跳过，否则永远没机会恢复） */
const mkM = (i, healthy, last) => ({ id: 'm' + i, enabled: true, healthy, stats: { lastProbe: last } });
const nineHealthy = Array.from({ length: 9 }, (_, i) => mkM(i, true, i));
const threeSick = [mkM(90, false, 100), mkM(91, false, 300), mkM(92, false, 200)];
const pickedMix = MFL.pickProbeTargets(nineHealthy.concat(threeSick), 6);
eq('轮转总数不超过上限', pickedMix.length, 6);
eq('坏镜像每轮只占 1 个名额', pickedMix.filter(m => !m.healthy).length, 1);
eq('挑中的坏镜像是最久没测的那个', pickedMix.find(m => !m.healthy).id, 'm90');
eq('全健康时取满 6 个', MFL.pickProbeTargets(nineHealthy, 6).length, 6);
const allSick = Array.from({ length: 8 }, (_, i) => mkM(i, false, i));
eq('全坏时仍测 1 个（保留复活机会）', MFL.pickProbeTargets(allSick, 6).length, 1);
eq('停用的镜像不进入候选', MFL.pickProbeTargets([Object.assign(mkM(1, true, 0), { enabled: false })], 6).length, 0);
eq('探测失败时保留上次速度（源码守卫）', (() => {
  const bg = readFileSync(join(ROOT, 'background.js'), 'utf8');
  return /kbps: verdict\.ok \? Math\.round\(r\.result\.kbps\) : \(\(m\.stats && m\.stats\.kbps\) \|\| 0\)/.test(bg);
})(), true);

/* ------------------------------ 版本比较（检查更新用） ------------------------------ */
group('检查更新：版本比较');
ok('1.4.9 < 1.4.14（按数字段比较，不是字典序）', MFL.versionLt('1.4.9', '1.4.14'));
ok('1.4.14 < 1.5.0', MFL.versionLt('1.4.14', '1.5.0'));
ok('1.4.14 不小于自身', !MFL.versionLt('1.4.14', '1.4.14'));
ok('1.5.0 不小于 1.4.14', !MFL.versionLt('1.5.0', '1.4.14'));
ok('缺段补 0：1.4 < 1.4.1', MFL.versionLt('1.4', '1.4.1'));
ok('缺段补 0：1.4.0 与 1.4 相等', !MFL.versionLt('1.4.0', '1.4'));
ok('前导 v 也能比：v1.4.9 < 1.4.14', MFL.versionLt('v1.4.9', 'v1.4.14'));
eq('versionParts 拆数字段', JSON.stringify(MFL.versionParts('1.4.14')), '[1,4,14]');
eq('versionParts 非数字段按 0', JSON.stringify(MFL.versionParts('1.x.3')), '[1,0,3]');
ok('后台接入了检查更新消息', (() => {
  const bg = readFileSync(join(ROOT, 'background.js'), 'utf8');
  return /'check-update':/.test(bg) && /function checkUpdate\(/.test(bg) && /\/update/.test(bg);
})());
ok('设置页包含更新卡片与按钮', (() => {
  const html = readFileSync(join(ROOT, 'options/options.html'), 'utf8');
  const js = readFileSync(join(ROOT, 'options/options.js'), 'utf8');
  return html.includes('id="checkUpdate"') && html.includes('id="updateNotes"') && /loadUpdateInfo\(/.test(js);
})());

/* ---------------------------- 11. 远程清单安全加固 ---------------------------- */

group('11. 远程清单安全加固');
eq('地址：合法 https 通过', MFL.parseRemoteListUrl('https://raw.githubusercontent.com/a/b.json'), 'https://raw.githubusercontent.com/a/b.json');
eq('地址：http 拒绝', MFL.parseRemoteListUrl('http://example.com/a.json'), null);
eq('地址：javascript: 拒绝', MFL.parseRemoteListUrl('javascript:alert(1)'), null);
eq('地址：含用户名密码拒绝', MFL.parseRemoteListUrl('https://u:p@example.com/a.json'), null);
eq('地址：无点主机拒绝', MFL.parseRemoteListUrl('https://localhost/a.json'), null);
eq('地址：空白/空串拒绝', MFL.parseRemoteListUrl('   '), null);
eq('mirrorKey 规范化 base', MFL.mirrorKey({ base: 'https://A.example.com/foo/bar?x=1' }), 'https://a.example.com');
eq('uniqueMirrorId：不撞车保持原样', MFL.uniqueMirrorId([{ id: 'other' }], 'https://a-b.example'), 'a-b-example');
eq('uniqueMirrorId：撞车追加 -2', MFL.uniqueMirrorId([{ id: 'a-b-com' }], 'https://a.b.com'), 'a-b-com-2');
eq('uniqueMirrorId：连续撞车继续追加', MFL.uniqueMirrorId([{ id: 'a-b-com' }, { id: 'a-b-com-2' }], 'https://a.b.com'), 'a-b-com-3');
eq('canonicalize：键排序与嵌套数组稳定', MFL.canonicalizeJson({ b: 1, a: { d: 2, c: [3, 1] } }), '{"a":{"c":[3,1],"d":2},"b":1}');
eq('上限常量：输入条目上限 200', MFL.MAX_REMOTE_LIST_ITEMS, 200);
const capMk = i => ({ id: 'cap' + i, name: 'cap' + i, base: 'https://cap' + i + '.example', source: 'remote', enabled: true, healthy: true });
const capIn = ['https://new1.example', 'https://new2.example', 'https://new3.example'].map(b => ({ base: b }));
const capRes = MFL.syncMirrors(Array.from({ length: 99 }, (_, i) => capMk(i)), capIn, { allowDelete: true, maxTotal: 100 }, 1000, {});
eq('总量上限：已有 99 条时只新增 1 条', capRes.added, 1);
eq('总量上限：总量不超过 100', capRes.list.length, 100);
const capOver = MFL.syncMirrors(Array.from({ length: 101 }, (_, i) => capMk(i)), capIn, { allowDelete: true, maxTotal: 100 }, 1000, {});
eq('总量上限：已经超限则不再新增', capOver.added, 0);
const capNewId = capRes.list.find(m => m.base === 'https://new1.example');
ok('新增远程镜像 id 经过唯一化', !!capNewId && capNewId.id === 'new1-example');

// 生产公钥验签真实内置清单
const prodList = JSON.parse(readFileSync(join(ROOT, 'data', 'builtin-mirrors.json'), 'utf8'));
ok('内置清单带签名', !!(prodList.sig && prodList.sig.alg === MFL.LIST_SIGNING_ALG && prodList.sig.kid === MFL.LIST_SIGNING_KEY_ID));
let vSig = await MFL.verifyListSignature(prodList);
ok('内置清单用内置公钥验签通过', vSig.ok, JSON.stringify(vSig));
const prodBad = JSON.parse(JSON.stringify(prodList));
prodBad.mirrors[0].name = 'tampered';
vSig = await MFL.verifyListSignature(prodBad);
ok('内置清单被篡改后验签失败', !vSig.ok && vSig.reason === 'bad-signature', JSON.stringify(vSig));
const prodUnsigned = JSON.parse(JSON.stringify(prodList));
delete prodUnsigned.sig;
vSig = await MFL.verifyListSignature(prodUnsigned);
ok('未签名清单判为 unsigned', !vSig.ok && vSig.reason === 'unsigned', JSON.stringify(vSig));
const bgSrc = readFileSync(join(ROOT, 'background.js'), 'utf8');
ok('后台：直连候选先于镜像候选', bgSrc.includes("const candidates = [{ via: '直连', url: parsedUrl }];") &&
  bgSrc.indexOf("const candidates = [{ via: '直连'") < bgSrc.indexOf('candidates.push({ via: m.name'));
ok('后台：清单读取限额并验签', bgSrc.includes('readJsonLimited(res, LIST_MAX_BYTES)') && bgSrc.includes('verifyListSignature(data)'));
ok('后台：空清单/超限清单被拒绝', bgSrc.includes("skipped: 'empty'") && bgSrc.includes("skipped: 'too-many'"));
ok('后台：探测结果按 base 合并', bgSrc.includes('[MFL.mirrorKey(r.mirror), r]') && bgSrc.includes('base: MFL.mirrorKey(m), raw'));
ok('后台：内容脚本消息白名单与来源校验', bgSrc.includes('CONTENT_SCRIPT_TYPES') && bgSrc.includes('fromContentScript'));

/* ---------------------------- 12. 性能与瘦身回归 ---------------------------- */

group('12. 性能与瘦身回归');
ok('旧 auto-hash 模块已移除且不再被 manifest 加载', !existsSync(join(ROOT, 'lib', 'auto-hash.js')) &&
  !JSON.parse(readFileSync(join(ROOT, 'manifest.json'), 'utf8')).background.scripts.includes('lib/auto-hash.js'));
ok('core 不再导出旧 outbox 解析函数', typeof MFL.parseOutboxLine === 'undefined' &&
  typeof MFL.mergeOutbox === 'undefined' && typeof MFL.trimOutbox === 'undefined');
ok('配对：已有密钥不再重复 /pair，且同值不写 storage', bgSrc.includes('if ((await clientSecret()).trim()) return false;') &&
  bgSrc.includes('if (secret !== (await clientSecret()))') && bgSrc.includes('K.pairAttempt'));
ok('启动合并为单次调度（无并发 bootstrap(false)+bootstrap(true)）',
  bgSrc.includes('function scheduleBootstrap(full)') && bgSrc.includes('scheduleBootstrap(false);') &&
  !bgSrc.includes('bootstrap(false).catch'));
ok('规则信息未变化时不写 storage', bgSrc.includes("get([K.ruleFingerprint, 'ruleInfo'])") &&
  bgSrc.includes('if (!sameInfo)') && bgSrc.includes('const sameInfo'));
ok('/result 请求有 8 秒超时；poll-outbox 不再顺带 syncAlarms',
  bgSrc.includes("setTimeout(() => ctrl.abort(), 8000)") &&
  /'poll-outbox': async \(\) => \{[\s\S]*?pollResults\(true\)/.test(bgSrc) &&
  !/'poll-outbox': async \(\) => \{[\s\S]{0,200}syncAlarms\(\)/.test(bgSrc));
ok('raw 探测按 64 KB 封顶读取', bgSrc.includes('RAW_PROBE_BYTES') && bgSrc.includes('res.body.getReader()'));
ok('权限同步并行查询且仅在变化时 applyRules', bgSrc.includes('Promise.all(list.map(m => hasPermission(m.base)))') &&
  bgSrc.includes('const changed = await refreshPermissions();'));
ok('direct-status 默认走缓存（force 才强制）', bgSrc.includes('getDirectStatus(!!(msg && msg.force))'));
ok('自检上限引用 MFL.MAX_MIRRORS_TOTAL 而非硬编码 60',
  bgSrc.includes("MFL.MAX_MIRRORS_TOTAL") && !bgSrc.includes("上限 60"));
const optSrc = readFileSync(join(ROOT, 'options', 'options.js'), 'utf8');
ok('设置页权限诊断带缓存且并行查询、功能未开启不做诊断',
  optSrc.includes('let permCache') && optSrc.includes('Promise.all(shardOrigins.map') &&
  optSrc.includes('if (!rawOn && !hashOn)'));
const contentSrc = readFileSync(join(ROOT, 'content', 'content.js'), 'utf8');
ok('内容脚本观察器仅在启用时挂载并按新增节点过滤',
  contentSrc.includes('function startObserver()') && contentSrc.includes('function stopObserver()') &&
  contentSrc.includes('nodeHasLink(n)'));
const deco = contentSrc.slice(contentSrc.indexOf('function decorate'), contentSrc.indexOf('function scan'));
ok('内容脚本先校验 GitHub 链接再打标记',
  deco.indexOf('test(NORM(a.href))') >= 0 && deco.indexOf('test(NORM(a.href))') < deco.indexOf('setAttribute(MARK_ATTR'));
ok('校验页与弹窗复用 poll-outbox 返回的 hashState 并强制刷新直连状态',
  readFileSync(join(ROOT, 'verify', 'verify.js'), 'utf8').includes('loadHistory(p && p.hashState)') &&
  readFileSync(join(ROOT, 'popup', 'popup.js'), 'utf8').includes("type: 'direct-status', force: true"));

/* ---------------------- 13. 通用下载接管 / 嗅探 ---------------------- */

group('13. 通用下载接管 / 嗅探');
const hcMod = await import('../lib/header-cache.js');
const ssMod = await import('../lib/sniff-store.js');
const createHeaderCache = (hcMod.default || hcMod).createHeaderCache;
const createSniffStore = (ssMod.default || ssMod).createSniffStore;
const TK = over => Object.assign({ takeover: { mode: 'all-https', minBytes: 1024, excludeHosts: ['*.skip.test'], excludeExts: ['pdf'] } }, over || {});
ok('接管：普通 https 下载允许', MFL.shouldTakeoverDownload({ url: 'https://example.com/a.zip', filename: 'a.zip', size: 5000 }, TK()).take);
eq('接管：默认仅 GitHub 不接管', MFL.shouldTakeoverDownload({ url: 'https://example.com/a.zip', size: 5000 }, MFL.DEFAULT_SETTINGS).reason, 'mode');
eq('接管：GitHub 主机排除', MFL.shouldTakeoverDownload({ url: 'https://github.com/a/b/releases/download/v1/x.zip', size: 5000 }, TK()).reason, 'github');
eq('接管：镜像包装的 GitHub 链接排除', MFL.shouldTakeoverDownload({ url: 'https://ghfast.top/https://github.com/a/b/releases/download/v1/x.zip', size: 5000 }, TK()).reason, 'github');
eq('接管：http 排除', MFL.shouldTakeoverDownload({ url: 'http://example.com/a.zip', size: 5000 }, TK()).reason, 'scheme');
eq('接管：私网排除', MFL.shouldTakeoverDownload({ url: 'https://192.168.1.2/a.zip', size: 5000 }, TK()).reason, 'private-host');
eq('接管：排除域名通配', MFL.shouldTakeoverDownload({ url: 'https://a.skip.test/x.zip', size: 5000 }, TK()).reason, 'excluded-host');
eq('接管：排除扩展名', MFL.shouldTakeoverDownload({ url: 'https://x.com/a.pdf', filename: 'a.pdf', size: 5000 }, TK()).reason, 'excluded-ext');
eq('接管：小于阈值放行给浏览器', MFL.shouldTakeoverDownload({ url: 'https://x.com/a.zip', size: 100 }, TK()).reason, 'too-small');
eq('接管：未知大小仍接管', MFL.shouldTakeoverDownload({ url: 'https://x.com/a.zip', size: -1 }, TK()).take, true);
ok('私网判断：IPv6/回环/单标签', MFL.isPrivateHostLiteral('::1') && MFL.isPrivateHostLiteral('[fe80::1]') && MFL.isPrivateHostLiteral('intranet') && !MFL.isPrivateHostLiteral('8.8.8.8'));
ok('私网判断：尾部点与数字简写一律拦下',
  ['localhost.', 'printer.local.', '127.1', '0177.0.0.1', '0x7f.0.0.1', '127.0.0.1.', '127..0.1', '0']
    .every(h => MFL.isPrivateHostLiteral(h)) &&
  !MFL.isPrivateHostLiteral('example.com') && !MFL.isPrivateHostLiteral('8.8.8.8'));
ok('私网判断：严格四段公网 IPv4 放行、非法段拒绝',
  !MFL.isPrivateHostLiteral('1.1.1.1') && MFL.isPrivateHostLiteral('256.1.1.1'));
const takeoverOn = over => Object.assign({ enabled: true, takeover: { mode: 'all-https', minBytes: 0, excludeHosts: [], excludeExts: [] } }, over || {});
eq('接管：总开关关闭时不接管', MFL.shouldTakeoverDownload({ url: 'https://example.com/a.zip', size: 5000 }, takeoverOn({ enabled: false })).reason, 'inactive');
ok('生效时段判定（注入分钟数，不依赖运行时钟）',
  MFL.isTakeoverAllowedNow(takeoverOn({ activeWindow: { enabled: true, start: '20:00', end: '02:00' } }), 23 * 60) === true &&
  MFL.isTakeoverAllowedNow(takeoverOn({ activeWindow: { enabled: true, start: '20:00', end: '02:00' } }), 12 * 60) === false &&
  MFL.isTakeoverAllowedNow(takeoverOn({ activeWindow: { enabled: false } }), 12 * 60) === true);
const respHdrs = [{ name: 'Content-Disposition', value: 'attachment; filename="report.bin"' }, { name: 'Content-Length', value: '2048' }];
const rv = MFL.shouldTakeoverResponse({ url: 'https://dl.example.com/get', statusCode: 200, responseHeaders: respHdrs }, TK());
ok('Firefox 附件响应识别', rv.take && rv.fileName === 'report.bin' && rv.size === 2048);
ok('Firefox 普通 HTML 不接管', !MFL.shouldTakeoverResponse({ url: 'https://x.com/', statusCode: 200, responseHeaders: [{ name: 'content-type', value: 'text/html' }] }, TK()).take);
const respOff = MFL.shouldTakeoverResponse({ url: 'https://dl.example.com/get', statusCode: 200, responseHeaders: respHdrs }, takeoverOn({ enabled: false }));
ok('Firefox 附件：总开关关闭时不接管', !respOff.take && respOff.reason === 'inactive', JSON.stringify(respOff));
ok('响应头归一化导出可复用', MFL.headersToLowerMap([{ name: 'Content-Type', value: 'video/mp4' }])['content-type'] === 'video/mp4');
const hdr = MFL.sanitizeDispatchHeaders({ cookie: 'a=b', Referer: 'https://r/', 'X-Evil': '1', Authorization: 'Bearer\r\nX', Origin: 'https://p.test/' });
ok('请求头白名单与换行清洗', hdr.Cookie === 'a=b' && hdr.Referer === 'https://r/' && !('X-Evil' in hdr) && hdr.Authorization === 'Bearer X');
ok('请求头白名单不再透传 Origin', !('Origin' in hdr));
ok('嗅探分类：URL/MIME', MFL.classifySniffCandidate({ url: 'https://x.com/a/index.m3u8' }).type === 'hls' &&
  MFL.sniffTypeFromMime('video/mp4') === 'video' && MFL.sniffTypeFromMime('application/vnd.apple.mpegurl') === 'hls' &&
  !MFL.classifySniffCandidate({ url: 'http://x.com/a.mp4' }).ok && !MFL.classifySniffCandidate({ url: 'https://127.0.0.1/a.mp4' }).ok);

const hc = createHeaderCache({ ttlMs: 1000, maxEntries: 3 });
hc.put('r1', 'https://x.com/a.zip#frag', { cookie: 'c=1', referer: 'https://p/' }, 100);
ok('HeaderCache：按 requestId 消费且一次有效', JSON.stringify(hc.peekByRequest('r1', 200)) === JSON.stringify({ cookie: 'c=1', referer: 'https://p/' }) &&
  !!hc.consumeByRequest('r1', 300) && hc.consumeByRequest('r1', 400) === null);
hc.put(undefined, 'https://x.com/b.zip', { cookie: 'c=2' }, 100);
ok('HeaderCache：按 URL 消费', hc.takeByUrl('https://x.com/b.zip', 500).cookie === 'c=2' && hc.takeByUrl('https://x.com/b.zip', 600) === null);
hc.put('r2', 'https://x.com/c.zip', { cookie: 'c=3' }, 100);
ok('HeaderCache：过期失效', hc.takeByUrl('https://x.com/c.zip', 2000) === null);

const ss = createSniffStore({ maxPerTab: 2, ttlMs: 1000 });
const c1 = ss.add({ url: 'https://v.example.com/a.mp4', tabId: 7, kind: 'video', from: 'net' }, 100);
const c1b = ss.add({ url: 'https://v.example.com/a.mp4#x', tabId: 7, kind: 'video', mime: 'video/mp4', size: 999, from: 'net' }, 150);
ok('SniffStore：同 URL 合并去重', c1b.added === false && ss.list(7, 160).length === 1 && ss.list(7, 160)[0].size === 999);
ss.add({ url: 'https://v.example.com/b.m3u8', tabId: 7, kind: 'hls' }, 170);
ss.add({ url: 'https://v.example.com/c.zip', tabId: 7, kind: 'archive' }, 180);
ok('SniffStore：单页上限淘汰最旧', ss.list(7, 190).length === 2 && !ss.list(7, 190).some(x => x.url.endsWith('a.mp4')));
ok('SniffStore：TTL 过期', ss.list(7, 5000).length === 0);
const ss2 = createSniffStore({ maxPerTab: 5, ttlMs: 10000 });
ss2.add({ url: 'https://v.example.com/z.zip', tabId: 3, kind: 'archive' }, 100);
const snap = ss2.serialize(150);
const ss3 = createSniffStore({ maxPerTab: 5, ttlMs: 10000 });
ss3.hydrate(snap, 200);
ok('SniffStore：serialize/hydrate 往返', ss3.list(3, 300).length === 1 && ss3.list(3, 300)[0].url === 'https://v.example.com/z.zip');
ok('SniffStore：清理标签页', ss3.clearTab(3) === 1 && ss3.list(3, 300).length === 0);

const optSrcNew = readFileSync(join(ROOT, 'options', 'options.js'), 'utf8');
const optHtmlNew = readFileSync(join(ROOT, 'options', 'options.html'), 'utf8');
ok('设置页不再编辑 exe 配置（无保存/探测/令牌输入）', !optSrcNew.includes("svcRequest('POST'") && !optHtmlNew.includes('svcSave') &&
  !optHtmlNew.includes('svcGopeedPath') && !optHtmlNew.includes('svcApiToken'));
ok('设置页提供下载接管与嗅探设置', optHtmlNew.includes('takeoverMode') && optHtmlNew.includes('sniffEnabled') &&
  optHtmlNew.includes('ctxMenuEnabled') && optSrcNew.includes('ext.permissions.request(req)'));
ok('后台：generic dispatch 与能力检测', bgSrc.includes("kind: 'generic'") && bgSrc.includes("caps.indexOf('dispatch-generic')") &&
  bgSrc.includes('WR.onBeforeSendHeaders.addListener'));
ok('后台：Chrome downloads 接管、右键菜单与嗅探', bgSrc.includes('function takeoverDownloadById') &&
  bgSrc.includes("'mfl-download'") && bgSrc.includes('function syncSniffScripts') && bgSrc.includes("'sniff-candidate'"));
ok('后台：冷启动事件 await 设置而非依赖 null 快照',
  bgSrc.includes('function loadSettingsCached()') && bgSrc.includes('await loadSettingsCached()') &&
  !bgSrc.includes('if (!s || !(s.takeover && s.takeover.mode === \'all-https\')) return;\n    takeoverDownloadById'));
ok('后台：嗅探脚本用 getRegisteredContentScripts 避免重复注册并显式注销',
  bgSrc.includes('getRegisteredContentScripts') && bgSrc.includes('persistAcrossSessions: false') &&
  !bgSrc.includes("world: 'MAIN'") && bgSrc.includes("reason: 'sniff-disabled'"));
ok('后台：Firefox 阻塞监听先 removeListener 再重挂',
  bgSrc.includes('firefoxBlockingHandler') && bgSrc.includes('removeListener(firefoxBlockingHandler)'));
ok('后台：嗅探过滤 Content-Range/分片且右键菜单用会话状态防重建',
  bgSrc.includes("if (h['content-range']) return;") && bgSrc.includes('CTX_MENU_SESSION_KEY') &&
  bgSrc.includes('removeAllContextMenus'));
const mfNow = JSON.parse(readFileSync(join(ROOT, 'manifest.json'), 'utf8'));
ok('manifest：contextMenus/scripting/新模块，且不再暴露 MAIN world 资源', mfNow.permissions.includes('contextMenus') &&
  mfNow.optional_permissions.includes('scripting') && !('web_accessible_resources' in mfNow) &&
  mfNow.background.scripts.includes('lib/header-cache.js') && mfNow.background.scripts.includes('lib/sniff-store.js'));
ok('构建脚本：不再复制 inject 目录，Firefox 仍加 webRequestBlocking',
  !readFileSync(join(ROOT, 'build.mjs'), 'utf8').includes("'inject'") &&
  readFileSync(join(ROOT, 'build.mjs'), 'utf8').includes('webRequestBlocking'));
const bridgeSrcNew = readFileSync(join(ROOT, 'content', 'sniff-bridge.js'), 'utf8');
ok('嗅探只保留隔离世界桥接，不再注入页面脚本或 postMessage 转发',
  existsSync(join(ROOT, 'content', 'sniff-bridge.js')) && !existsSync(join(ROOT, 'inject')) &&
  !bridgeSrcNew.includes("addEventListener('message'") && !bridgeSrcNew.includes('postMessage'));

/* -------------------------------- 汇总 -------------------------------- */

console.log('\n' + '─'.repeat(52));
console.log(`通过 ${pass}  失败 ${fail}`);
if (fail) {
  console.log('\n失败项：');
  failures.forEach(f => console.log('  ✗ ' + f));
  process.exit(1);
}
console.log('全部通过');
