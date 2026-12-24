# 哈希校验与通知脚本（可选增强，不随扩展打包）
#
# 用途：下载器完成时运行本脚本。
#   1) 若扩展写下了任务文件（_mfl-tasks\*.task.json，含期望哈希），按文件名找到下载文件，
#      计算 SHA-256 并比对，结果弹系统通知；
#      默认还会拿任务里的 repo / tag / assetId 回源 api.github.com 复核这条哈希
#      （任务文件是磁盘上的普通 JSON，本地进程可改，单靠它不足以取信），
#      两边不一致就报"哈希来源被改动"，而不是悄悄通过；
#   2) 没有任务文件时默认什么都不做——下载器对每次完成都会调用本脚本，
#      其中大部分是非 GitHub 的下载，不应该弹通知、也不该写记录。
#      想"只算一下最新下载文件的哈希"时加 -ScanRecent。
#
# 下载目录可以自动探测（Chrome / Edge / Brave / Firefox / 系统下载文件夹），
# 也可用 -DownloadDir 指定，或用 -ExtraDir 追加下载器的目录；
# 下载文件允许位于下载目录的子文件夹。
#
# 用法示例：
#   Gopeed 2.0：设置 → 高级 → 开发者 → 脚本执行，填 hooks\gopeed-hook.ps1
#       （包装脚本会把 GOPEED_TASK_PATH 传给本脚本，并追加 Gopeed 下载目录）
#   aria2 / Motrix：--on-download-complete="C:\path\hash-hook.ps1"（文件路径作为参数传入）
#
# 回源凭据（可选，用来避开 GitHub 匿名 API 的 60 次/小时限额）：
#   优先级 1) 凭据文件：默认与本脚本同目录的 auth.txt，可用 -TokenFile 指定；
#              内容可以是明文 token，也可以是 "dpapi:" + Base64（CurrentUser 加密）。
#              用同目录的 set-hook-token.ps1 写入，它会自动收紧文件 ACL。
#   优先级 2) 环境变量 GITHUB_TOKEN：进程级 → 用户级(HKCU) → 系统级(HKLM)。
#              后两级直接读注册表，不要求重启下载器主进程。
#   两者都没有时退回匿名访问；token 只进 Authorization 头，绝不写日志 / outbox / 通知。
#
# 安全提示：
#   本脚本只做四件事：读本地文件、计算 SHA-256、写一行文本 / 弹一条通知、
#   以及在需要时向 api.github.com 发一个只读 GET 请求复核哈希来源。
#   不发任何本地内容，不上传文件，不执行下载内容，不跟随任务文件里的任意域名。
#   回源地址写死为 https://api.github.com，可用 -NoNet 完全关闭联网。
#   请自行审查后再使用。

[CmdletBinding(PositionalBinding = $false)]
param(
    [Parameter(Position = 0)]
    [string]$Arg0,

    [Parameter(Position = 1)]
    [string]$Arg1,

    [Parameter(Position = 2)]
    [string]$Arg2,

    [string]$Outbox = '',
    [string]$DownloadDir = '',
    [string]$ExtraDir = '',
    [string]$TaskDir = '',
    [string]$TokenFile = '',
    [ValidateSet('auto', 'ok', 'fail')]
    [string]$Status = 'auto',
    [switch]$NoNotify,
    [switch]$Quiet,
    [switch]$NoNet,
    [switch]$Lib,
    [switch]$ScanRecent,
    [int]$NetTimeoutSec = 8,
    [int]$KeepDays = 7,
    [int]$MaxLines = 200
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$MaxWaitSeconds = 300
$RecentMinutes = 30
$TempExt = @('.tmp', '.part', '.partial', '.dwl', '.dwl2', '.aria2', '.!ut', '.crdownload', '.opdownload')
$TaskFolderName = '_mfl-tasks'
# 在脚本顶层算好，避免函数内 $PSScriptRoot 受调用方作用域影响（测试里是 dot-source）
$script:DefaultTokenFile = Join-Path $PSScriptRoot 'auth.txt'

#region 通用工具

function Read-TextShared {
    # 浏览器运行时 Preferences / prefs.js 常被独占，需要共享读
    param([string]$FileFullPath)
    if (-not (Test-Path -LiteralPath $FileFullPath)) { return $null }
    try {
        $fs = [System.IO.File]::Open($FileFullPath, [System.IO.FileMode]::Open,
            [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
        try {
            $sr = New-Object System.IO.StreamReader($fs, [System.Text.Encoding]::UTF8, $true)
            $text = $sr.ReadToEnd()
            $sr.Dispose()
            return $text
        } finally { $fs.Dispose() }
    } catch { return $null }
}

function Write-Log {
    param([string]$Message)
    if ($Quiet) { return }
    Write-Host "[mfl] $Message"
}

function Test-IsDir {
    param([string]$DirPath)
    if (-not $DirPath) { return $false }
    try { return [System.IO.Directory]::Exists($DirPath) } catch { return $false }
}

#endregion

#region 下载目录探测

function Get-ChromiumDownloadDirs {
    param([System.Collections.Generic.List[string]]$Into)

    $roots = @(
        @{ Name = 'Chrome';   Path = Join-Path $env:LOCALAPPDATA 'Google\Chrome\User Data' },
        @{ Name = 'Edge';     Path = Join-Path $env:LOCALAPPDATA 'Microsoft\Edge\User Data' },
        @{ Name = 'Brave';    Path = Join-Path $env:LOCALAPPDATA 'BraveSoftware\Brave-Browser\User Data' },
        @{ Name = 'Chromium'; Path = Join-Path $env:LOCALAPPDATA 'Chromium\User Data' },
        @{ Name = 'Vivaldi';  Path = Join-Path $env:LOCALAPPDATA 'Vivaldi\User Data' }
    )

    foreach ($r in $roots) {
        if (-not (Test-IsDir $r.Path)) { continue }
        $profiles = Get-ChildItem -LiteralPath $r.Path -Directory -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -eq 'Default' -or $_.Name -match '^Profile \d+$' }

        foreach ($p in $profiles) {
            $raw = Read-TextShared (Join-Path $p.FullName 'Preferences')
            if (-not $raw) { continue }

            # 只截取 download.default_directory，避免解析整份大 JSON
            $m = [regex]::Match($raw, '"download"\s*:\s*\{[^{}]*?"default_directory"\s*:\s*"((?:[^"\\]|\\.)*)"')
            if (-not $m.Success) { continue }

            $dir = $m.Groups[1].Value -replace '\\\\', '\' -replace '\\"', '"'
            if ($dir -and (Test-IsDir $dir)) {
                if (-not $Into.Contains($dir)) { $Into.Add($dir) }
                Write-Log "$($r.Name)/$($p.Name) 的下载目录: $dir"
            }
        }
    }
}

function Get-FirefoxDownloadDirs {
    param([System.Collections.Generic.List[string]]$Into)

    $profileRoots = @(
        (Join-Path $env:APPDATA 'Mozilla\Firefox\Profiles'),
        (Join-Path $env:LOCALAPPDATA 'Mozilla\Firefox\Profiles')
    )

    foreach ($root in $profileRoots) {
        if (-not (Test-IsDir $root)) { continue }
        foreach ($p in (Get-ChildItem -LiteralPath $root -Directory -ErrorAction SilentlyContinue)) {
            $raw = Read-TextShared (Join-Path $p.FullName 'prefs.js')
            if (-not $raw) { continue }

            # folderList: 0=桌面 1=下载 2=自定义
            $fl = [regex]::Match($raw, 'user_pref\("browser\.download\.folderList",\s*(\d+)\)')
            $dr = [regex]::Match($raw, 'user_pref\("browser\.download\.dir",\s*"((?:[^"\\]|\\.)*)"\)')

            if ($fl.Success -and $fl.Groups[1].Value -eq '2' -and $dr.Success) {
                $d = $dr.Groups[1].Value -replace '\\\\', '\'
                if (Test-IsDir $d -and -not $Into.Contains($d)) {
                    $Into.Add($d)
                    Write-Log "Firefox 的下载目录: $d"
                }
            }
        }
    }
}

function Get-ShellDownloadDir {
    $key = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders'
    $guid = '{374DE290-123F-4565-9164-39C4925E467B}'
    if (Test-Path -LiteralPath $key) {
        $p = Get-ItemProperty -LiteralPath $key -ErrorAction SilentlyContinue
        if ($p -and $p.PSObject.Properties.Name -contains $guid) {
            $v = [Environment]::ExpandEnvironmentVariables([string]$p.$guid)
            if (Test-IsDir $v) { return $v }
        }
    }
    $fallback = Join-Path $env:USERPROFILE 'Downloads'
    if (Test-IsDir $fallback) { return $fallback }
    return $null
}

function Resolve-RealPath {
    # 已知文件夹常被重定向成符号链接（如 Downloads -> D:\Downloads），需要还原成真实路径
    param([string]$DirPath)
    try {
        $item = Get-Item -LiteralPath $DirPath -Force -ErrorAction Stop
        if ($item.Attributes -band [System.IO.FileAttributes]::ReparsePoint) {
            $target = $item.Target
            if ($target) {
                if ([System.IO.Path]::IsPathRooted($target)) {
                    return [System.IO.Path]::GetFullPath($target)
                }
                return [System.IO.Path]::GetFullPath((Join-Path (Split-Path -Parent $DirPath) $target))
            }
        }
        return $DirPath
    } catch { return $DirPath }
}

function Resolve-DownloadDirs {
    # 显式参数优先；否则自动探测。返回去重后的候选目录列表。
    # 顺序很重要：Resolve-OutboxPath 用第一个目录放 outbox.txt，
    # 因此浏览器下载目录（任务文件所在处）必须排在 -ExtraDir 之前。
    $list = New-Object System.Collections.Generic.List[string]

    foreach ($spec in @($DownloadDir, $ExtraDir)) {
        if (-not $spec) { continue }
        foreach ($d in ($spec -split '[,;]')) {
            $d = $d.Trim().Trim('"')
            if (-not $d) { continue }
            if (Test-IsDir $d) {
                if (-not $list.Contains($d)) { $list.Add($d) }
            } else {
                Write-Log "跳过不存在的目录: $d"
            }
        }
    }

    if ($list.Count -eq 0) {
        Write-Log '未指定下载目录，自动探测…'
        Get-ChromiumDownloadDirs -Into $list
        Get-FirefoxDownloadDirs -Into $list
        $shell = Get-ShellDownloadDir
        if ($shell -and -not $list.Contains($shell)) {
            $list.Add($shell)
            Write-Log "系统下载文件夹: $shell"
        }
    }

    # 解析符号链接并去重：Downloads 常被重定向到其他盘，与浏览器配置指向同一处
    $real = New-Object System.Collections.Generic.List[string]
    foreach ($d in $list) {
        $r = Resolve-RealPath $d
        if (-not $real.Contains($r)) { $real.Add($r) }
    }
    return $real
}

#endregion

#region 任务文件

function Test-TaskShape {
    # 任务文件按内容认，不靠文件名：部分下载器扩展的 onDeterminingFilename 会把
    # 扩展用 data: URL 写的任务文件改名成「下载.json」，落在下载根目录。
    # 必须同时满足 v=2 + name + GitHub 官方 url，才不会误读用户自己的 JSON。
    param($Obj)
    if (-not $Obj) { return $false }
    return ($Obj.v -eq 2 -and [string]$Obj.name -and [string]$Obj.url -match '^https://github\.com/')
}

function Get-TaskFiles {
    param([System.Collections.Generic.List[string]]$Dirs)

    $files = New-Object System.Collections.Generic.List[object]
    $seen = @{}

    $scan = @()
    foreach ($d in $Dirs) {
        $scan += [pscustomobject]@{ Dir = (Join-Path $d $TaskFolderName); Root = $d; TopOnly = $false }
        # 下载根目录顶层：只认内容符合任务格式的 .json
        $scan += [pscustomobject]@{ Dir = $d; Root = $d; TopOnly = $true }
    }
    if ($TaskDir) {
        $scan += [pscustomobject]@{ Dir = $TaskDir; Root = (Split-Path -Parent $TaskDir); TopOnly = $false }
    }

    foreach ($s in $scan) {
        $td = $s.Dir
        if (-not (Test-IsDir $td)) { continue }
        $filter = if ($s.TopOnly) { '*.json' } else { '*.task.json' }
        foreach ($f in (Get-ChildItem -LiteralPath $td -Filter $filter -File -ErrorAction SilentlyContinue)) {
            if ($seen.ContainsKey($f.FullName)) { continue }
            $j = Read-TaskFile $f.FullName
            if (-not (Test-TaskShape $j)) { continue }
            $seen[$f.FullName] = $true
            $files.Add([pscustomobject]@{ File = $f; Root = $s.Root; Task = $j })
        }
    }
    return $files
}

function Read-TaskFile {
    param([string]$TaskPath)
    try {
        $raw = Read-TextShared $TaskPath
        if (-not $raw) { return $null }
        return $raw | ConvertFrom-Json
    } catch { return $null }
}

function Remove-TaskFile {
    param([string]$TaskPath)
    try { Remove-Item -LiteralPath $TaskPath -Force -ErrorAction Stop } catch { }
}

#endregion

#region 文件查找

function Find-FileByName {
    # 按文件名在若干目录里递归查找（下载器分类子文件夹也能覆盖）
    param([string[]]$Dirs, [string]$Name)

    # Get-ChildItem -Filter 用文件系统通配符（* ? [ ]），不是 PowerShell 的反引号转义
    $pattern = [regex]::Replace([string]$Name, '([*?\[\]])', '[$1]')

    foreach ($dir in $Dirs) {
        if (-not (Test-IsDir $dir)) { continue }
        $hit = Get-ChildItem -LiteralPath $dir -Recurse -File -Filter $pattern -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -notmatch "\\$([regex]::Escape($TaskFolderName))\\" } |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if ($hit) { return $hit }
    }
    return $null
}

function Get-CanonicalName {
    # "foo (1).zip" 与 "foo.zip" 归一到同一个键：下载器遇到重名会自己加 (n)，
    # 而任务文件里记的是原名，直接用文件名相等比较会漏掉。
    param([string]$Name)
    if (-not $Name) { return '' }
    $base = [System.IO.Path]::GetFileNameWithoutExtension($Name)
    $ext = [System.IO.Path]::GetExtension($Name)
    $base = [regex]::Replace($base, '\s+\(\d+\)$', '')
    return ($base + $ext).ToLowerInvariant()
}

function Test-NameMatch {
    # 任务名 ↔ 下载文件名：原名（规范化副本编号）优先。
    # 只在任务原名本身不带 _2 / -3 这类后缀时，才把文件名多出的下载器副本后缀归一，
    # 避免官方资产名就叫 app_2.zip 时被误配到同目录下的 app.zip。
    param([string]$TaskName, [string]$FileName)
    $a = Get-CanonicalName $TaskName
    $b = Get-CanonicalName $FileName
    if (-not $a -or -not $b) { return $false }
    if ($a -eq $b) { return $true }

    $taskBase = [System.IO.Path]::GetFileNameWithoutExtension($a)
    if ($taskBase -match '[_-]\d+$') { return $false }

    $fileBase = [System.IO.Path]::GetFileNameWithoutExtension($b)
    $fileExt  = [System.IO.Path]::GetExtension($b)
    $stripped = ([regex]::Replace($fileBase, '[_-]\d+$', '') + $fileExt).ToLowerInvariant()
    return ($a -eq $stripped)
}

function Find-DownloadedFile {
    <#
        找某个任务对应的下载文件，能处理重复下载的两种情况：
          · 覆盖同名文件        → 原文件名，但修改时间更新
          · 下载器自动重命名    → "名字 (1).扩展名"、"名字 (2).扩展名" …
        判据：文件名匹配（含副本编号）且修改时间不早于任务创建时间。
    #>
    param([string[]]$Dirs, [string]$Name, [long]$TaskTs)

    $base = [System.IO.Path]::GetFileNameWithoutExtension($Name)
    $ext = [System.IO.Path]::GetExtension($Name)
    if (-not $base) { return $null }

    # 名字 (1).zip / 名字_2.zip / 名字-2.zip / 名字.zip
    $strict = '^' + [regex]::Escape($base) + '(?:\s+\(\d+\)|[_-]\d+)?' + [regex]::Escape($ext) + '$'
    $exact = [System.Management.Automation.WildcardPattern]::Escape($Name)

    # 任务时间往前放 5 秒，容忍文件系统时间戳精度
    $after = [datetime]::MinValue
    if ($TaskTs -gt 0) {
        try {
            $after = [DateTimeOffset]::FromUnixTimeMilliseconds($TaskTs).LocalDateTime.AddSeconds(-5)
        } catch { $after = [datetime]::MinValue }
    }

    $best = $null
    foreach ($dir in $Dirs) {
        if (-not (Test-IsDir $dir)) { continue }

        # 先用通配符把候选缩到很小，再逐个精确判断，避免全目录正则扫描
        $candidates = @()
        $candidates += Get-ChildItem -LiteralPath $dir -Recurse -File -Filter $exact -ErrorAction SilentlyContinue
        $candidates += Get-ChildItem -LiteralPath $dir -Recurse -File -Filter "${base} (*)$ext" -ErrorAction SilentlyContinue
        $candidates += Get-ChildItem -LiteralPath $dir -Recurse -File -Filter "${base}_*$ext" -ErrorAction SilentlyContinue
        $candidates += Get-ChildItem -LiteralPath $dir -Recurse -File -Filter "${base}-*$ext" -ErrorAction SilentlyContinue

        foreach ($f in $candidates) {
            if ($f.FullName -match "\\$([regex]::Escape($TaskFolderName))\\") { continue }
            if ($TempExt -contains $f.Extension.ToLower()) { continue }
            if ($f.Length -le 0) { continue }

            $isExact = ($f.Name -eq $Name)
            $isCopy = [regex]::IsMatch($f.Name, $strict)
            if (-not ($isExact -or $isCopy)) { continue }

            if ($after -ne [datetime]::MinValue -and $f.LastWriteTime -lt $after) { continue }

            if (-not $best -or $f.LastWriteTime -gt $best.LastWriteTime) { $best = $f }
        }
    }
    return $best
}

function Clear-StaleTasks {
    # 用户取消下载、或没挂脚本时，任务文件会滞留；超过保留期就清掉
    param([System.Collections.Generic.List[string]]$Dirs, [int]$Days = 7)

    $cut = (Get-Date).AddDays(-$Days)
    $removed = 0
    foreach ($d in $Dirs) {
        $cands = @()
        $td = Join-Path $d $TaskFolderName
        if (Test-IsDir $td) {
            $cands += Get-ChildItem -LiteralPath $td -Filter '*.task.json' -File -ErrorAction SilentlyContinue
        }
        $cands += Get-ChildItem -LiteralPath $d -Filter '*.json' -File -ErrorAction SilentlyContinue
        foreach ($f in $cands) {
            if ($f.LastWriteTime -ge $cut) { continue }
            # 根目录的普通 .json 必须先确认是任务文件，绝不误删用户自己的文件
            if ($f.DirectoryName -eq $d -and -not (Test-TaskShape (Read-TaskFile $f.FullName))) { continue }
            try { Remove-Item -LiteralPath $f.FullName -Force -ErrorAction Stop; $removed++ } catch { }
        }
    }
    if ($removed -gt 0) { Write-Log "清理了 $removed 个过期任务文件" }
}

function Find-NewestFile {
    param([string[]]$Dirs, [datetime]$After)

    $best = $null
    foreach ($dir in $Dirs) {
        if (-not (Test-IsDir $dir)) { continue }
        $f = Get-ChildItem -LiteralPath $dir -Recurse -File -ErrorAction SilentlyContinue |
            Where-Object {
                $_.LastWriteTime -gt $After -and
                $_.FullName -notmatch "\\$([regex]::Escape($TaskFolderName))\\" -and
                $_.Name -notlike 'outbox*.txt' -and
                ($TempExt -notcontains $_.Extension.ToLower()) -and
                $_.Length -gt 0
            } |
            Sort-Object LastWriteTime -Descending |
            Select-Object -First 1
        if ($f -and (-not $best -or $f.LastWriteTime -gt $best.LastWriteTime)) { $best = $f }
    }
    return $best
}

#endregion

#region 通知

function Show-ResultNotify {
    # 依次尝试三种后端，任一成功即可，全都失败则静默（不阻塞下载器）
    param([string]$Title, [string]$Body, [ValidateSet('Info', 'Warn', 'Error')][string]$Level = 'Info')

    if ($NoNotify) { return $false }

    # 1) BurntToast 模块（若用户自行安装）
    if (Get-Module -ListAvailable -Name BurntToast -ErrorAction SilentlyContinue) {
        try {
            Import-Module BurntToast -ErrorAction Stop
            New-BurntToastNotification -Text $Title, $Body -ErrorAction Stop
            return $true
        } catch { }
    }

    # 2) WinRT Toast（5.1 与 PowerShell 7 的 AUMID 不同，逐个尝试）
    try {
        [Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime] | Out-Null
        $template = [Windows.UI.Notifications.ToastNotificationManager]::GetTemplateContent(
            [Windows.UI.Notifications.ToastTemplateType]::ToastText02)
        $texts = $template.GetElementsByTagName('text')
        $texts.Item(0).AppendChild($template.CreateTextNode($Title)) | Out-Null
        $texts.Item(1).AppendChild($template.CreateTextNode($Body)) | Out-Null
        $toast = [Windows.UI.Notifications.ToastNotification]::new($template)
        $aumids = @(
            '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe',
            '{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\Microsoft.PowerShell\pwsh.exe'
        )
        foreach ($aumid in $aumids) {
            try {
                [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier($aumid).Show($toast)
                return $true
            } catch { }
        }
    } catch { }

    # 3) 托盘气泡
    try {
        Add-Type -AssemblyName System.Windows.Forms -ErrorAction Stop
        Add-Type -AssemblyName System.Drawing -ErrorAction Stop
        $icon = [System.Drawing.SystemIcons]::Information
        $tip = [System.Windows.Forms.ToolTipIcon]::Info
        if ($Level -eq 'Warn') { $icon = [System.Drawing.SystemIcons]::Warning; $tip = [System.Windows.Forms.ToolTipIcon]::Warning }
        if ($Level -eq 'Error') { $icon = [System.Drawing.SystemIcons]::Error; $tip = [System.Windows.Forms.ToolTipIcon]::Error }

        $ni = New-Object System.Windows.Forms.NotifyIcon
        $ni.Icon = $icon
        $ni.Text = '镜像快车道'
        $ni.Visible = $true
        $ni.ShowBalloonTip(5000, $Title, $Body, $tip)
        Start-Sleep -Milliseconds 5200
        $ni.Visible = $false
        $ni.Dispose()
        return $true
    } catch { }

    Write-Log '系统通知未发出（三种后端均失败）：请在 Windows 设置 → 系统 → 通知中允许 PowerShell，或安装 BurntToast 模块'
    return $false
}

#endregion

#region outbox

function Resolve-OutboxPath {
    param([string[]]$Dirs)
    if ($Outbox) { return $Outbox }
    if ($Dirs -and $Dirs.Count -gt 0) {
        # 记录统一放进 _mfl-tasks，下载根目录保持干净
        $td = Join-Path $Dirs[0] $TaskFolderName
        if (-not (Test-IsDir $td)) {
            try { New-Item -ItemType Directory -Path $td -Force | Out-Null } catch { }
        }
        return (Join-Path $td 'outbox.txt')
    }
    return $null
}

function Write-OutboxLine {
    param([string]$OutboxPath, [string]$FilePath, [string]$Hash, [string]$State, [string]$Trust = '')

    if (-not $OutboxPath) { return }
    $dir = Split-Path -Parent $OutboxPath
    if ($dir -and -not (Test-IsDir $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }

    # 毫秒时间戳；扩展对旧版秒级记录也做了兼容
    $ts = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $line = "{0}|{1}|{2}|{3}" -f $FilePath, $Hash, $State, $ts
    # 第 5 段是可信度，旧版扩展会忽略它
    if ($Trust) { $line = $line + "|" + $Trust }

    for ($i = 0; $i -lt 6; $i++) {
        try {
            [System.IO.File]::AppendAllText($OutboxPath, $line + "`n",
                (New-Object System.Text.UTF8Encoding($false)))
            break
        } catch { Start-Sleep -Milliseconds 150 }
    }
    Trim-Outbox -OutboxPath $OutboxPath
}

function Trim-Outbox {
    param([string]$OutboxPath)
    try {
        if (-not (Test-Path -LiteralPath $OutboxPath)) { return }
        $lines = [System.IO.File]::ReadAllLines($OutboxPath)
        $cut = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - [long]($KeepDays * 86400000)
        $kept = @()
        foreach ($l in $lines) {
            if ([string]::IsNullOrWhiteSpace($l)) { continue }
            $parts = $l.Split('|')
            if ($parts.Count -lt 4) { continue }
            $t = [long]0
            [void][long]::TryParse($parts[3], [ref]$t)
            if ($t -gt 0 -and $t -lt 1000000000000) { $t = $t * 1000 }   # 兼容旧的秒级记录
            if ($t -eq 0 -or $t -ge $cut) { $kept += $l }
        }
        if ($kept.Count -gt $MaxLines) { $kept = $kept[($kept.Count - $MaxLines)..($kept.Count - 1)] }
        if ($kept.Count -ne $lines.Count) {
            [System.IO.File]::WriteAllLines($OutboxPath, [string[]]$kept,
                (New-Object System.Text.UTF8Encoding($false)))
        }
    } catch { }
}

#endregion

#region 校验

function Get-FileSha256 {
    # 用 .NET 计算，不依赖 Get-FileHash：下载器通过 CreateProcess 启动 PowerShell 时
    # 环境可能没有 PSModulePath，这时 cmdlet 会报「无法将 Get-FileHash 识别为 cmdlet」。
    param([string]$Target)
    try {
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
            $fs = [System.IO.File]::Open($Target, [System.IO.FileMode]::Open,
                [System.IO.FileAccess]::Read, [System.IO.FileShare]::ReadWrite)
            try {
                return ([System.BitConverter]::ToString($sha.ComputeHash($fs)) -replace '-', '').ToLowerInvariant()
            } finally { $fs.Dispose() }
        } finally { $sha.Dispose() }
    } catch { return $null }
}

#region 回源复核：任务文件里的哈希是不是真的来自 GitHub

$script:ApiBase = 'https://api.github.com'
$script:RemoteCache = @{}

#region 回源凭据：凭据文件优先，环境变量兜底

function Test-TokenShape {
    # 只做基本合法性检查，不强制 GitHub 的 token 前缀（也允许其他认证形式）
    param([string]$Value)
    if (-not $Value) { return $false }
    $v = $Value.Trim()
    if ($v.Length -lt 8 -or $v.Length -gt 512) { return $false }
    if ($v -match '\s') { return $false }
    return $true
}

function Read-TokenFile {
    # 明文，或 "dpapi:" + Base64（ProtectedData / CurrentUser，仅当前用户可解）。
    # 允许在文件里写 # 注释，取第一行有效内容；读失败一律当作"没有凭据"。
    param([string]$Path)
    if (-not $Path -or -not (Test-Path -LiteralPath $Path -PathType Leaf)) { return '' }
    try {
        $raw = [System.IO.File]::ReadAllText($Path, [System.Text.Encoding]::UTF8)
    } catch { return '' }
    if (-not $raw) { return '' }

    $line = ''
    foreach ($l in ($raw -split "`r?`n")) {
        $t = $l.Trim()
        if (-not $t -or $t.StartsWith('#')) { continue }
        $line = $t
        break
    }
    if (-not $line) { return '' }

    if ($line.StartsWith('dpapi:')) {
        try {
            Add-Type -AssemblyName System.Security -ErrorAction SilentlyContinue
            $bytes = [Convert]::FromBase64String($line.Substring(6).Trim())
            $plain = [System.Security.Cryptography.ProtectedData]::Unprotect(
                $bytes, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
            return [System.Text.Encoding]::UTF8.GetString($plain).Trim()
        } catch { return '' }
    }
    return $line
}

function Get-ApiToken {
    <#
      优先级（用户指定「凭据文件优先」）：
        1) -TokenFile 指定的文件 → 默认 $script:DefaultTokenFile（脚本同目录 auth.txt）
        2) 环境变量：Process → User(HKCU\Environment) → Machine(HKLM\...\Environment)
      后两级直接读注册表，因此 setx 之后不必重启下载器主进程；每次下载回调都是新进程，
      token 轮换后下一次回调立即生效。token 绝不写进日志 / outbox / 通知。
    #>
    param(
        [string]$TokenFile = '',
        [string]$EnvName = 'GITHUB_TOKEN'
    )

    $paths = @()
    if ($TokenFile) { $paths += $TokenFile }
    if ($paths -notcontains $script:DefaultTokenFile) { $paths += $script:DefaultTokenFile }
    foreach ($p in $paths) {
        $v = Read-TokenFile -Path $p
        if (Test-TokenShape $v) { return $v.Trim() }
    }

    foreach ($scope in @('Process', 'User', 'Machine')) {
        try {
            $v = [string][Environment]::GetEnvironmentVariable($EnvName, $scope)
        } catch { continue }
        if (Test-TokenShape $v) { return $v.Trim() }
    }
    return ''
}

#endregion

function New-TrustResult {
    param([string]$State, [string]$Digest = '', [long]$Size = 0, [string]$Note = '')
    return [pscustomobject]@{ State = $State; Digest = $Digest; Size = $Size; Note = $Note }
}

<#
  回源 api.github.com，取该资产"此刻"的官方 digest 与字节数。

  意义：任务文件是磁盘上的普通 JSON，任何本地进程都能改。
  脚本不再无条件相信它，而是拿任务里的锚点（repo / tag / assetId）
  自己去 GitHub 再问一次，两边不一致就当场报警。

  返回 State：
    match / conflict —— 拿到官方 digest，可以对比
    nodigest         —— 资产存在，但 GitHub 没给 digest（老资产 / 私有库）
    unavailable      —— 网络失败、限速、缺少锚点
    skipped          —— -NoNet 关闭
#>
function Get-RemoteAsset {
    param([string]$Repo, [string]$Tag, [long]$AssetId = 0, [string]$AssetName = '')

    if ($NoNet) { return (New-TrustResult 'skipped' -Note '已用 -NoNet 关闭回源复核') }
    if (-not $Repo -or $Repo -notmatch '^[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$') {
        return (New-TrustResult 'unavailable' -Note '任务文件里没有仓库锚点，无法回源')
    }

    $key = '{0}|{1}|{2}|{3}' -f $Repo, $Tag, $AssetId, $AssetName
    if ($script:RemoteCache.ContainsKey($key)) { return $script:RemoteCache[$key] }

    $headers = @{ 'Accept' = 'application/vnd.github+json'; 'User-Agent' = 'mfl-hash-hook' }
    $tok = Get-ApiToken -TokenFile $TokenFile
    if ($tok) { $headers['Authorization'] = 'Bearer ' + $tok }

    # 地址前缀写死，任务文件无法把请求引到别的主机
    #
    # 查询顺序很重要：有数字资产 id 时先按 id 精确查。
    # 同一仓库的多个 release 里常出现同名资产（foo.zip 每个版本都有），
    # 按 id 查才能保证拿到的是"这一个资产",而不是别的版本的同一个名字。
    $uris = @()
    if ($AssetId -gt 0) {
        $uris += ('{0}/repos/{1}/releases/assets/{2}' -f $script:ApiBase, $Repo, $AssetId)
    }
    if ($Tag) {
        $uris += ('{0}/repos/{1}/releases/tags/{2}' -f $script:ApiBase, $Repo, [uri]::EscapeDataString($Tag))
    } else {
        $uris += ('{0}/repos/{1}/releases?per_page=5' -f $script:ApiBase, $Repo)
    }

    $resp = $null
    $single = $false
    $lastErr = ''
    foreach ($uri in $uris) {
        try {
            try { [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12 } catch { }
            $resp = Invoke-RestMethod -Uri $uri -Headers $headers -TimeoutSec $NetTimeoutSec -ErrorAction Stop
            $single = ($uri -match '/releases/assets/')
            break
        } catch {
            $resp = $null
            $lastErr = $_.Exception.Message
        }
    }

    if (-not $resp) {
        $msg = $lastErr
        if ($msg -match '40[13]|429') {
            # 匿名访问按出口 IP 限 60 次/小时，代理节点被别人用满就会 403；
            # 说清怎么解除，比只写「凭证不足」有用
            $msg = if ($tok) { 'API 限速或凭证不被接受' }
                   else { '匿名 API 限额用尽（403/429）；配置 auth.txt 或 GITHUB_TOKEN 可解除' }
        }
        $mode = if ($tok) { '已带凭据' } else { '匿名' }
        Write-Log ("回源失败（{0}）：{1}" -f $mode, $msg)
        $r = New-TrustResult 'unavailable' -Note ("回源失败：" + $msg)
        $script:RemoteCache[$key] = $r
        return $r
    }

    # 按 id 查回来的是单个资产对象，直接就是命中项
    if ($single) {
        $size = 0
        try { $size = [long]$resp.size } catch { }
        $digest = [string]$resp.digest
        if ($digest -and $digest -match '^sha256:([a-f0-9]{64})$') {
            Write-Log ("回源命中资产 id={0}（按 id 精确查）" -f $AssetId)
            $r = New-TrustResult 'ok' -Digest $Matches[1].ToLower() -Size $size
            $script:RemoteCache[$key] = $r
            return $r
        }
        $r = New-TrustResult 'nodigest' -Size $size -Note 'GitHub 未提供该资产的 digest'
        $script:RemoteCache[$key] = $r
        return $r
    }

    if ($resp -is [array]) { $resp = $resp | Select-Object -First 1 }
    if (-not $resp -or -not $resp.assets) {
        $r = New-TrustResult 'unavailable' -Note '回源没找到对应的 release'
        $script:RemoteCache[$key] = $r
        return $r
    }

    $assets = @($resp.assets)
    $hit = $null
    if ($AssetId -gt 0) {
        $hit = $assets | Where-Object { [long]$_.id -eq $AssetId } | Select-Object -First 1
    }
    if (-not $hit -and $AssetName) {
        $hit = $assets | Where-Object { [string]$_.name -eq $AssetName } | Select-Object -First 1
    }
    if (-not $hit) {
        $r = New-TrustResult 'unavailable' -Note '回源时该资产已不存在（可能被替换或删除）'
        $script:RemoteCache[$key] = $r
        return $r
    }

    $size = 0
    try { $size = [long]$hit.size } catch { }

    $digest = [string]$hit.digest
    if ($digest -and $digest -match '^sha256:([a-f0-9]{64})$') {
        $r = New-TrustResult 'ok' -Digest $Matches[1].ToLower() -Size $size
    } else {
        $r = New-TrustResult 'nodigest' -Size $size -Note 'GitHub 未提供该资产的 digest'
    }
    $script:RemoteCache[$key] = $r
    return $r
}

<#
  把"下载文件的实际哈希 / 任务文件的 expected / 回源的官方 digest"
  三者合成为一句人话结论。这是整个校验的可信度出口。
#>
function Resolve-Trust {
    param([string]$Actual, [string]$Expected, $Remote)

    if (-not $Expected) {
        return [pscustomobject]@{ Verdict = 'none'; Label = '未取得官方哈希，仅报告本地值'; Detail = '' }
    }

    $exp = $Expected.ToLower()

    if ($Remote -and $Remote.State -eq 'ok') {
        if ($Remote.Digest -ne $exp) {
            return [pscustomobject]@{
                Verdict = 'conflict'
                Label   = '哈希来源冲突：任务文件与 GitHub API 不一致'
                Detail  = "任务文件 $exp`nGitHub API $($Remote.Digest)"
            }
        }
        if ($Actual -eq $exp) {
            return [pscustomobject]@{ Verdict = 'pass'; Label = '已回源 GitHub API 复核一致'; Detail = '' }
        }
        return [pscustomobject]@{ Verdict = 'fail'; Label = '哈希与 GitHub API 一致，但文件内容不符'; Detail = '' }
    }

    # 无法回源时只能信任务文件，必须如实降级
    if ($Actual -ne $exp) {
        return [pscustomobject]@{ Verdict = 'fail'; Label = '哈希不一致，文件可能损坏或被篡改'; Detail = '' }
    }
    $why = if ($Remote) { $Remote.Note } else { '未做回源复核' }
    return [pscustomobject]@{ Verdict = 'pass-unverified'; Label = "仅凭任务文件通过（$why）"; Detail = '' }
}

function Invoke-Verify {
    param(
        [string]$FilePath,
        [string]$Expected,
        [string]$ExpectedSource,
        [string]$DisplayName,
        [string]$OutboxPath,
        [string]$TaskFile,
        $Remote = $null,
        [long]$ExpectedSize = 0
    )

    $name = if ($DisplayName) { $DisplayName } else { Split-Path -Leaf $FilePath }

    if (-not (Test-Path -LiteralPath $FilePath)) {
        Write-Log "文件不存在: $FilePath"
        Show-ResultNotify -Title '校验未能进行' -Body "$name 尚未出现在磁盘上" -Level Warn | Out-Null
        return $null
    }

    $actual = Get-FileSha256 $FilePath
    if (-not $actual) {
        Write-Log "无法计算哈希: $FilePath"
        return $null
    }

    $trust = Resolve-Trust -Actual $actual -Expected $Expected -Remote $Remote
    $match = switch ($trust.Verdict) {
        'pass' { $true }
        'pass-unverified' { $true }
        'fail' { $false }
        'conflict' { $false }
        default { $null }
    }

    # 字节数锚点：文件名相同但大小不同，多半是镜像给了另一个东西
    $sizeNote = ''
    try {
        $len = [long](Get-Item -LiteralPath $FilePath).Length
        $want = if ($ExpectedSize -gt 0) { $ExpectedSize } elseif ($Remote -and $Remote.Size -gt 0) { $Remote.Size } else { 0 }
        if ($want -gt 0 -and $len -ne $want) {
            $sizeNote = "`n大小异常：本地 $len 字节 / 官方 $want 字节"
            Write-Log "大小不一致: $len != $want"
        }
    } catch { }

    # 第 5 段告诉扩展：这次通过是"回源复核过"还是"只信了本地文件"，
    # 失败也要写明 fail / conflict，否则 outbox 里看不出哈希不符（曾把失败写成 ok 且无标记）
    $trustTag = switch ($trust.Verdict) {
        'pass' { 'pass' }
        'pass-unverified' { 'pass-unverified' }
        'conflict' { 'conflict' }
        'fail' { 'fail' }
        'none' { 'none' }
        default { '' }
    }
    $state = switch ($trust.Verdict) {
        'fail' { 'fail' }
        'conflict' { 'conflict' }
        default { 'ok' }
    }
    Write-OutboxLine -OutboxPath $OutboxPath -FilePath $FilePath -Hash $actual -State $state -Trust $trustTag

    $src = if ($ExpectedSource) { $ExpectedSource } else { '公告值' }
    if ($trust.Verdict -eq 'none') {
        Show-ResultNotify -Title '已计算哈希' `
            -Body "$name`n未取得官方哈希，仅报告本地值" -Level Warn | Out-Null
    } elseif ($trust.Verdict -eq 'conflict') {
        Show-ResultNotify -Title '哈希来源被改动' `
            -Body "$name`n$($trust.Detail)`n不要相信任务文件，请核对后重下" -Level Error | Out-Null
    } elseif ($match) {
        $lvl = if ($trust.Verdict -eq 'pass') { 'Info' } else { 'Warn' }
        $body = "$name`nSHA-256 与 $src 一致；$($trust.Label)$sizeNote"
        Show-ResultNotify -Title $(if ($lvl -eq 'Info') { '校验通过' } else { '校验通过（未复核）' }) -Body $body -Level $lvl | Out-Null
    } else {
        Show-ResultNotify -Title '校验失败' `
            -Body "$name`n$($trust.Label)$sizeNote`n建议重新下载" -Level Error | Out-Null
    }

    if ($TaskFile) { Remove-TaskFile $TaskFile }

    return [pscustomobject]@{
        Name     = $name
        Path     = $FilePath
        Actual   = $actual
        Expected = $Expected
        Match    = $match
        Source   = $src
        Trust    = $trust
    }
}

#endregion

# 仅供测试/调试：只加载函数定义，不跑主流程
if ($Lib) { return }

#region 主流程

try {
    # 必须用 @() 包住：PowerShell 会把单元素集合展开成字符串，导致 $dirs[0] 取到首字符
    $dirs = @(Resolve-DownloadDirs)
    if ($dirs.Count -eq 0) {
        Write-Log '未找到可用下载目录，请用 -DownloadDir 指定'
        exit 1
    }

    $outboxPath = Resolve-OutboxPath -Dirs $dirs

    # 顺手清掉滞留的任务文件（用户取消下载、或本次之前没挂脚本）
    Clear-StaleTasks -Dirs $dirs

    # 1) 失败回报：不算哈希
    #
    # 下载器失败回调同样会对"任意来源"的下载触发，所以默认只回报扩展接管过的那次，
    # 否则下一个普通文件失败也会弹通知、写记录。
    if ($Status -eq 'fail') {
        $target = $Arg2
        if (-not $target -and $Arg0 -and (Test-Path -LiteralPath $Arg0)) { $target = $Arg0 }

        $leaf = ''
        if ($target -and $target -ne '<下载失败>') { $leaf = Split-Path -Leaf $target }

        $hasTask = $false
        if ($leaf) {
            foreach ($t in (Get-TaskFiles -Dirs $dirs)) {
                $j = $t.Task
                if ($j -and $j.name -and (Test-NameMatch -TaskName $j.name -FileName $leaf)) { $hasTask = $true; break }
            }
        }

        if (-not $hasTask -and -not $ScanRecent) {
            Write-Log '失败回报没有对应的校验任务，跳过'
            exit 0
        }

        if (-not $target) { $target = '<下载失败>' }
        Write-OutboxLine -OutboxPath $outboxPath -FilePath $target -Hash '' -State 'fail'
        Show-ResultNotify -Title '下载失败' -Body '本次下载未完成，未做哈希校验' -Level Error | Out-Null
        Write-Log '已记录下载失败'
        exit 0
    }

    # 2) 显式传入路径（Gopeed / aria2 / Motrix 风格）
    $explicit = $Arg2
    if (-not $explicit -and $Arg0 -and (Test-Path -LiteralPath $Arg0)) { $explicit = $Arg0 }

    if ($explicit -and (Test-Path -LiteralPath $explicit)) {
        $explicit = (Resolve-Path -LiteralPath $explicit).Path
        $leaf = Split-Path -Leaf $explicit

        $expected = ''
        $source = ''
        $taskFile = ''
        $remote = $null
        $expSize = [long]0
        $taskHit = $false
        foreach ($t in (Get-TaskFiles -Dirs $dirs)) {
            $j = $t.Task
            # 下载器会把重名文件改叫 "名字 (1).zip" / "名字_2.zip"，任务里记的是原名，
            # 所以要同时接受几种副本命名（Test-NameMatch 里原名精确匹配优先）。
            if ($j -and $j.name -and (Test-NameMatch -TaskName $j.name -FileName $leaf)) {
                # 命中任务就算"这次要管的下载"，即使扩展没取到期望哈希
                $taskHit = $true
                $taskFile = $t.File.FullName
                if ($j.expected) {
                    $expected = [string]$j.expected
                    $source = if ($j.source) { [string]$j.source } else { '公告值' }
                    if ($j.size) { try { $expSize = [long]$j.size } catch { $expSize = 0 } }
                    # 回源要用官方资产名，不能用下载器改过的副本名（如 foo_2.zip）
                    $remote = Get-RemoteAsset -Repo ([string]$j.repo) -Tag ([string]$j.tag) `
                        -AssetId ([long]$(if ($j.assetId) { $j.assetId } else { 0 })) -AssetName ([string]$j.name)
                }
                break
            }
        }

        # 没有任务文件 = 不是扩展接管的 GitHub 下载（例如从别的站下同一个名字）。
        # 默认不处理：不弹通知、不写记录，避免多线程下载器每次完成都打扰。
        if (-not $taskHit -and -not $ScanRecent) {
            Write-Log "没有对应的校验任务，跳过: $leaf"
            exit 0
        }

        $r = Invoke-Verify -FilePath $explicit -Expected $expected -ExpectedSource $source `
            -DisplayName $leaf -OutboxPath $outboxPath -TaskFile $taskFile `
            -Remote $remote -ExpectedSize $expSize
        if ($r) {
            $v = if ($null -eq $r.Match) { '仅计算' } elseif ($r.Match) { '一致' } else { '不一致' }
            Write-Log ("{0}  {1}（{2}）" -f $r.Name, $v, $r.Trust.Label)
        }
        exit 0
    }

    # 3) 任务文件模式：扩展写了期望哈希
    $handled = 0
    $pending = 0
    foreach ($t in (Get-TaskFiles -Dirs $dirs)) {
        $task = $t.Task
        if (-not $task -or -not $task.name) { Remove-TaskFile $t.File.FullName; continue }

        $name = [string]$task.name

        # 任务时间用于判断"哪个才是这次下的"（重复下载时会有旧文件）
        $taskTs = [long]0
        if ($task.ts) { try { $taskTs = [long]$task.ts } catch { $taskTs = 0 } }

        # 先在任务文件所在的下载根下找，其次其它候选目录
        $searchOrder = @($t.Root) + @($dirs | Where-Object { $_ -ne $t.Root })
        $found = Find-DownloadedFile -Dirs $searchOrder -Name $name -TaskTs $taskTs

        # 下载器回调可能比"改名到最终文件名"早一步（还叫 .part / 临时名），
        # 任务刚写下时多等几秒再看一次，避免误判成"没下到"。
        if (-not $found) {
            $fresh = ((Get-Date) - $t.File.LastWriteTime).TotalSeconds -lt 120
            if ($fresh) {
                for ($i = 0; $i -lt 3 -and -not $found; $i++) {
                    Start-Sleep -Milliseconds 1500
                    $found = Find-DownloadedFile -Dirs $searchOrder -Name $name -TaskTs $taskTs
                }
                if ($found) { Write-Log "延迟命中: $($found.Name)" }
            }
        }

        if (-not $found) {
            $age = (Get-Date) - $t.File.LastWriteTime
            if ($age.TotalSeconds -gt $MaxWaitSeconds) {
                Write-Log "任务已超过等待时间且找不到文件，跳过: $name"
                Remove-TaskFile $t.File.FullName
            } else {
                Write-Log "等待文件落盘: $name"
                $pending++
            }
            continue
        }

        if ($found.Name -ne $name) {
            Write-Log "按副本匹配到: $($found.Name)（原文件名 $name）"
        }

        $expected = if ($task.expected) { [string]$task.expected } else { '' }
        $source = if ($task.source) { [string]$task.source } else { '公告值' }
        $expSize = [long]0
        if ($task.size) { try { $expSize = [long]$task.size } catch { $expSize = 0 } }

        # 不信任务文件，回源核对哈希来源；-NoNet 时自动跳过
        $remote = $null
        if ($expected) {
            $assetId = [long]0
            if ($task.assetId) { try { $assetId = [long]$task.assetId } catch { $assetId = 0 } }
            $remote = Get-RemoteAsset -Repo ([string]$task.repo) -Tag ([string]$task.tag) `
                -AssetId $assetId -AssetName $name
        }

        $r = Invoke-Verify -FilePath $found.FullName -Expected $expected -ExpectedSource $source `
            -DisplayName $name -OutboxPath $outboxPath -TaskFile $t.File.FullName `
            -Remote $remote -ExpectedSize $expSize
        if ($r) {
            $handled++
            $v = if ($null -eq $r.Match) { '仅计算' } elseif ($r.Match) { '一致' } else { '不一致' }
            Write-Log ("{0}  {1}（{2}）" -f $r.Name, $v, $r.Trust.Label)
        }
    }

    # 有任务在等待落盘时，不要用"最新文件"兜底，否则会误判无关文件
    if ($handled -gt 0 -or $pending -gt 0) { exit 0 }

    # 4) 兜底：没有任务文件时，处理最新的下载文件（默认关闭）
    #
    # 下载器会对每一次完成都调用本脚本，其中有大量非 GitHub 的下载。
    # 默认不扫描、不通知、不写记录，避免把无关文件当成待校验对象。
    if (-not $ScanRecent) {
        Write-Log '没有校验任务，跳过（需要"算一下最新下载的哈希"请加 -ScanRecent）'
        exit 0
    }

    $after = (Get-Date).AddMinutes(-$RecentMinutes)
    $newest = Find-NewestFile -Dirs $dirs -After $after
    if (-not $newest) {
        Write-Log '没有待校验的文件'
        exit 0
    }

    Write-Log "无任务文件，按最新文件处理: $($newest.FullName)"
    $r = Invoke-Verify -FilePath $newest.FullName -Expected '' -ExpectedSource '' `
        -DisplayName $newest.Name -OutboxPath $outboxPath -TaskFile ''
    if ($r) { Write-Log ("{0}  仅计算哈希" -f $r.Name) }
    exit 0
} catch {
    Write-Log ("出错: " + $_.Exception.Message)
    exit 1
}

#endregion
