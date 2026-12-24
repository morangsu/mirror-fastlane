# Gopeed 2.0 下载完成脚本：把 Gopeed 的环境变量桥接到 hash-hook.ps1
#
# 配置方法：Gopeed → 设置 → 高级 → 开发者 → 脚本执行 → 添加本文件完整路径
#   （建议把本文件和 hash-hook.ps1、hash-hook.sha256、auth.txt 一起放在
#    %LOCALAPPDATA%\MirrorFastlane\ 下，Gopeed 更新或仓库移动都不影响）
#
# Gopeed 执行 .ps1 时用 powershell -ExecutionPolicy Bypass -File <path>，不传参数，
# 只注入以下环境变量：
#   GOPEED_EVENT / GOPEED_TASK_ID / GOPEED_TASK_NAME / GOPEED_TASK_STATUS / GOPEED_TASK_PATH
# 原始下载 URL 与期望哈希不在其中，所以本方案仍由 mirror-fastlane 扩展写
# _mfl-tasks\<文件名>.task.json 提供期望值与回源锚点；hash-hook.ps1 按文件名匹配。
#
# Gopeed 只在下载成功时触发脚本（失败不触发），且脚本失败只写 Gopeed 日志。

[CmdletBinding()]
param(
    [string]$DownloadDir = '',
    [switch]$NoNet,
    [switch]$NoNotify,
    [switch]$Quiet
)

$ErrorActionPreference = 'Stop'

function Get-GopeedDownloadDir {
    # Gopeed 2.0 把配置存在 BadgerDB（gopeed.db）里，纯 JSON 文本；老版本用 gopeed.json。
    # 浏览器扩展可能把扩展写的 task.json 改名为「下载.json」丢在下载根目录，
    # 而 GOPEED_TASK_PATH 指向的是分类子目录，所以必须把下载根目录也传给 hash-hook.ps1。
    $cands = New-Object System.Collections.Generic.List[string]
    foreach ($p in @(
        (Join-Path $env:APPDATA 'Gopeed\gopeed.json'),
        (Join-Path $env:LOCALAPPDATA 'Gopeed\gopeed.json'),
        (Join-Path $env:USERPROFILE '.gopeed\gopeed.json')
    )) { $cands.Add($p) }
    try {
        $proc = Get-Process -Name 'gopeed' -ErrorAction SilentlyContinue |
            Where-Object { $_.Path } | Select-Object -First 1
        $bases = @()
        if ($proc) { $bases += (Split-Path -Parent $proc.Path) }
        $bases += @("$env:USERPROFILE\scoop\apps\gopeed\current", 'D:\scoop\apps\gopeed\current')
        foreach ($b in ($bases | Select-Object -Unique)) {
            $cands.Add((Join-Path $b 'storage\gopeed.db'))
            $link = Join-Path $b 'storage'
            try {
                $tgt = (Get-Item -LiteralPath $link -ErrorAction Stop).Target
                if ($tgt) { $cands.Add((Join-Path $tgt 'gopeed.db')) }
            } catch { }
        }
    } catch { }

    foreach ($cfg in ($cands | Select-Object -Unique)) {
        if (-not (Test-Path -LiteralPath $cfg -PathType Leaf)) { continue }
        try {
            if ($cfg -like '*.db') {
                $fs = [System.IO.File]::Open($cfg, [System.IO.FileMode]::Open,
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
                        try {
                            $j = $txt.Substring($i, $end - $i) | ConvertFrom-Json
                            if ($j.downloadDir -and (Test-Path -LiteralPath $j.downloadDir -PathType Container)) {
                                return $j.downloadDir
                            }
                        } catch { }
                    }
                }
            } else {
                $j = [System.IO.File]::ReadAllText($cfg) | ConvertFrom-Json
                if ($j.downloadDir -and (Test-Path -LiteralPath $j.downloadDir -PathType Container)) {
                    return $j.downloadDir
                }
            }
        } catch { }
    }
    return $null
}

$event = [string]$env:GOPEED_EVENT
if ($event -and $event -ne 'DOWNLOAD_DONE') { exit 0 }

$taskPath = [string]$env:GOPEED_TASK_PATH
if (-not $taskPath) { exit 0 }

$hook = Join-Path $PSScriptRoot 'hash-hook.ps1'
if (-not (Test-Path -LiteralPath $hook -PathType Leaf)) {
    Write-Host "[mfl] 找不到同目录的 hash-hook.ps1: $hook"
    exit 1
}

if (Test-Path -LiteralPath $taskPath -PathType Leaf) {
    $extra = Split-Path -Parent $taskPath
} elseif (Test-Path -LiteralPath $taskPath -PathType Container) {
    # 多文件任务：GOPEED_TASK_PATH 指向文件夹
    $extra = $taskPath
} else {
    exit 0
}

# 用 hashtable splatting：PowerShell 5.1 对字符串数组 splatting 会退化成位置参数
$params = @{ ExtraDir = $extra }
$dlRoot = if ($DownloadDir) { $DownloadDir } else { Get-GopeedDownloadDir }
if ($dlRoot) { $params.DownloadDir = $dlRoot }
if (Test-Path -LiteralPath $taskPath -PathType Leaf) { $params.Arg0 = $taskPath }
if ($NoNet) { $params.NoNet = $true }
if ($NoNotify) { $params.NoNotify = $true }
if ($Quiet) { $params.Quiet = $true }

try {
    & $hook @params
    exit $LASTEXITCODE
} catch {
    Write-Host "[mfl] Gopeed 钩子调用失败: $($_.Exception.Message)"
    exit 1
}
