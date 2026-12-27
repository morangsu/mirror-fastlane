# 检查 Gopeed 2.0 与 Mirror Fastlane 本机服务配置是否有效
#
# 检查项：
#   1) Gopeed 配置：Webhook 指向 127.0.0.1:19317、脚本执行关闭（推荐）、内置镜像关闭；
#   2) 原生服务部署（默认 %LOCALAPPDATA%\MirrorFastlane）：mirror-fastlane.exe、config.json、
#      扩展通信密钥、DPAPI 加密的 Gopeed API 令牌（并只读验证与运行中的 Gopeed 匹配）、/status 鉴权与就绪状态；
#   3) 回源凭据状态（auth.txt / GITHUB_TOKEN）；
#   4) 链路闭环：outbox.txt 最近记录、镜像失败统计。
#   -Install 仅用于旧版脚本回退：把 hooks\gopeed-hook.ps1 等复制到部署目录；
#   推荐双击 mirror-fastlane.exe 自动部署原生服务（或运行 tools\install-mirror-fastlane.ps1 静默部署）。
#
# 用法：
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\check-gopeed.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\check-gopeed.ps1 -Config "<gopeed.json 或 gopeed.db 路径>"
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\check-gopeed.ps1 -Install   # 旧版脚本回退
# 退出码：0 正常 / 1 有问题 / 2 未部署

[CmdletBinding()]
param(
    [switch]$Install,
    [string]$Config = '',
    [string]$DeployDir = ''
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Security

function Say  { param([string]$m) Write-Host $m }
function Ok   { param([string]$m) Write-Host "[OK] $m"   -ForegroundColor Green }
function Bad  { param([string]$m) Write-Host "[X]  $m"   -ForegroundColor Red }
function Warn { param([string]$m) Write-Host "[!]  $m"   -ForegroundColor Yellow }

function Get-Sha256 {
    param([string]$Path)
    $fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open,
        [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try { return ([System.BitConverter]::ToString($sha.ComputeHash($fs)) -replace '-', '').ToLowerInvariant() }
    finally { $sha.Dispose(); $fs.Dispose() }
}

function Get-BadgerConfig {
    # Gopeed 2.0 把配置存在 BadgerDB（gopeed.db）里，以纯 JSON 文本落盘。
    # 只读共享打开，从末尾往前找最后一个完整的 config JSON（最新一次保存）。
    param([string]$Path)
    try {
        $fs = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        $ms = New-Object System.IO.MemoryStream
        try { $fs.CopyTo($ms) } finally { $fs.Dispose() }
        $txt = [System.Text.Encoding]::UTF8.GetString($ms.ToArray())
        $ms.Dispose()
        $starts = [regex]::Matches($txt, [regex]::Escape('{"downloadDir"'))
        for ($k = $starts.Count - 1; $k -ge 0; $k--) {
            $i = $starts[$k].Index
            $depth = 0; $inStr = $false; $esc = $false; $end = -1
            for ($p = $i; $p -lt $txt.Length; $p++) {
                $c = $txt[$p]
                if ($inStr) {
                    if ($esc) { $esc = $false }
                    elseif ($c -eq '\') { $esc = $true }
                    elseif ($c -eq '"') { $inStr = $false }
                } else {
                    if ($c -eq '"') { $inStr = $true }
                    elseif ($c -eq '{') { $depth++ }
                    elseif ($c -eq '}') {
                        $depth--
                        if ($depth -eq 0) { $end = $p + 1; break }
                    }
                }
            }
            if ($end -gt 0) {
                try { return ($txt.Substring($i, $end - $i) | ConvertFrom-Json) } catch { }
            }
        }
    } catch { }
    return $null
}

function Find-GopeedStore {
    # 返回找到的配置文件路径（gopeed.json 或 gopeed.db）
    $cands = New-Object System.Collections.Generic.List[string]
    foreach ($p in @(
        (Join-Path $env:APPDATA 'Gopeed\gopeed.json'),
        (Join-Path $env:LOCALAPPDATA 'Gopeed\gopeed.json'),
        (Join-Path $env:USERPROFILE '.gopeed\gopeed.json'),
        (Join-Path $env:USERPROFILE '.gopeed\storage\gopeed.db')
    )) { $cands.Add($p) }

    # scoop 安装：storage 是指向 persist 目录的链接，gopeed.db 在其中
    try {
        $proc = Get-Process -Name 'gopeed' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path } | Select-Object -First 1
        $bases = @()
        if ($proc) { $bases += (Split-Path -Parent $proc.Path) }
        $bases += @("$env:USERPROFILE\scoop\apps\gopeed\current", 'D:\scoop\apps\gopeed\current')
        foreach ($b in ($bases | Select-Object -Unique)) {
            $cands.Add((Join-Path $b 'gopeed.json'))
            $cands.Add((Join-Path $b 'storage\gopeed.db'))
            $link = Join-Path $b 'storage'
            try {
                $tgt = (Get-Item -LiteralPath $link -ErrorAction Stop).Target
                if ($tgt) { $cands.Add((Join-Path $tgt 'gopeed.db')) }
            } catch { }
        }
    } catch { }
    foreach ($p in ($cands | Select-Object -Unique)) {
        if (Test-Path -LiteralPath $p -PathType Leaf) { return $p }
    }
    return $null
}

$repoDir = Split-Path -Parent $PSScriptRoot
$hooksDir = Join-Path $repoDir 'hooks'
if (-not $DeployDir) { $DeployDir = Join-Path $env:LOCALAPPDATA 'MirrorFastlane' }

$files = @('gopeed-hook.ps1', 'hash-hook.ps1', 'hash-hook.sha256', 'set-hook-token.ps1', 'set-hook-token.cmd')
$srcDir = if (Test-Path -LiteralPath (Join-Path $hooksDir 'gopeed-hook.ps1')) { $hooksDir } else { $DeployDir }

if ($Install) {
    if (-not (Test-Path -LiteralPath $DeployDir)) {
        New-Item -ItemType Directory -Path $DeployDir -Force | Out-Null
    }
    foreach ($f in $files) {
        $src = Join-Path $srcDir $f
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            Copy-Item -LiteralPath $src -Destination (Join-Path $DeployDir $f) -Force
            Ok "已部署 $f → $DeployDir"
        } else {
            Bad "找不到源文件: $src"
            exit 1
        }
    }
    Say ''
    Say '[旧版回退] 上述 hook 文件仅用于未安装原生服务时的脚本回退。'
    Say '推荐双击 mirror-fastlane.exe 自动部署原生服务（或在管理员 PowerShell 运行 tools\install-mirror-fastlane.ps1）。'
    exit 0
}

Say ''
Say "部署目录   $DeployDir"
$fail = 0

$hasNative = Test-Path -LiteralPath (Join-Path $DeployDir 'mirror-fastlane.exe') -PathType Leaf
foreach ($f in $files) {
    $dst = Join-Path $DeployDir $f
    $src = Join-Path $srcDir $f
    if (-not (Test-Path -LiteralPath $dst -PathType Leaf)) {
        if ($hasNative) {
            Warn "旧版回退文件未部署 $f（原生服务不依赖，可忽略）"
        } else {
            Bad "未部署 $f（运行本脚本 -Install 部署旧版回退，或安装原生服务）"
            $fail++
        }
    } elseif ((Test-Path -LiteralPath $src -PathType Leaf) -and ((Get-Sha256 $src) -ne (Get-Sha256 $dst))) {
        if ($hasNative) {
            Warn "$f 与仓库版本不同（原生服务不依赖旧版回退文件）"
        } else {
            Bad "$f 与仓库版本不同，请运行 -Install 更新"
            $fail++
        }
    } else {
        Ok "$f 存在且与仓库一致"
    }
}

# 基线核对
$hook = Join-Path $DeployDir 'hash-hook.ps1'
$sum = Join-Path $DeployDir 'hash-hook.sha256'
if ((Test-Path -LiteralPath $hook) -and (Test-Path -LiteralPath $sum)) {
    $base = (((Get-Content -LiteralPath $sum -TotalCount 1).Trim() -split '\s+')[0]).ToLower()
    $real = Get-Sha256 $hook
    if ($base -eq $real) { Ok "hash-hook.ps1 哈希与基线一致（$($real.Substring(0,12))…）" }
    else { Bad "hash-hook.ps1 哈希与基线不一致：基线 $($base.Substring(0,12))… / 实际 $($real.Substring(0,12))…"; $fail++ }
}

# Gopeed 配置检查：找不到配置文件只给提示，不算配置错误
$cfg = $null
$cfgPath = if ($Config) { $Config } else { Find-GopeedStore }
if ($cfgPath -and (Test-Path -LiteralPath $cfgPath -PathType Leaf)) {
    Say "配置文件   $cfgPath"
    $cfg = if ($cfgPath -like '*.db') { Get-BadgerConfig $cfgPath } else {
        try { [System.IO.File]::ReadAllText($cfgPath) | ConvertFrom-Json } catch { $null }
    }
    if (-not $cfg) {
        Warn '配置文件存在但未能解析；请确认 Gopeed 已正常保存过设置'
    } else {
        if ($cfg.downloadDir) { Say "下载目录   $($cfg.downloadDir)" }
        $scriptCfg = $cfg.script
        if (-not $scriptCfg -or -not $scriptCfg.enable) {
            Ok '脚本执行已关闭（推荐：由 Webhook 监听隐藏调度 hash-hook，无命令框）'
        } else {
            Warn '脚本执行仍开启：每次下载完成会闪一下命令框；Webhook 接管后可关闭'
            $paths = @()
            if ($scriptCfg.paths) { $paths = @($scriptCfg.paths) }
            $wanted = Join-Path $DeployDir 'gopeed-hook.ps1'
            $found = $false
            foreach ($p in $paths) {
                $sp = [string]$p
                if ($sp -match 'gopeed-hook\.ps1') {
                    $found = $true
                    if ($sp.StartsWith('"') -or $sp.EndsWith('"')) {
                        Bad "脚本路径首尾带字面双引号：Gopeed 会报 script file does not exist，必须在设置里去掉引号后保存"
                        Say "   当前：$sp"
                        Say "   应为：$wanted"
                        $fail++
                    } elseif ($sp -ne $wanted) {
                        Warn "脚本路径与部署目录不同：$sp（期望 $wanted）"
                    } else {
                        Ok "脚本路径正确：$sp"
                    }
                }
            }
            if (-not $found) {
                Bad '配置里没有 gopeed-hook.ps1：请在 Gopeed → 设置 → 高级 → 开发者 → 脚本执行 中添加'
                $fail++
            }
        }
        if ($cfg.githubMirror -and $cfg.githubMirror.enabled) {
            Warn 'Gopeed 内置 GitHub 镜像仍开启：浏览器里已由 mirror-fastlane DNR 改写，建议关闭以免行为混乱'
        } else {
            Ok 'Gopeed 内置 GitHub 镜像已关闭'
        }
    }
} else {
    Warn '未找到 Gopeed 配置文件（可用 -Config 指定）；请确认脚本执行已开启'
}

# 回源凭据状态
$auth = Join-Path $DeployDir 'auth.txt'
if (Test-Path -LiteralPath $auth -PathType Leaf) {
    $first = ([System.IO.File]::ReadAllLines($auth, [System.Text.Encoding]::UTF8) |
        Where-Object { $_.Trim() -and -not $_.Trim().StartsWith('#') } | Select-Object -First 1)
    $fmt = if ($first -and $first.Trim().StartsWith('dpapi:')) { 'DPAPI 密文' } else { '明文' }
    Ok "回源凭据文件存在（$fmt，优先使用）"
} else {
    Warn '没有回源凭据文件 auth.txt'
}
$hits = @()
foreach ($scope in @('Process', 'User', 'Machine')) {
    try {
        $v = [string][Environment]::GetEnvironmentVariable('GITHUB_TOKEN', $scope)
        if ($v -and $v.Trim()) { $hits += "$scope($($v.Trim().Length) 字符)" }
    } catch { }
}
if ($hits.Count) { Ok "GITHUB_TOKEN 已配置：$($hits -join ', ')" }
else { Warn 'GITHUB_TOKEN 未配置；匿名回源按出口 IP 限 60 次/小时，可能降级为 pass-unverified' }
if (-not (Test-Path -LiteralPath $auth -PathType Leaf) -and -not $hits.Count) {
    Say '   配置：运行同目录 set-hook-token.cmd，按提示粘贴 PAT 即可自动完成写入与自检'
}

# 链路闭环自检：配置全绿不代表脚本真的跑通，看 outbox 有没有近期记录
$dirs = @()
if ($cfg -and $cfg.downloadDir) {
    $dl = ([string]$cfg.downloadDir).Trim().Trim('"')
    if ($dl) { $dirs += $dl }
}
$dirs += $DeployDir
$outbox = $null
$taskDir = $null
foreach ($d in ($dirs | Select-Object -Unique)) {
    foreach ($cand in @((Join-Path $d '_mfl-tasks\outbox.txt'), (Join-Path $d 'outbox.txt'))) {
        if (Test-Path -LiteralPath $cand -PathType Leaf) { $outbox = $cand; $taskDir = Split-Path -Parent $cand; break }
    }
    if ($outbox) { break }
}
if ($outbox) {
    $lines = @(Get-Content -LiteralPath $outbox -ErrorAction SilentlyContinue | Where-Object { $_.Trim() })
    $lastTs = [long]0
    if ($lines.Count) {
        $parts = $lines[-1].Split('|')
        if ($parts.Count -ge 4) {
            [void][long]::TryParse($parts[3], [ref]$lastTs)
            if ($lastTs -gt 0 -and $lastTs -lt 1000000000000) { $lastTs *= 1000 }
        }
    }
    if ($lastTs -gt 0) {
        $ageDays = [math]::Round(((Get-Date) - [DateTimeOffset]::FromUnixTimeMilliseconds($lastTs).LocalDateTime).TotalDays, 1)
        if ($ageDays -le 7) { Ok "校验链路已跑通：最近记录 $ageDays 天前" }
        else { Warn "最近一次校验记录在 $ageDays 天前，建议下载一个 GitHub 文件验证链路" }
        Say "   outbox：$outbox"
    } else {
        Warn "outbox.txt 存在但没有可解析的记录：$outbox"
    }
    if ($taskDir -and (Test-Path -LiteralPath $taskDir -PathType Container)) {
        $cut = (Get-Date).AddDays(-7)
        $stale = @(Get-ChildItem -LiteralPath $taskDir -Filter '*.task.json' -File -ErrorAction SilentlyContinue |
            Where-Object { $_.LastWriteTime -lt $cut })
        if ($stale.Count) {
            Warn "有 $($stale.Count) 个超过 7 天的滞留任务文件（多为取消下载或 Webhook 未开启）"
        }
    }
} else {
    Warn '尚未发现 outbox.txt：脚本可能从未被成功触发，建议下载一个 GitHub 文件验证链路'
}

# Webhook 闭环自检（原生 Mirror Fastlane exe；Node 监听为旧版回退）
$exe = Join-Path $DeployDir 'mirror-fastlane.exe'
$listener = Join-Path $DeployDir 'webhook-listener.mjs'
if ($cfg -and $cfg.webhook) {
    $whEnable = [bool]$cfg.webhook.enable
    $urls = @($cfg.webhook.urls)
    $hasUrl = $false
    foreach ($u in $urls) { if ([string]$u -match '127\.0\.0\.1:19317') { $hasUrl = $true } }
    if ($whEnable -and $hasUrl) { Ok 'Webhook 已开启且指向本地监听 19317' }
    else { Bad 'Webhook 未开启或未指向 http://127.0.0.1:19317：下载校验与失败闭环都依赖它'; $fail++ }
}
if (Test-Path -LiteralPath $exe -PathType Leaf) {
    Ok 'mirror-fastlane.exe 已部署（原生无窗口监听）'
    $mflCfg = Join-Path $DeployDir 'config.json'
    if (Test-Path -LiteralPath $mflCfg -PathType Leaf) {
        try {
            $mc = [System.IO.File]::ReadAllText($mflCfg) | ConvertFrom-Json
            $sec = [string]$mc.client_secret
            $tok = [string]$mc.api_token
            if ($sec.Trim().Length -ge 16) { Ok '扩展通信密钥已配置' }
            else { Bad 'config.json 缺少 client_secret：双击 mirror-fastlane.exe 重新配置（或运行 tools\install-mirror-fastlane.ps1）'; $fail++ }
            if ($tok.StartsWith('dpapi:')) { Ok 'Gopeed API 令牌已 DPAPI 加密' }
            elseif ($tok.Length -ge 8) { Warn 'Gopeed API 令牌为明文：双击 mirror-fastlane.exe（或运行 tools\install-mirror-fastlane.ps1）转为 DPAPI' }
            else { Bad 'config.json 未配置 Gopeed API 令牌'; $fail++ }
            $autoLaunch = if ($null -eq $mc.gopeed_auto_launch) { $true } else { [bool]$mc.gopeed_auto_launch }
            $autoExit = if ($null -eq $mc.gopeed_auto_exit) { $true } else { [bool]$mc.gopeed_auto_exit }
            if ($autoLaunch) {
                $gp = [string]$mc.gopeed_path
                if (-not $gp) {
                    try {
                        $regCmd = [string](Get-ItemProperty -LiteralPath 'HKCU:\Software\Classes\gopeed\shell\open\command' -ErrorAction Stop).'(default)'
                        if ($regCmd -match '^\s*"([^"]+)"') { $gp = $Matches[1] }
                    } catch { }
                }
                if ($gp -and (Test-Path -LiteralPath $gp -PathType Leaf)) {
                    Ok "按需拉起已开启（gopeed_path=$gp，空闲自动退出=$autoExit）"
                } else {
                    Warn '按需拉起已开启，但未找到 gopeed.exe；请双击 mirror-fastlane.exe 打开设置窗口填写「Gopeed 程序路径」（或扩展设置页「本机服务配置」/ 手改 config.json 的 gopeed_path）'
                }
            } else {
                Warn '按需拉起已关闭：Gopeed 需自行保持运行'
            }
            # 只读调用 Gopeed /api/v1/config 验证令牌与当前运行进程一致（不触发下载）
            $plainTok = ''
            if ($tok.StartsWith('dpapi:')) {
                try {
                    $rawTok = [Convert]::FromBase64String($tok.Substring(6).Trim())
                    $plainTok = [Text.Encoding]::UTF8.GetString([Security.Cryptography.ProtectedData]::Unprotect(
                        $rawTok, $null, [Security.Cryptography.DataProtectionScope]::CurrentUser))
                } catch { $plainTok = '' }
            } elseif ($tok.Length -ge 8) { $plainTok = $tok }
            if ($plainTok.Length -ge 8) {
                $apiBase = if ($mc.gopeed_api_url) { ([string]$mc.gopeed_api_url).TrimEnd('/') } else { 'http://127.0.0.1:9999' }
                try {
                    $gr = Invoke-RestMethod -Uri ($apiBase + '/api/v1/config') -Headers @{ 'X-Api-Token' = $plainTok } -TimeoutSec 3 -Method Get
                    if ($gr.code -eq 0) { Ok 'Gopeed API 令牌与当前运行的 Gopeed 匹配' }
                    else { Bad 'Gopeed API 拒绝当前令牌：重新执行 tools\install-mirror-fastlane.ps1 -RotateGopeedToken 后重启 Gopeed'; $fail++ }
                } catch {
                    $code = 0
                    try { if ($_.Exception.Response) { $code = [int]$_.Exception.Response.StatusCode } } catch { }
                    if ($code -eq 401) {
                        Bad 'Gopeed API 返回 401：config.json 令牌与运行中的 Gopeed 不一致（重启 Gopeed 让轮换后的令牌生效，或重新安装）'
                        $fail++
                    } elseif (-not (Get-Process -Name 'gopeed' -ErrorAction SilentlyContinue)) {
                        if ($autoLaunch) { Ok 'Gopeed 当前未运行（按需拉起模式：首次点击下载时会自动以隐藏窗口拉起）' }
                        else { Warn 'Gopeed 当前未运行且按需拉起已关闭；请手动启动或开启 gopeed_auto_launch' }
                    } else {
                        Warn ('Gopeed 正在运行但 API 不可达：' + $_.Exception.Message)
                    }
                }
            }
            if ($sec.Trim().Length -ge 16) {
                try {
                    $r = Invoke-RestMethod -Uri 'http://127.0.0.1:19317/status' -Headers @{ 'X-MFL-Client' = $sec } -TimeoutSec 2
                    if ($r.ready) { Ok '本机服务鉴权通过且直连就绪' }
                    else { Warn '本机服务未就绪（检查 Gopeed 令牌或重启）' }
                } catch { Warn '本机服务 /status 鉴权探测失败（服务未启动或密钥不匹配）' }
            }
        } catch { Warn 'config.json 解析失败' }
    } else {
        Warn '未找到 config.json：双击 mirror-fastlane.exe 自动配置（或运行 tools\install-mirror-fastlane.ps1）'
    }
    $stateFile = Join-Path $DeployDir 'webhook-state.json'
    if (Test-Path -LiteralPath $stateFile -PathType Leaf) {
        try {
            $st = [System.IO.File]::ReadAllText($stateFile) | ConvertFrom-Json
            $bad = @($st.mirrors.PSObject.Properties |
                Where-Object { $_.Value.failures -gt 0 } |
                Sort-Object { $_.Value.failures } -Descending)
            if ($bad.Count) {
                $top = ($bad | Select-Object -First 3 | ForEach-Object { "$($_.Name) x$($_.Value.failures)" }) -join ', '
                Say "真实失败镜像：$top"
            } else { Ok '镜像失败统计：无近期失败' }
        } catch { }
    }
} elseif (Test-Path -LiteralPath $listener -PathType Leaf) {
    Warn '仍在使用旧版 Node 监听；双击 mirror-fastlane.exe（或运行 tools\install-mirror-fastlane.ps1）切换到原生 exe'
} else {
    Warn '未部署本地监听（双击 mirror-fastlane.exe 或运行 tools\install-mirror-fastlane.ps1）'
}
$alive = $false
try {
    $c = New-Object System.Net.Sockets.TcpClient
    $ar = $c.BeginConnect('127.0.0.1', 19317, $null, $null)
    $alive = $ar.AsyncWaitHandle.WaitOne(300, $false) -and $c.Connected
    $c.Close()
} catch { }
if ($alive) { Ok '本地 Webhook 监听 127.0.0.1:19317 正在运行' }
else { Warn '本地 Webhook 监听未运行：双击 mirror-fastlane.exe 启动（或运行 tools\install-mirror-fastlane.ps1）' }

Say ''
if ($fail -eq 0) { Say '结论：Gopeed 配置与 Mirror Fastlane 本机服务有效。' -ForegroundColor Green; exit 0 }
Say '结论：配置有问题，按上面红字修。' -ForegroundColor Red
exit 1
