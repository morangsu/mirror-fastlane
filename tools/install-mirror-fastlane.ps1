# Deploy Mirror Fastlane native service and register logon auto-start.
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
foreach ($k in @('gopeed_api_url','api_token','client_secret','direct_mode','download_dir','port')) {
    if (-not ($cfg.PSObject.Properties.Name -contains $k)) {
        $cfg | Add-Member -NotePropertyName $k -NotePropertyValue ''
    }
}
if (-not $cfg.gopeed_api_url) { $cfg.gopeed_api_url = 'http://127.0.0.1:9999' }
if (-not $cfg.port) { $cfg.port = 19317 }
$cfg.direct_mode = $true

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

if ($NoTask) { exit 0 }

# 2) Stop legacy listeners before replacing the exe (Windows locks running binaries).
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
Copy-Item -LiteralPath (Join-Path $repo 'data\builtin-mirrors.json') -Destination (Join-Path $DeployDir 'builtin-mirrors.json') -Force
Write-Output "[OK] deployed builtin-mirrors.json"

$action = New-ScheduledTaskAction -Execute $exeDst -Argument '--port 19317'
$trigger = New-ScheduledTaskTrigger -AtLogOn
Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Force | Out-Null
Write-Output "[OK] created/updated logon task $TaskName (native exe, no window)"
Write-Output "     exe: $exeDst"

try {
    Start-ScheduledTask -TaskName $TaskName -ErrorAction Stop
    Write-Output "[OK] started listener"
} catch {
    Write-Output "[!] could not start now; it will run at next logon"
}
