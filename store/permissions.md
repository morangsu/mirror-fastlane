# Partner Center · Privacy 页逐框填写

> 对应截图里的 7 个输入框，全部英文（审核员看英文更稳），每框都在 1000 字符以内。
> 直接整段复制，不要带反引号或列表符号之外的格式。

### Single purpose description

```
Mirror Fastlane has exactly one purpose: when the user opens a GitHub download link (release asset or source archive), the extension rewrites that request to a mirror host — one the user has added, or one the extension has measured as reachable — and shows on the page which mirror is serving the file.

It does nothing beyond that: it does not proxy browsing or change the user's IP, it does not modify page content except inserting a small "mirror" badge next to download links, it collects no data, and it runs on no site other than GitHub.
```

（543 字符）

### storage justification

```
Stores the extension's own configuration and measurement state on the user's device: on/off switch, probe mode and interval, optional active-hours window, optional hash-verification flags and a user-supplied read-only GitHub token, a locally generated shared secret used only to authenticate to the optional local companion service, the mirror list (built-in plus any mirrors the user added), and the last measured speed/latency per mirror.

All of it lives in browser-local storage; nothing is uploaded, synced or shared. Without this permission the extension would forget the user's configuration and mirror ranking on every restart, and the "one click to enable" flow could not work.
```

（约 700 字符）

### alarms justification

```
Used only for timing local housekeeping, never for background network work of its own:

- when the user explicitly selects the "scheduled" probe mode, to trigger a speed test every N minutes (minimum 15);
- a 5-minute tick that re-evaluates the active-hours boundary, so rewriting starts and stops on time instead of waiting for the next page load;
- a 1-minute loopback result poll (`http://127.0.0.1:19317/result`), created ONLY when the user's local Mirror Fastlane companion service is reachable, to show hash-verification results in the popup and as a notification. Never scheduled by default.

The default "on-demand" mode uses no timers at all.
```

（约 620 字符）

### downloads justification

```
Used only to observe download lifecycle events (`downloads.onChanged`).

By default the extension only observes download lifecycle events (an interrupted download, excluding user cancellation / browser shutdown, lowers that mirror's health score). GitHub downloads are handed directly to the user-installed local companion service over loopback, which creates the download in Gopeed and verifies its SHA-256; no task file is written to the download directory and download content is never read.

When the user explicitly enables the optional "All HTTPS sites" download takeover (off by default; requires separate optional permissions), the extension also pauses a new browser download, sends its URL/headers to the local companion service (127.0.0.1:19317) so Gopeed can download it, and then cancels and erases that browser download item; if the local service is unavailable or returns an error, the download is resumed in the browser instead. GitHub downloads continue to use the existing mirror + hash verification flow and are not taken over by this path.
```

（约 500 字符）

### declarativeNetRequest justification

```
Used to perform the extension's single purpose: redirecting requests whose URL matches GitHub release-asset or codeload archive patterns to the chosen mirror, e.g.
https://github.com/o/r/releases/download/v1/a.zip  →  https://<mirror>/https://github.com/o/r/releases/download/v1/a.zip

The rules are generated locally at runtime from the user's mirror list and the measured ranking (1-2 rules total). The extension does not read request bodies, does not inject scripts and does not modify responses; there is no static ruleset that could affect other sites. Without this permission the extension cannot function.
```

（612 字符）

### Host permission justification

```
Required hosts — the only two the extension touches automatically:

• https://github.com/* — (a) the content script that inserts a "mirror" badge next to release download links and shows a click toast; (b) so the redirect rules apply to requests initiated on github.com.
• https://codeload.github.com/* — the same rewriting for source archives (feature off by default).

Optional host permission https://*/* is NOT granted at install. It is requested per-origin from the options page, only for mirror domains the user adds, and only to run speed tests against them. Declining it does not break the core feature: rewriting works without host access to the mirror, the extension simply cannot rank mirrors automatically.

• https://raw.githubusercontent.com/* — also covered by that optional permission, requested only when the user turns on "accelerate raw files". Chrome requires host permission for the URL being redirected; without it the raw rules are not generated at all. Declining it leaves release/archives rewriting untouched.
• The hosts of the current raw shards (up to 5 concrete origins, never a wildcard for all sites) — requested in the same user gesture. Chrome only dispatches the completion/error event of a rewritten request when the extension also has host permission for the mirror host; without it the extension cannot tell whether a raw request succeeded, and counts the request as "unobservable" instead of "failed". The optional "Authorize raw shards" button re-requests them when the shard list changes.
• webRequest — an OPTIONAL API permission, never requested at install. When the user enables raw acceleration, the extension asks for it in that same user gesture and uses it strictly for observation: URL and status code only, no blocking, no request body, no response body. On browsers that cannot grant it at runtime, raw acceleration still works and only the failure-rate statistics are unavailable.

• https://api.github.com/* — also covered by that optional permission, but requested separately and dynamically only when the user enables hash verification. The extension then makes a read-only GET for the release asset's official SHA-256 digest; it never writes to GitHub and never uses this origin for mirror probing. It is not granted at install, and declining it disables hash verification while leaving rewriting untouched. On Firefox, every permission request is issued directly inside the click handler with no prior await: Firefox discards the user gesture as soon as the handler yields, which would otherwise make the request fail silently. A user-supplied read-only token, if any, is sent only in the Authorization header of that request.
```

（718 字符）

### notifications justification（optional，如商店单列则填）

```
An OPTIONAL API permission, never requested at install. It can be granted so a new hash-verification result from the user-installed local companion service is shown as a browser notification. The notification contains only the filename and a pass/fail verdict; nothing is uploaded. Declining it leaves rewriting, hash verification and the popup status display fully functional.
```

（约 490 字符）

### Justification（Remote code = No 时）

```
No remote code. Every executable line ships inside the package: no eval, no new Function, no remote <script>, no runtime-fetched WASM.

The only remote data is an optional mirror list, which is parsed as JSON with a field whitelist (https URLs only) and never executed. A repository test scans all sources and fails if eval / new Function / remote script tags / hardcoded tokens appear.
```

（386 字符）

---

## 2026-12-28 新增：通用下载接管与资源嗅探（可选功能）

以下权限均为**可选、默认不申请**；仅当用户在设置页主动选择「所有 https 网站下载」或开启「资源嗅探」时，才在点击手势中请求。拒绝不影响 GitHub 镜像、哈希校验等原有功能。

### contextMenus

```
Adds one context-menu item ("Download with Mirror Fastlane (Gopeed)") on links, videos, audio and images. Clicking it sends the chosen URL to the local companion service; it performs no action unless the user clicks it.
```

### Optional webRequest / scripting / webRequestBlocking and https://*/* host permission

```
Requested only from a user click when the user enables download takeover for all HTTPS sites or enables resource sniffing:
- webRequest: observe request headers (Cookie/Referer/Authorization/User-Agent/Accept/Accept-Language; Origin is not forwarded) for the download being taken over and for media requests discovered by sniffing, and observe media/archive response MIME/size; on Firefox, blocking onHeadersReceived is used only to detect Content-Disposition: attachment downloads and cancel them once they are handed to the local service.
- scripting: dynamically register a small isolated-world bridge script on https pages only while sniffing is enabled (it scans the page DOM / performance entries for media URLs for the user to choose; no page-world script is injected and page JavaScript is not modified); it is unregistered when sniffing is turned off or permission is revoked.
- https://*/* (optional host permission): needed to read or intercept the requests above on sites other than GitHub. No request is made to any remote server by the extension for these features; data goes only to 127.0.0.1:19317. Captured headers are kept in memory for at most 60 seconds and consumed once.
```

---

## 填写要点（避免被打回）

1. **单一用途**只写"一件事"，不要顺带说测速、校验、远程清单——那些是支撑手段，写在权限理由里。
2. **每个权限都必须回答"为什么非它不可"**，而不是"它能干什么"。所以每条都写了"没有它会怎样"。
3. **Host permission 一栏要覆盖三类**：两个必需域 + 可选的 `https://*/*`。审核最容易在这里追问，必须说清"可选、逐域授权、拒绝不影响核心功能"。
4. **远程代码选 No**，并在 Justification 里给出可核查的证据（"仓库里有测试会扫描 eval / 远程脚本"）。
5. 不要出现"加速 10 倍""更快"这类无法验证的表述。

## 参考：真实数据流（审核追问时备用）

| 触发条件 | 目标 | 内容 | 是否含用户数据 |
|---|---|---|---|
| 打开 GitHub 页面 + 用户开启测速 | 用户添加/内置的镜像域 | 固定测试资产地址的 Range 请求 | 否 |
| 用户开启哈希校验后点下载 | `https://api.github.com` | 仓库/release 路径，只读 GET | 否（可选 Token 仅发往此处） |
| 用户开启直连后点下载 | `http://127.0.0.1:19317/dispatch` | 镜像 URL、文件名、期望哈希与资产锚点，附本机生成的共享密钥头 | 否（Gopeed API 令牌不进入浏览器） |
| 本机服务产生新校验结果 | `http://127.0.0.1:19317/result` | 只读 GET（`since` 时间戳） | 否 |
| 用户开启远程清单并手动获取 | 用户自填 URL | 只读 GET | 否 |
| 本地服务回源复核（可选） | `https://api.github.com` | 资产 id，只读 GET | 否 |

## 参考：中文版（自查用，不必贴进表单）

- 单一用途：把 GitHub 下载链接改写到用户选定的镜像，并在页面上标明这次由谁服务。
- storage：存本机设置、镜像列表、测速结果与本机服务共享密钥，不上传。
- alarms：只用于定时测速、生效时段边界校正，以及接通本机服务后每分钟轮询校验结果；默认模式不用定时器。
- downloads：仅监听下载中断用于镜像降权，不写任务文件、不读不删用户下载。
- host_permissions 含 `http://127.0.0.1:19317/*`：仅与用户本机 Mirror Fastlane 服务通信（传递下载意图与读取校验结果），不联网上传，Gopeed API 令牌不进入浏览器。
- notifications：可选，用于把新校验结果弹成浏览器通知；拒绝不影响任何核心功能。
- declarativeNetRequest：把匹配 GitHub release / 源码包格式的请求重定向到镜像，本地生成 1~2 条规则，不读请求体、不改响应。
- 主机权限：github.com 用于插入徽章并让改写覆盖该域请求；codeload 用于源码包（默认关）；可选 `https://*/*` 逐域授权、仅用于测速，拒绝不影响改写。
- 远程代码：无，全部代码在包内，远程清单只当 JSON 解析，且必须通过内置公钥的 ECDSA P-256 签名校验。

## 已知限制（主动申明，减少来回）

- 不改写浏览器之外的请求（例如粘贴给独立下载器的原链）。
- 镜像由第三方运营，扩展只负责选择与标注。
- 单个请求只走一个镜像（DNR 无请求级回退），失效要等下一轮测速。
