/* 镜像快车道 - 资源嗅探页面桥接（隔离 world，仅嗅探开启时动态注册）
 * 只扫描 DOM（video/audio/source/a）与 performance 资源条目，去重后发给后台；
 * 不注入页面 MAIN world、不改写页面 JS，避免触发站点兼容/反爬问题。
 */
(function () {
  'use strict';
  if (window.__mflSniffBridge) return;
  window.__mflSniffBridge = true;

  const ext = (typeof browser !== 'undefined' && browser.runtime) ? browser : chrome;
  const EXT_RE = /\.(m3u8|mpd|mp4|m4v|webm|mov|mkv|mp3|m4a|flac|aac|ogg|wav|zip|rar|7z|tar|gz|tgz|iso|apk|exe|msi)(\?|#|$)/i;
  const seen = new Set();
  const MAX_REPORT = 80;

  function report(url, extra) {
    try {
      if (!url || typeof url !== 'string') return;
      if (!/^https:\/\//i.test(url)) return;
      if (url.length > 4096) url = url.slice(0, 4096);
      if (seen.has(url) || seen.size >= MAX_REPORT) return;
      seen.add(url);
      const msg = Object.assign({
        type: 'sniff-candidate',
        url,
        pageUrl: location.href,
        pageTitle: document.title || '',
        from: 'dom',
      }, extra || {});
      ext.runtime.sendMessage(msg).catch(() => {});
    } catch (e) { /* ignore */ }
  }

  function scanDom() {
    try {
      document.querySelectorAll('video, audio').forEach(el => {
        if (el.currentSrc) report(el.currentSrc, { from: 'dom' });
        else if (el.src) report(el.src, { from: 'dom' });
      });
      document.querySelectorAll('video source, audio source').forEach(el => {
        if (el.src) report(el.src, { from: 'dom' });
      });
      document.querySelectorAll('a[href]').forEach(a => {
        const href = a.href;
        if (href && EXT_RE.test(href) && /^https:\/\//i.test(href)) report(href, { from: 'dom' });
      });
      const entries = (performance && performance.getEntriesByType) ? performance.getEntriesByType('resource') : [];
      for (const e of entries) {
        if (e && EXT_RE.test(e.name || '')) report(e.name, { from: 'perf' });
      }
    } catch (e) { /* ignore */ }
  }

  let timer = null;
  function scheduleScan() {
    if (timer) clearTimeout(timer);
    timer = setTimeout(scanDom, 400);
  }

  function nodeInteresting(node) {
    if (!node || node.nodeType !== 1) return false;
    try {
      if (node.matches && node.matches('video, audio, source, a[href]')) return true;
      return !!(node.querySelector && node.querySelector('video, audio, source, a[href]'));
    } catch { return false; }
  }

  try {
    const mo = new MutationObserver(muts => {
      for (const m of muts) {
        if (m.type !== 'childList') continue;
        for (const n of m.addedNodes) {
          if (nodeInteresting(n)) { scheduleScan(); return; }
        }
      }
    });
    mo.observe(document.documentElement, { childList: true, subtree: true });
  } catch (e) { /* ignore */ }

  scanDom();
  setTimeout(scanDom, 1500);
  window.addEventListener('popstate', scheduleScan);
  document.addEventListener('turbo:load', scheduleScan);
  document.addEventListener('yt-navigate-finish', scheduleScan);
})();
