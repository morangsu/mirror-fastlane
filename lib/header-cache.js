/* 镜像快车道 - 请求头内存缓存（仅 Service Worker / 事件页内存，不落盘）
 * 下载接管与嗅探在 webRequest.onBeforeSendHeaders 中记录 Cookie/Referer 等，
 * 交给 /dispatch 时按 requestId 或 URL 取出并立即消费（take），TTL 默认 60 秒。
 */
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.MFLHeaderCache = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  function keyOf(url) {
    try {
      const u = new URL(String(url));
      u.hash = '';
      return u.href;
    } catch { return ''; }
  }

  function createHeaderCache(opts) {
    const o = opts || {};
    const ttlMs = Number(o.ttlMs) > 0 ? Number(o.ttlMs) : 60000;
    const maxEntries = Number(o.maxEntries) > 0 ? Number(o.maxEntries) : 60;
    const byReq = new Map();   // requestId -> { url, headers, ts }
    const byUrl = new Map();   // urlKey -> { headers, ts }

    function prune(now) {
      const t = Number.isFinite(now) ? now : Date.now();
      for (const [k, e] of byReq) if (t - e.ts > ttlMs) byReq.delete(k);
      for (const [k, e] of byUrl) if (t - e.ts > ttlMs) byUrl.delete(k);
      while (byReq.size > maxEntries) byReq.delete(byReq.keys().next().value);
      while (byUrl.size > maxEntries) byUrl.delete(byUrl.keys().next().value);
    }

    function cleanHeaders(headers) {
      const out = {};
      if (!headers || typeof headers !== 'object') return out;
      let n = 0;
      for (const k of Object.keys(headers)) {
        if (n >= 24) break;
        let v = headers[k];
        if (Array.isArray(v)) v = v.join('; ');
        if (typeof v !== 'string') continue;
        v = v.replace(/[\r\n]+/g, ' ').trim();
        if (!v || v.length > 8192) continue;
        out[String(k).toLowerCase()] = v;
        n++;
      }
      return out;
    }

    /** 记录一次请求的请求头；requestId 可缺省（仅按 URL 查找） */
    function put(requestId, url, headers, now) {
      const key = keyOf(url);
      if (!key) return false;
      const t = Number.isFinite(now) ? now : Date.now();
      const h = cleanHeaders(headers);
      if (!Object.keys(h).length) return false;
      const entry = { url: key, headers: h, ts: t };
      if (requestId !== undefined && requestId !== null && String(requestId) !== '') {
        byReq.set(String(requestId), entry);
      }
      const prev = byUrl.get(key);
      if (prev) byUrl.delete(key);   // 重新插入，保持 Map 顺序 = 最近使用
      byUrl.set(key, { headers: h, ts: t });
      prune(t);
      return true;
    }

    /** 按 requestId 取（不消费，便于响应阶段判断后再决定） */
    function peekByRequest(requestId, now) {
      prune(now);
      const e = byReq.get(String(requestId));
      return e ? Object.assign({}, e.headers) : null;
    }

    /** 按 requestId 消费：取出后删除 requestId 索引（URL 索引留给后续可能的兜底查找） */
    function consumeByRequest(requestId, now) {
      prune(now);
      const k = String(requestId);
      const e = byReq.get(k);
      if (!e) return null;
      byReq.delete(k);
      return Object.assign({}, e.headers);
    }

    /** 按 URL 消费：取出后删除（通常用于 downloads/嗅探 候选的下载） */
    function takeByUrl(url, now) {
      prune(now);
      const key = keyOf(url);
      const e = byUrl.get(key);
      if (!e) return null;
      byUrl.delete(key);
      // 同步清掉指向该 URL 的 requestId 索引，避免重复消费
      for (const [rid, r] of byReq) if (r.url === key) byReq.delete(rid);
      return Object.assign({}, e.headers);
    }

    function clear() { byReq.clear(); byUrl.clear(); }
    function size() { return { byRequest: byReq.size, byUrl: byUrl.size }; }

    return { put, peekByRequest, consumeByRequest, takeByUrl, clear, size };
  }

  return { createHeaderCache, keyOf };
});
