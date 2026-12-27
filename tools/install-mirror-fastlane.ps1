# Deploy Mirror Fastlane native service and register logon auto-start.
# Normally unnecessary: mirror-fastlane.exe self-installs on first double-click
# (one UAC prompt, then runs with normal privileges). Use this script for scripted
# / silent deployment or -RotateGopeedToken.
# The exe is a GUI-subsystem binary: no console, no tray, no PowerShell/Node at runtime.
# Generates a random client_secret for extension <-> service auth and stores the
# Gopeed API token in DPAPI form (never sent to the browser).
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-mirror-fastlane.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-mirror-fastlane.ps1 -RotateGopeedToken
[CmdletBinding()]
param(
    [string]$DeployDir = '',
    [string]$TaskName = 'Mirror Fastlane',
    [string]$ExePath = '',
    [switch]$NoTask,
    [switch]$RotateGopeedToken
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
Add-Type -AssemblyName System.Security
$repo = Split-Path -Parent $PSScriptRoot
if (-not $DeployDir) { $DeployDir = Join-Path $env:LOCALAPPDATA 'MirrorFastlane' }
if (-not (Test-Path -LiteralPath $DeployDir -PathType Container)) {
    New-Item -ItemType Directory -Path $DeployDir -Force | Out-Null
}

function New-RandomHex([int]$Bytes = 32) {
    $b = New-Object byte[] $Bytes
    $rng = [System.Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($b) } finally { $rng.Dispose() }
    return ([System.BitConverter]::ToString($b) -replace '-', '').ToLowerInvariant()
}
function Protect-Dpapi([string]$Plain) {
    $b = [System.Text.Encoding]::UTF8.GetBytes($Plain)
    $e = [System.Security.Cryptography.ProtectedData]::Protect($b, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
    return 'dpapi:' + [Convert]::ToBase64String($e)
}
function Unprotect-Dpapi([string]$B64) {
    $b = [Convert]::FromBase64String($B64)
    $p = [System.Security.Cryptography.ProtectedData]::Unprotect($b, $null, [System.Security.Cryptography.DataProtectionScope]::CurrentUser)
    return [System.Text.Encoding]::UTF8.GetString($p)
}
function Resolve-Token([string]$Raw) {
    $t = [string]$Raw
    if ($t.StartsWith('dpapi:')) {
        try { return Unprotect-Dpapi $t.Substring(6).Trim() } catch { return '' }
    }
    return $t
}

# 1) Prepare config.json: random client_secret + DPAPI-protected Gopeed token
$cfgPath = Join-Path $DeployDir 'config.json'
$cfg = $null
if (Test-Path -LiteralPath $cfgPath -PathType Leaf) {
    try { $cfg = [System.IO.File]::ReadAllText($cfgPath) | ConvertFrom-Json } catch { }
}
if (-not $cfg) { $cfg = [pscustomobject]@{} }
foreach ($k in @('gopeed_api_url','api_token','client_secret','direct_mode','download_dir','port','gopeed_path')) {
    if (-not ($cfg.PSObject.Properties.Name -contains $k)) {
        $cfg | Add-Member -NotePropertyName $k -NotePropertyValue ''
    }
}
foreach ($k in @('gopeed_auto_launch','gopeed_auto_exit')) {
    if (-not ($cfg.PSObject.Properties.Name -contains $k)) {
        $cfg | Add-Member -NotePropertyName $k -NotePropertyValue $true
    }
}
if (-not $cfg.gopeed_api_url) { $cfg.gopeed_api_url = 'http://127.0.0.1:9999' }
if (-not $cfg.port) { $cfg.port = 19317 }
$cfg.direct_mode = $true

# Discover gopeed.exe from the gopeed: protocol registration so the service can
# launch it on demand (settings can override gopeed_path later).
if (-not $cfg.gopeed_path) {
    foreach ($reg in @('HKCU:\Software\Classes\gopeed\shell\open\command','HKLM:\Software\Classes\gopeed\shell\open\command')) {
        try {
            $cmd = [string](Get-ItemProperty -LiteralPath $reg -ErrorAction Stop).'(default)'
            if ($cmd -match '^\s*"([^"]+)"') {
                $gp = $Matches[1]
                if (Test-Path -LiteralPath $gp -PathType Leaf) { $cfg.gopeed_path = $gp; break }
            }
        } catch { }
    }
}

$secret = [string]$cfg.client_secret
if ($secret.Trim().Length -lt 16) {
    $secret = New-RandomHex 32
    $cfg.client_secret = $secret
}
$plainToken = Resolve-Token ([string]$cfg.api_token)
if ($RotateGopeedToken) {
    if (-not $plainToken -or $plainToken.Length -lt 8) { throw 'No current Gopeed API token in config.json; set it in Gopeed first' }
    $headers = @{ 'X-Api-Token' = $plainToken; 'Content-Type' = 'application/json' }
    $gcfg = Invoke-RestMethod -Uri ($cfg.gopeed_api_url + '/api/v1/config') -Headers $headers -Method Get
    if ($gcfg.code -ne 0 -or -not $gcfg.data -or -not $gcfg.data.api) { throw 'Gopeed API is unreachable or token is invalid' }
    $newToken = New-RandomHex 32
    $gcfg.data.api.token = $newToken
    $put = Invoke-RestMethod -Uri ($cfg.gopeed_api_url + '/api/v1/config') -Headers $headers -Method Put -Body ($gcfg.data | ConvertTo-Json -Depth 30 -Compress)
    if ($put.code -ne 0) { throw 'Gopeed API rejected token rotation' }
    $plainToken = $newToken
    Write-Output '[OK] rotated Gopeed API token to a random 32-byte hex value'
    Write-Output '[!] RESTART Gopeed for the new token to take effect'
}
if ($plainToken.Length -ge 8) {
    $cfg.api_token = Protect-Dpapi $plainToken
}
$json = $cfg | ConvertTo-Json -Depth 6
[System.IO.File]::WriteAllText($cfgPath, $json + "`n", (New-Object System.Text.UTF8Encoding $false))
Write-Output "[OK] config.json ready (api_token=dpapi, client_secret configured)"
Write-Output "     client_secret=$secret"
Write-Output "     -> paste this into Extension Settings > Local service secret"
if ($cfg.gopeed_path) {
    Write-Output "[OK] gopeed_path=$($cfg.gopeed_path) (auto_launch=$($cfg.gopeed_auto_launch), auto_exit=$($cfg.gopeed_auto_exit))"
} else {
    Write-Output '[!] gopeed.exe not found; set gopeed_path in config.json to enable on-demand launch'
}

$port = if ($cfg.port) { [int]$cfg.port } else { 19317 }

# 1b) Preflight: verify Gopeed is reachable and its Webhook points to this service
if ($plainToken.Length -ge 8) {
    try {
        $gh = @{ 'X-Api-Token' = $plainToken; 'Content-Type' = 'application/json' }
        $gc = Invoke-RestMethod -Uri ($cfg.gopeed_api_url + '/api/v1/config') -Headers $gh -Method Get -TimeoutSec 4
        if ($gc.code -eq 0 -and $gc.data -and $gc.data.webhook) {
            $wh = $gc.data.webhook
            $whEnabled = [bool]$wh.enable
            $whUrls = @()
            if ($wh.urls) { $whUrls += @($wh.urls) }
            if ($wh.url) { $whUrls += [string]$wh.url }
            $wantUrl = 'http://127.0.0.1:' + $port
            $urlOk = $false
            foreach ($u in $whUrls) {
                if (([string]$u).Trim().TrimEnd('/') -eq $wantUrl) { $urlOk = $true }
            }
            if ($whEnabled -and $urlOk) {
                Write-Output "[OK] Gopeed webhook points to $wantUrl"
            } elseif (-not $whEnabled) {
                Write-Output "[!] Gopeed webhook is disabled: enable it and set URL $wantUrl"
            } else {
                Write-Output "[!] Gopeed webhook URL is not $wantUrl (current: $($whUrls -join ', '))"
            }
        } else {
            Write-Output '[!] Gopeed API returned no webhook config; check Gopeed settings manually'
        }
    } catch {
        Write-Output "[!] Cannot read Gopeed config: $($_.Exception.Message)"
        Write-Output '    Make sure Gopeed is running with TCP API enabled and api_token in config.json matches it'
    }
} else {
    Write-Output '[!] No Gopeed API token in config.json; set TCP API token in Gopeed and re-run this script'
}

if ($NoTask) { exit 0 }

# 2) Stop the running task and listeners before replacing the exe (Windows locks running binaries).
foreach ($tn in @($TaskName, 'MirrorFastlane Webhook Listener')) {
    $t = Get-ScheduledTask -TaskName $tn -ErrorAction SilentlyContinue
    if ($t) {
        try { Stop-ScheduledTask -TaskName $tn -ErrorAction SilentlyContinue } catch { }
    }
}
foreach ($procName in @('mfl-hook-rs.exe', 'node.exe')) {
    try {
        $olds = Get-CimInstance Win32_Process -Filter "Name='$procName'" -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -eq 'mfl-hook-rs.exe' -or $_.CommandLine -like '*webhook-listener.mjs*' }
        foreach ($o in $olds) { Stop-Process -Id $o.ProcessId -Force -ErrorAction SilentlyContinue }
    } catch { }
}
try {
    $olds = Get-CimInstance Win32_Process -Filter "Name='mirror-fastlane.exe'" -ErrorAction SilentlyContinue
    foreach ($o in $olds) { Stop-Process -Id $o.ProcessId -Force -ErrorAction SilentlyContinue }
} catch { }
Start-Sleep -Milliseconds 300

foreach ($legacy in @('MirrorFastlane Webhook Listener')) {
    $t = Get-ScheduledTask -TaskName $legacy -ErrorAction SilentlyContinue
    if ($t) { Unregister-ScheduledTask -TaskName $legacy -Confirm:$false }
}

# 3) Deploy exe and mirror list
# Prefer a prebuilt exe (no Rust toolchain needed): -ExePath, deploy dir, or script dir.
if (-not $ExePath) {
    foreach ($dir in @($DeployDir, $PSScriptRoot)) {
        $prebuilt = Get-ChildItem -LiteralPath $dir -Filter 'mirror-fastlane-service-*.exe' -File -ErrorAction SilentlyContinue |
            Sort-Object LastWriteTime -Descending | Select-Object -First 1
        if ($prebuilt) { $ExePath = $prebuilt.FullName; break }
    }
}
if (-not $ExePath) {
    $ExePath = Join-Path $repo 'tools\mirror-fastlane\target\release\mirror-fastlane.exe'
}
if (-not (Test-Path -LiteralPath $ExePath -PathType Leaf)) {
    throw "Exe not found: $ExePath (download mirror-fastlane-service-<version>.exe or run cargo build --release)"
}
$exeDst = Join-Path $DeployDir 'mirror-fastlane.exe'
Copy-Item -LiteralPath $ExePath -Destination $exeDst -Force
Write-Output "[OK] deployed mirror-fastlane.exe"

# Standalone deploy (exe + script in one download folder) may not include data\builtin-mirrors.json;
# the exe embeds the same list as a fallback, so a missing file is only a warning.
$mirrorCandidates = @(
    (Join-Path $repo 'data\builtin-mirrors.json'),
    (Join-Path $PSScriptRoot 'data\builtin-mirrors.json'),
    (Join-Path $PSScriptRoot 'builtin-mirrors.json'),
    (Join-Path $DeployDir 'builtin-mirrors.json')
)
$mirrorSrc = $mirrorCandidates | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } | Select-Object -First 1
if ($mirrorSrc) {
    Copy-Item -LiteralPath $mirrorSrc -Destination (Join-Path $DeployDir 'builtin-mirrors.json') -Force
    Write-Output "[OK] deployed builtin-mirrors.json"
} else {
    Write-Output '[!] builtin-mirrors.json not found; the service will use its embedded mirror allowlist'
}

$action = New-ScheduledTaskAction -Execute $exeDst -Argument '--service'
$trigger = New-ScheduledTaskTrigger -AtLogOn
$taskSettings = New-ScheduledTaskSettingsSet -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries -StartWhenAvailable `
    -MultipleInstances IgnoreNew -RestartCount 3 -RestartInterval (New-TimeSpan -Minutes 1) `
    -ExecutionTimeLimit ([TimeSpan]::Zero)
$taskUser = "$env:USERDOMAIN\$env:USERNAME"
$taskRegistered = $false
try {
    $principal = New-ScheduledTaskPrincipal -UserId $taskUser -LogonType Interactive -RunLevel Limited
    Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $taskSettings -Principal $principal -Force -ErrorAction Stop | Out-Null
    $taskRegistered = $true
} catch {
    try {
        $currentUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().Name
        $principal = New-ScheduledTaskPrincipal -UserId $currentUser -LogonType Interactive -RunLevel Limited
        Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Settings $taskSettings -Principal $principal -Force -ErrorAction Stop | Out-Null
        $taskRegistered = $true
    } catch {
        Write-Output "[!] task registration failed: $($_.Exception.Message)"
    }
}
$task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
if ($taskRegistered -and $task -and $task.Settings.RestartCount -ge 3) {
    Write-Output "[OK] created/updated logon task $TaskName (native exe, no window, Limited run level, auto-restart on failure)"
    # 写入自举标记：之后双击 exe 会识别为“已配置”，直接以普通权限运行/更新，不再提权
    $marker = [ordered]@{
        setup_version = 1
        task_name = $TaskName
        exe = $exeDst
        installed_at = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    }
    [System.IO.File]::WriteAllText((Join-Path $DeployDir 'setup.json'), (($marker | ConvertTo-Json) + "`n"), (New-Object System.Text.UTF8Encoding $false))
    Write-Output "[OK] wrote setup.json (double-click exe reuses this setup without elevation)"
} elseif ($task) {
    Write-Output "[!] existing task '$TaskName' was NOT updated; run this script from an elevated PowerShell to apply auto-restart/power settings"
} else {
    Write-Output "[!] task '$TaskName' is not registered; re-run this script from an elevated PowerShell"
}
Write-Output "     exe: $exeDst"

try {
    Start-ScheduledTask -TaskName $TaskName -ErrorAction Stop
    Write-Output "[OK] started listener"
} catch {
    Write-Output '[!] could not start now; it will run at next logon'
}
