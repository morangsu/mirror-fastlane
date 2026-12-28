/* 镜像快车道 - 资源嗅探页面注入（MAIN world）
 * 仅在用户开启「资源嗅探」并授予 https 全站权限后由后台动态注册。
 * 只旁路记录媒体/压缩包请求 URL 并通过 postMessage 回传，不修改页面行为与响应内容。
 */
(function () {
  'use strict';
  if (window.__mflSniffHook) return;
  window.__mflSniffHook = true;

  var EXT_RE = /\.(m3u8|mpd|mp4|m4v|webm|mov|mkv|mp3|m4a|flac|aac|ogg|wav|zip|rar|7z|tar|gz|tgz|iso|apk|exe|msi)(\?|#|$)/i;

  function report(url, from) {
    try {
      if (!url || typeof url !== 'string') return;
      if (url.length > 4096) url = url.slice(0, 4096);
      if (!/^https?:\/\//i.test(url)) return;
      if (!EXT_RE.test(url)) return;
      window.postMessage({ __mflSniff: 1, url: url, from: from || 'hook' }, '*');
    } catch (e) { /* 绝不影响页面 */ }
  }

  try {
    var origFetch = window.fetch;
    if (typeof origFetch === 'function') {
      window.fetch = function (input) {
        try {
          var u = typeof input === 'string' ? input : (input && input.url);
          report(u, 'fetch');
        } catch (e) { /* ignore */ }
        return origFetch.apply(this, arguments);
      };
    }
  } catch (e) { /* ignore */ }

  try {
    var origOpen = XMLHttpRequest.prototype.open;
    XMLHttpRequest.prototype.open = function (method, url) {
      try { report(typeof url === 'string' ? url : (url && url.href), 'xhr'); } catch (e) { /* ignore */ }
      return origOpen.apply(this, arguments);
    };
  } catch (e) { /* ignore */ }

  try {
    var desc = Object.getOwnPropertyDescriptor(HTMLMediaElement.prototype, 'src');
    if (desc && typeof desc.set === 'function') {
      Object.defineProperty(HTMLMediaElement.prototype, 'src', {
        configurable: true,
        enumerable: desc.enumerable,
        get: desc.get,
        set: function (v) {
          try { report(v, 'media'); } catch (e) { /* ignore */ }
          return desc.set.call(this, v);
        },
      });
    }
  } catch (e) { /* ignore */ }

  try {
    window.addEventListener('load', function () {
      try {
        var list = performance.getEntriesByType('resource') || [];
        for (var i = 0; i < list.length; i++) report(list[i].name, 'perf');
      } catch (e) { /* ignore */ }
    }, { once: true });
  } catch (e) { /* ignore */ }
})();
