# LEGACY / ROLLBACK ONLY - mutually exclusive with install-mirror-fastlane.ps1.
# Running this registers a second logon task on port 19317; the current extension's
# client_secret auth will fail against this Node listener. Only use when rolling back
# to an older extension build that relies on task.json + FSA outbox polling.
# Deploy the Gopeed Webhook listener and register logon auto-start (no console window).
# Usage:
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-webhook-listener.ps1
#   powershell -NoProfile -ExecutionPolicy Bypass -File tools\install-webhook-listener.ps1 -NoTask
[CmdletBinding()]
param(
    [string]$DeployDir = '',
    [string]$TaskName = 'MirrorFastlane Webhook Listener',
    [switch]$NoTask
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $DeployDir) { $DeployDir = Join-Path $env:LOCALAPPDATA 'MirrorFastlane' }
if (-not (Test-Path -LiteralPath $DeployDir -PathType Container)) {
    New-Item -ItemType Directory -Path $DeployDir -Force | Out-Null
}

foreach ($f in @('webhook-listener.mjs', 'webhook-listener.cmd', 'builtin-mirrors.json', 'start-webhook-hidden.ps1')) {
    $src = switch ($f) {
        'builtin-mirrors.json' { Join-Path $repo 'data\builtin-mirrors.json' }
        default { Join-Path $repo ('tools\' + $f) }
    }
    Copy-Item -LiteralPath $src -Destination (Join-Path $DeployDir $f) -Force
    Write-Output "[OK] deployed $f"
}

if ($NoTask) { exit 0 }

$starter = Join-Path $DeployDir 'start-webhook-hidden.ps1'
# Hidden PowerShell launches node.exe with Start-Process -WindowStyle Hidden,
# so no console window is created in the interactive logon session.
$taskArgs = ('-NoProfile -WindowStyle Hidden -ExecutionPolicy Bypass -File "{0}" -DeployDir "{1}"' -f $starter, $DeployDir)
$action = New-ScheduledTaskAction -Execute 'powershell.exe' -Argument $taskArgs
$trigger = New-ScheduledTaskTrigger -AtLogOn
Register-ScheduledTask -TaskName $TaskName -Action $action -Trigger $trigger -Force | Out-Null
Write-Output "[OK] created/updated logon task $TaskName (no console window)"
Write-Output "     args: $taskArgs"

try {
    Start-ScheduledTask -TaskName $TaskName -ErrorAction Stop
    Write-Output "[OK] started listener"
} catch {
    Write-Output "[!] could not start now; it will run at next logon"
}
