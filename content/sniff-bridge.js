/* 镜像快车道 - 资源嗅探页面桥接（隔离 world，仅嗅探开启时动态注册）
 * 收集 DOM 中的媒体/压缩包链接与 MAIN world hook 的 postMessage 上报，去重后发给后台。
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

  // MAIN world hook → window.postMessage → 这里校验来源后转发
  window.addEventListener('message', ev => {
    if (ev.source !== window) return;
    const d = ev.data;
    if (!d || d.__mflSniff !== 1 || typeof d.url !== 'string') return;
    if (!/^https:\/\//i.test(d.url)) return;
    report(d.url, { from: 'hook' });
  });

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
