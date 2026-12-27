#!/usr/bin/env node
/* 给清单文件签名 / 验签。
 *
 *   node tools/sign-mirrors.mjs --key-file <私钥文件> [--in <file>] [--out <file>]
 *   node tools/sign-mirrors.mjs --verify [--in <file>]
 *
 * 默认处理 data/builtin-mirrors.json（原地替换，保留 updated 字段）。
 * 私钥也可通过环境变量 MFL_LIST_SIGNING_KEY（PKCS#8 base64）提供。
 * 验签固定使用 lib/core.js 内置的公钥（生产公钥）。
 */
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';
import { loadPrivateKey, signMirrorsDoc, KEY_FILE_ARG } from './list-signing.mjs';

const require = createRequire(import.meta.url);
const MFL = require('../lib/core.js');
const ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);
function arg(name) {
  const i = args.indexOf(name);
  if (i < 0) return null;
  if (!args[i + 1]) { console.error('[sign-mirrors] ' + name + ' 后面要跟取值'); process.exit(1); }
  return args[i + 1];
}
const inPath = path.resolve(process.cwd(), arg('--in') || path.join(ROOT, 'data', 'builtin-mirrors.json'));
const outPath = path.resolve(process.cwd(), arg('--out') || inPath);
const keyFile = arg(KEY_FILE_ARG);

let doc;
try {
  doc = JSON.parse(fs.readFileSync(inPath, 'utf8'));
} catch (e) {
  console.error('[sign-mirrors] 读不到或解析失败 ' + inPath + '：' + e.message);
  process.exit(1);
}

if (args.includes('--verify')) {
  const r = await MFL.verifyListSignature(doc);
  if (!r.ok) {
    console.error('[sign-mirrors] 验签失败：' + r.reason);
    process.exit(1);
  }
  console.log('[sign-mirrors] 验签通过：' + inPath + '（kid ' + doc.sig.kid + '）');
} else {
  try {
    const { key, publicJwk } = await loadPrivateKey({ keyFile: keyFile ? path.resolve(process.cwd(), keyFile) : null });
    const signed = await signMirrorsDoc(doc, key);
    // 自检：优先用内置生产公钥验；不匹配时再用派生公钥自检（仅测试钥匙会出现）
    const check = await MFL.verifyListSignature(signed);
    if (!check.ok) {
      const self = await MFL.verifyListSignature(signed, { jwk: publicJwk, kid: signed.sig.kid });
      if (!self.ok) throw new Error('签名自检失败：' + self.reason);
      console.warn('[sign-mirrors] 注意：所用私钥与内置生产公钥不匹配（仅测试钥匙才会这样），扩展不会接受该签名');
    }
    fs.writeFileSync(outPath, JSON.stringify(signed, null, 2) + '\n', 'utf8');
    console.log('[sign-mirrors] 已签名：' + outPath + '（kid ' + signed.sig.kid + '）');
  } catch (e) {
    console.error('[sign-mirrors] 签名失败：' + e.message);
    process.exit(1);
  }
}
