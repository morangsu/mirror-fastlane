# Start the Gopeed Webhook listener with no visible console window.
# Invoked by the logon scheduled task via powershell -WindowStyle Hidden.
[CmdletBinding()]
param([string]$DeployDir = '')

$ErrorActionPreference = 'Stop'
if (-not $DeployDir) { $DeployDir = Split-Path -Parent $PSCommandPath }
$mjs = Join-Path $DeployDir 'webhook-listener.mjs'
$mirrors = Join-Path $DeployDir 'builtin-mirrors.json'

function Find-NodeExe {
    $c = Get-Command node.exe -ErrorAction SilentlyContinue
    if ($c -and $c.Source -match 'node\.exe$') { return $c.Source }
    $wb = Join-Path $env:USERPROFILE '.workbuddy\binaries\node\versions'
    if (Test-Path -LiteralPath $wb -PathType Container) {
        $cand = Get-ChildItem -LiteralPath $wb -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName 'node.exe' } |
            Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
            Sort-Object { (Get-Item -LiteralPath $_).LastWriteTime } -Descending |
            Select-Object -First 1
        if ($cand) { return $cand }
    }
    foreach ($p in @('D:\scoop\apps\nodejs-lts\current\node.exe', 'D:\scoop\apps\nodejs\current\node.exe', 'C:\Program Files\nodejs\node.exe')) {
        if (Test-Path -LiteralPath $p -PathType Leaf) { return $p }
    }
    return ''
}

$node = Find-NodeExe
if (-not $node) { throw 'Node.js not found.' }

# Stop any existing listener first so port 19317 is free.
try {
    $olds = Get-CimInstance Win32_Process -Filter "Name='node.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.CommandLine -like '*webhook-listener.mjs*' }
    foreach ($o in $olds) { Stop-Process -Id $o.ProcessId -Force -ErrorAction SilentlyContinue }
} catch { }

$argList = @('"' + $mjs + '"', '--port', '19317', '--mirrors', '"' + $mirrors + '"')
Start-Process -FilePath $node -ArgumentList $argList -WindowStyle Hidden
