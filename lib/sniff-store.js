/* 镜像快车道 - 资源嗅探候选存储（纯逻辑，可单测）
 * 按标签页保存候选资源，按规范化 URL 去重、按标签页限流、带 TTL。
 * 后台把 serialize() 写入 storage.session，SW 重启后 hydrate() 恢复。
 */
(function (root, factory) {
  const api = factory();
  if (typeof module === 'object' && module.exports) module.exports = api;
  else root.MFLSniffStore = api;
})(typeof globalThis !== 'undefined' ? globalThis : this, function () {
  'use strict';

  function normUrl(raw) {
    try {
      const u = new URL(String(raw || '').trim());
      if (u.protocol !== 'https:') return '';
      if (u.username || u.password) return '';
      u.hash = '';
      return u.href;
    } catch { return ''; }
  }

  function hashId(s) {
    let h = 2166136261;
    for (let i = 0; i < s.length; i++) {
      h ^= s.charCodeAt(i);
      h = Math.imul(h, 16777619);
    }
    return (h >>> 0).toString(36);
  }

  function createSniffStore(opts) {
    const o = opts || {};
    const maxPerTab = Number(o.maxPerTab) > 0 ? Number(o.maxPerTab) : 50;
    const ttlMs = Number(o.ttlMs) > 0 ? Number(o.ttlMs) : 30 * 60 * 1000;
    const maxTotal = Number(o.maxTotal) > 0 ? Number(o.maxTotal) : 400;
    const items = new Map();   // id -> candidate

    function prune(now) {
      const t = Number.isFinite(now) ? now : Date.now();
      for (const [id, it] of items) if (it.expiresAt <= t) items.delete(id);
      if (items.size > maxTotal) {
        const sorted = Array.from(items.values()).sort((a, b) => a.ts - b.ts);
        for (let i = 0; i < sorted.length - maxTotal; i++) items.delete(sorted[i].id);
      }
    }

    function trimTab(tabId, now) {
      const t = Number.isFinite(now) ? now : Date.now();
      const mine = Array.from(items.values()).filter(x => x.tabId === tabId).sort((a, b) => a.ts - b.ts);
      while (mine.length > maxPerTab) items.delete(mine.shift().id);
    }

    function sanitizeCandidate(raw, now) {
      const c = raw || {};
      const url = normUrl(c.url);
      if (!url) return null;
      const tabId = Number(c.tabId);
      if (!Number.isFinite(tabId) || tabId < 0) return null;
      const ts = Number.isFinite(Number(c.ts)) && Number(c.ts) > 0 ? Number(c.ts) : now;
      const kind = String(c.kind || 'other').slice(0, 16);
      const id = hashId(tabId + '|' + url);
      return {
        id,
        url,
        tabId,
        pageUrl: String(c.pageUrl || '').slice(0, 2048),
        pageTitle: String(c.pageTitle || '').slice(0, 200),
        kind,
        mime: String(c.mime || '').slice(0, 120),
        size: Number.isFinite(Number(c.size)) ? Number(c.size) : -1,
        fileName: String(c.fileName || '').slice(0, 200),
        from: String(c.from || 'net').slice(0, 12),
        ts,
        expiresAt: ts + ttlMs,
      };
    }

    function add(raw, now) {
      const t = Number.isFinite(now) ? now : Date.now();
      prune(t);
      const cand = sanitizeCandidate(raw, t);
      if (!cand) return { added: false, id: '' };
      const prev = items.get(cand.id);
      if (prev) {
        // 同 URL 合并更完整的信息（MIME / 大小 / 文件名 / 页面标题），刷新时间戳
        if (cand.mime && !prev.mime) prev.mime = cand.mime;
        if (cand.size > 0) prev.size = cand.size;
        if (cand.fileName && (!prev.fileName || cand.fileName.length > prev.fileName.length)) prev.fileName = cand.fileName;
        if (cand.pageUrl && !prev.pageUrl) prev.pageUrl = cand.pageUrl;
        if (cand.pageTitle && !prev.pageTitle) prev.pageTitle = cand.pageTitle;
        if (cand.from && prev.from !== cand.from) prev.from = cand.from;
        if (cand.kind && cand.kind !== 'other') prev.kind = cand.kind;
        prev.ts = Math.max(prev.ts, cand.ts);
        prev.expiresAt = prev.ts + ttlMs;
        items.set(prev.id, prev);
        return { added: false, id: prev.id };
      }
      items.set(cand.id, cand);
      trimTab(cand.tabId, t);
      return { added: true, id: cand.id };
    }

    function list(tabId, now) {
      const t = Number.isFinite(now) ? now : Date.now();
      prune(t);
      return Array.from(items.values())
        .filter(x => x.tabId === Number(tabId))
        .sort((a, b) => b.ts - a.ts);
    }

    function get(id, now) {
      prune(now);
      return items.get(String(id)) || null;
    }

    function remove(id) {
      return items.delete(String(id));
    }

    function clearTab(tabId) {
      let n = 0;
      for (const [id, it] of items) {
        if (it.tabId === Number(tabId)) { items.delete(id); n++; }
      }
      return n;
    }

    function clearAll() {
      const n = items.size;
      items.clear();
      return n;
    }

    function serialize(now) {
      prune(now);
      return Array.from(items.values());
    }

    function hydrate(arr, now) {
      const t = Number.isFinite(now) ? now : Date.now();
      items.clear();
      if (!Array.isArray(arr)) return 0;
      for (const raw of arr) {
        const cand = sanitizeCandidate(raw, t);
        if (!cand || cand.expiresAt <= t) continue;
        items.set(cand.id, cand);
      }
      prune(t);
      return items.size;
    }

    function count(tabId, now) {
      return list(tabId, now).length;
    }

    return { add, list, get, remove, clearTab, clearAll, serialize, hydrate, count };
  }

  return { createSniffStore, normUrl, hashId };
});
