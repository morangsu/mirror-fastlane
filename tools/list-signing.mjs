/* 远程镜像清单签名工具（Node 端）：ECDSA P-256 / SHA-256，WebCrypto 实现。
 * 私钥来源：环境变量 MFL_LIST_SIGNING_KEY（PKCS#8 DER 的 base64）或 --key-file。
 * 私钥绝不写进仓库；对应的公钥内置在 lib/core.js 的 LIST_SIGNING_PUBLIC_JWK。
 */
import { readFileSync } from 'node:fs';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const MFL = require('../lib/core.js');

export const KEY_ENV = 'MFL_LIST_SIGNING_KEY';
export const KEY_FILE_ARG = '--key-file';

/** 读取并导入私钥，返回 { key, publicJwk }；publicJwk 用于用同一把钥匙自检已有签名 */
export async function loadPrivateKey(opts) {
  const o = opts || {};
  let b64 = String(o.keyBase64 || process.env[KEY_ENV] || '').trim();
  if (!b64 && o.keyFile) {
    try { b64 = readFileSync(o.keyFile, 'utf8'); }
    catch (e) { throw new Error('读不到签名私钥文件 ' + o.keyFile + '：' + e.message); }
  }
  b64 = b64.replace(/\s+/g, '');
  if (!b64) {
    throw new Error('缺少清单签名私钥：设置环境变量 ' + KEY_ENV + ' 或传 ' + KEY_FILE_ARG + ' <path>');
  }
  if (!/^[A-Za-z0-9+/]+={0,2}$/.test(b64)) throw new Error('签名私钥不是合法 base64');
  const der = Buffer.from(b64, 'base64');
  if (!der.length) throw new Error('签名私钥为空');
  let key;
  try {
    key = await crypto.subtle.importKey(
      'pkcs8', der, { name: 'ECDSA', namedCurve: 'P-256' }, true, ['sign']);
  } catch (e) {
    throw new Error('签名私钥无法导入（需要 ECDSA P-256 PKCS#8 base64）：' + e.message);
  }
  const full = await crypto.subtle.exportKey('jwk', key);
  const publicJwk = { kty: full.kty, crv: full.crv, x: full.x, y: full.y };
  return { key, publicJwk };
}

/** 给清单对象签名：签名覆盖除顶层 sig 外的规范化 JSON，返回带 sig 的新对象 */
export async function signMirrorsDoc(doc, key, kid) {
  if (!doc || typeof doc !== 'object' || Array.isArray(doc)) throw new Error('待签名清单必须是 JSON 对象');
  const out = {};
  for (const k of Object.keys(doc)) if (k !== 'sig') out[k] = doc[k];
  const payload = new TextEncoder().encode(MFL.listSigningPayload(out));
  const sigBuf = await crypto.subtle.sign({ name: 'ECDSA', hash: 'SHA-256' }, key, payload);
  out.sig = {
    alg: MFL.LIST_SIGNING_ALG,
    kid: kid || MFL.LIST_SIGNING_KEY_ID,
    value: Buffer.from(sigBuf).toString('base64'),
  };
  return out;
}
