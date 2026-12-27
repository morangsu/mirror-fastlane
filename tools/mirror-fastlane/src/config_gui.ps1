$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName System.Drawing
[System.Windows.Forms.Application]::EnableVisualStyles()

$configPath = __CONFIG_PATH__
$port = __PORT__
$base = "http://127.0.0.1:$port"

$cfg = $null
try { $cfg = Get-Content -LiteralPath $configPath -Raw -Encoding UTF8 | ConvertFrom-Json } catch { $cfg = $null }
$secret = ''
if ($cfg -and $cfg.client_secret) { $secret = [string]$cfg.client_secret }

function Get-ServiceConfig {
  if (-not $secret) { return $null }
  try {
    return Invoke-RestMethod -Uri "$base/config" -Headers @{ 'X-MFL-Client' = $secret } -TimeoutSec 3 -ErrorAction Stop
  } catch { return $null }
}

function Convert-ErrorText($err) {
  $raw = ''
  try {
    $resp = $err.Exception.Response
    if ($resp) {
      $sr = New-Object System.IO.StreamReader($resp.GetResponseStream())
      $txt = $sr.ReadToEnd()
      $resp.Close()
      try {
        $j = $txt | ConvertFrom-Json
        if ($j.error) { $raw = [string]$j.error } else { $raw = $txt }
      } catch { $raw = $txt }
    }
  } catch { }
  if (-not $raw) { $raw = $err.Exception.Message }
  if ($raw -eq 'gopeed-path-not-found') { return 'Gopeed 路径不存在，请点「浏览…」重新选择 gopeed.exe' }
  if ($raw -eq 'download-dir-not-found') { return '下载目录不存在，请重新选择或清空' }
  if ($raw -eq 'invalid-gopeed-api-url') { return 'Gopeed API 地址无效，应为 http://127.0.0.1:端口（默认 9999）' }
  if ($raw -eq 'invalid-api-token') { return 'Gopeed API 令牌格式不正确（8-512 位、不能含空格）' }
  return $raw
}

$releasesPage = 'https://github.com/morangsu/mirror-fastlane/releases'
$linkBlue = [System.Drawing.Color]::FromArgb(31, 111, 235)

function Show-UpdateState($r) {
  if (-not $lnkUpdate) { return }
  if (-not $online -or -not $secret) {
    $lnkUpdate.Text = '检查更新需要本机服务在运行；点此直接打开 GitHub Releases 页面'
    $lnkUpdate.Tag = $releasesPage
    $lnkUpdate.LinkColor = $linkBlue
    return
  }
  if (-not $r) {
    $lnkUpdate.Text = '尚未检查更新（点此打开 GitHub Releases 页面）'
    $lnkUpdate.Tag = $releasesPage
    $lnkUpdate.LinkColor = $linkBlue
    return
  }
  if ($r.ok) {
    if ($r.hasUpdate) {
      $url = $releasesPage
      if ($r.release -and $r.release.url) { $url = [string]$r.release.url }
      $lnkUpdate.Text = "发现新版本 v$($r.latest)（当前 v$($r.current)）：点此查看更新说明并下载新版 exe"
      $lnkUpdate.Tag = $url
      $lnkUpdate.LinkColor = $amber
    } else {
      $lnkUpdate.Text = "已是最新版本 v$($r.current)（GitHub Releases 未发现更新）"
      $lnkUpdate.Tag = $releasesPage
      $lnkUpdate.LinkColor = $green
    }
  } else {
    $err = [string]$r.error
    if (-not $err) { $err = '未知错误' }
    $lnkUpdate.Text = "检查更新失败：$err（点此打开 Release 页面）"
    $lnkUpdate.Tag = $releasesPage
    $lnkUpdate.LinkColor = $amber
  }
}

function Invoke-UpdateCheck([bool]$force) {
  if (-not $online -or -not $secret) {
    Show-UpdateState $null
    return
  }
  $btnUpdate.Enabled = $false
  $lnkUpdate.Text = '正在检查 GitHub Releases…'
  $form.Refresh()
  try {
    $uri = "$base/update"
    if ($force) { $uri = "$base/update?force=1" }
    $r = Invoke-RestMethod -Uri $uri -Headers @{ 'X-MFL-Client' = $secret } -TimeoutSec 12 -ErrorAction Stop
    Show-UpdateState $r
  } catch {
    $lnkUpdate.Text = '检查更新失败：无法连接本机服务（点此打开 GitHub Releases 页面）'
    $lnkUpdate.Tag = $releasesPage
    $lnkUpdate.LinkColor = $amber
  } finally {
    $btnUpdate.Enabled = $true
  }
}

function Write-LocalConfig($payload, $token) {
  if (-not $cfg) { throw '无法读取本地 config.json，无法离线保存' }
  $cfg.gopeed_path = [string]$payload.gopeedPath
  $cfg.gopeed_auto_launch = [bool]$payload.gopeedAutoLaunch
  $cfg.gopeed_auto_exit = [bool]$payload.gopeedAutoExit
  $cfg.startup_toast = [bool]$payload.startupToast
  $cfg.download_dir = [string]$payload.downloadDir
  $cfg.gopeed_api_url = [string]$payload.gopeedApiUrl
  if ($token) { $cfg.api_token = [string]$token }
  $tmp = $configPath + '.tmp'
  $txt = ($cfg | ConvertTo-Json -Depth 6)
  [System.IO.File]::WriteAllText($tmp, $txt + [Environment]::NewLine, (New-Object System.Text.UTF8Encoding($false)))
  Move-Item -LiteralPath $tmp -Destination $configPath -Force
}

$view = Get-ServiceConfig
$online = $false
if ($view) { $online = $true }

if ($online) {
  $pathVal = [string]$view.gopeedPath
  $launchVal = [bool]$view.gopeedAutoLaunch
  $exitVal = [bool]$view.gopeedAutoExit
  $toastVal = [bool]$view.startupToast
  $dirVal = [string]$view.downloadDir
  $urlVal = [string]$view.gopeedApiUrl
  $tokConfigured = [bool]$view.apiTokenConfigured
  $resolved = [string]$view.gopeedResolved
  $ready = [bool]$view.ready
} else {
  $pathVal = ''
  $launchVal = $true
  $exitVal = $true
  $toastVal = $true
  $dirVal = ''
  $urlVal = 'http://127.0.0.1:9999'
  $tokConfigured = $false
  $resolved = ''
  $ready = $false
  if ($cfg) {
    if ($null -ne $cfg.gopeed_path) { $pathVal = [string]$cfg.gopeed_path }
    if ($null -ne $cfg.gopeed_auto_launch) { $launchVal = [bool]$cfg.gopeed_auto_launch }
    if ($null -ne $cfg.gopeed_auto_exit) { $exitVal = [bool]$cfg.gopeed_auto_exit }
    if ($null -ne $cfg.startup_toast) { $toastVal = [bool]$cfg.startup_toast }
    if ($null -ne $cfg.download_dir) { $dirVal = [string]$cfg.download_dir }
    if ($null -ne $cfg.gopeed_api_url) { $urlVal = [string]$cfg.gopeed_api_url }
    if ($cfg.api_token -and ([string]$cfg.api_token).Length -ge 8) { $tokConfigured = $true }
  }
}

$font = New-Object System.Drawing.Font('Microsoft YaHei UI', 9)
$fontBold = New-Object System.Drawing.Font('Microsoft YaHei UI', 9, [System.Drawing.FontStyle]::Bold)
$fontSmall = New-Object System.Drawing.Font('Microsoft YaHei UI', 8)
$gray = [System.Drawing.Color]::FromArgb(100, 106, 115)
$green = [System.Drawing.Color]::FromArgb(22, 128, 61)
$amber = [System.Drawing.Color]::FromArgb(180, 83, 9)

$form = New-Object System.Windows.Forms.Form
$form.Text = 'Mirror Fastlane 设置'
$form.StartPosition = 'CenterScreen'
$form.FormBorderStyle = 'FixedDialog'
$form.MaximizeBox = $false
$form.MinimizeBox = $false
$form.AutoScaleMode = 'None'
$form.ClientSize = New-Object System.Drawing.Size(660, 490)
$form.Font = $font

$lblStatus = New-Object System.Windows.Forms.Label
$lblStatus.Location = New-Object System.Drawing.Point(16, 12)
$lblStatus.Size = New-Object System.Drawing.Size(628, 22)
$lblStatus.Font = $fontBold
if ($online) {
  if ($resolved) { $gState = "Gopeed：$resolved" } else { $gState = '未找到 Gopeed（请填写路径或点「自动探测」）' }
  if ($ready) { $rState = '服务就绪' } else { $rState = '服务未就绪（请检查 Gopeed API 是否可用）' }
  $lblStatus.Text = "● 本机服务运行中（端口 $port）· $rState · $gState"
  $lblStatus.ForeColor = $green
} else {
  $lblStatus.Text = "● 本机服务未运行（端口 $port）：显示的是本地配置文件，保存后下次启动生效"
  $lblStatus.ForeColor = $amber
}
$form.Controls.Add($lblStatus)

$lblPath = New-Object System.Windows.Forms.Label
$lblPath.Text = 'Gopeed 程序路径'
$lblPath.Location = New-Object System.Drawing.Point(16, 47)
$lblPath.Size = New-Object System.Drawing.Size(130, 20)
$form.Controls.Add($lblPath)

$pathBox = New-Object System.Windows.Forms.TextBox
$pathBox.Text = $pathVal
$pathBox.Location = New-Object System.Drawing.Point(152, 43)
$pathBox.Size = New-Object System.Drawing.Size(348, 24)
$form.Controls.Add($pathBox)

$btnBrowse = New-Object System.Windows.Forms.Button
$btnBrowse.Text = '浏览…'
$btnBrowse.Location = New-Object System.Drawing.Point(508, 42)
$btnBrowse.Size = New-Object System.Drawing.Size(62, 26)
$form.Controls.Add($btnBrowse)

$btnProbe = New-Object System.Windows.Forms.Button
$btnProbe.Text = '自动探测'
$btnProbe.Location = New-Object System.Drawing.Point(576, 42)
$btnProbe.Size = New-Object System.Drawing.Size(68, 26)
$form.Controls.Add($btnProbe)

$lblPathHint = New-Object System.Windows.Forms.Label
$lblPathHint.Text = '留空 = 按注册表 gopeed: 协议与常见安装目录（含 scoop）自动查找'
$lblPathHint.Location = New-Object System.Drawing.Point(152, 70)
$lblPathHint.Size = New-Object System.Drawing.Size(492, 18)
$lblPathHint.Font = $fontSmall
$lblPathHint.ForeColor = $gray
$form.Controls.Add($lblPathHint)

$cbLaunch = New-Object System.Windows.Forms.CheckBox
$cbLaunch.Text = '自动拉起：点击下载时若 Gopeed 未运行，则以隐藏窗口启动它'
$cbLaunch.Checked = $launchVal
$cbLaunch.Location = New-Object System.Drawing.Point(152, 96)
$cbLaunch.Size = New-Object System.Drawing.Size(492, 22)
$form.Controls.Add($cbLaunch)

$cbExit = New-Object System.Windows.Forms.CheckBox
$cbExit.Text = '自动退出：下载任务全部结束后，结束由本服务拉起的 Gopeed'
$cbExit.Checked = $exitVal
$cbExit.Location = New-Object System.Drawing.Point(152, 126)
$cbExit.Size = New-Object System.Drawing.Size(492, 22)
$form.Controls.Add($cbExit)

$lblUrl = New-Object System.Windows.Forms.Label
$lblUrl.Text = 'Gopeed API 地址'
$lblUrl.Location = New-Object System.Drawing.Point(16, 173)
$lblUrl.Size = New-Object System.Drawing.Size(130, 20)
$form.Controls.Add($lblUrl)

$urlBox = New-Object System.Windows.Forms.TextBox
$urlBox.Text = $urlVal
$urlBox.Location = New-Object System.Drawing.Point(152, 169)
$urlBox.Size = New-Object System.Drawing.Size(220, 24)
$form.Controls.Add($urlBox)

$lblUrlHint = New-Object System.Windows.Forms.Label
$lblUrlHint.Text = '默认 9999；安装时已自动写入 Gopeed，无需手动开启 TCP API'
$lblUrlHint.Location = New-Object System.Drawing.Point(386, 172)
$lblUrlHint.Size = New-Object System.Drawing.Size(258, 32)
$lblUrlHint.Font = $fontSmall
$lblUrlHint.ForeColor = $gray
$form.Controls.Add($lblUrlHint)

$lblTok = New-Object System.Windows.Forms.Label
$lblTok.Text = 'Gopeed API 令牌'
$lblTok.Location = New-Object System.Drawing.Point(16, 209)
$lblTok.Size = New-Object System.Drawing.Size(130, 20)
$form.Controls.Add($lblTok)

$tokBox = New-Object System.Windows.Forms.TextBox
$tokBox.Location = New-Object System.Drawing.Point(152, 205)
$tokBox.Size = New-Object System.Drawing.Size(340, 24)
$tokBox.UseSystemPasswordChar = $true
$form.Controls.Add($tokBox)

$lblTokHint = New-Object System.Windows.Forms.Label
if ($tokConfigured) {
  $lblTokHint.Text = '已自动配置（留空表示不修改）；令牌只写不读'
} else {
  $lblTokHint.Text = '未配置：保存或重启服务时会自动生成并写入 Gopeed'
}
$lblTokHint.Location = New-Object System.Drawing.Point(152, 232)
$lblTokHint.Size = New-Object System.Drawing.Size(492, 18)
$lblTokHint.Font = $fontSmall
$lblTokHint.ForeColor = $gray
$form.Controls.Add($lblTokHint)

$lblDir = New-Object System.Windows.Forms.Label
$lblDir.Text = '下载目录'
$lblDir.Location = New-Object System.Drawing.Point(16, 265)
$lblDir.Size = New-Object System.Drawing.Size(130, 20)
$form.Controls.Add($lblDir)

$dirBox = New-Object System.Windows.Forms.TextBox
$dirBox.Text = $dirVal
$dirBox.Location = New-Object System.Drawing.Point(152, 261)
$dirBox.Size = New-Object System.Drawing.Size(348, 24)
$form.Controls.Add($dirBox)

$btnDir = New-Object System.Windows.Forms.Button
$btnDir.Text = '浏览…'
$btnDir.Location = New-Object System.Drawing.Point(508, 260)
$btnDir.Size = New-Object System.Drawing.Size(62, 26)
$form.Controls.Add($btnDir)

$lblDirHint = New-Object System.Windows.Forms.Label
$lblDirHint.Text = '校验完成文件时查找此目录；留空使用系统默认下载目录'
$lblDirHint.Location = New-Object System.Drawing.Point(152, 288)
$lblDirHint.Size = New-Object System.Drawing.Size(492, 18)
$lblDirHint.Font = $fontSmall
$lblDirHint.ForeColor = $gray
$form.Controls.Add($lblDirHint)

$cbToast = New-Object System.Windows.Forms.CheckBox
$cbToast.Text = '启动提示：双击 exe 时在屏幕右上角显示「已启动 / 已在运行」toast（取消勾选即关闭）'
$cbToast.Checked = $toastVal
$cbToast.Location = New-Object System.Drawing.Point(152, 320)
$cbToast.Size = New-Object System.Drawing.Size(492, 24)
$form.Controls.Add($cbToast)

$lblCfg = New-Object System.Windows.Forms.Label
$lblCfg.Text = "配置文件：$configPath`r`n此窗口与扩展设置页读写同一份 config.json；保存后立即生效，无需重启服务。"
$lblCfg.Location = New-Object System.Drawing.Point(16, 362)
$lblCfg.Size = New-Object System.Drawing.Size(628, 40)
$lblCfg.Font = $fontSmall
$lblCfg.ForeColor = $gray
$form.Controls.Add($lblCfg)

$btnUpdate = New-Object System.Windows.Forms.Button
$btnUpdate.Text = '检查更新'
$btnUpdate.Location = New-Object System.Drawing.Point(16, 404)
$btnUpdate.Size = New-Object System.Drawing.Size(88, 28)
$form.Controls.Add($btnUpdate)

$lnkUpdate = New-Object System.Windows.Forms.LinkLabel
$lnkUpdate.AutoSize = $false
$lnkUpdate.Location = New-Object System.Drawing.Point(112, 408)
$lnkUpdate.Size = New-Object System.Drawing.Size(532, 22)
$lnkUpdate.Font = $fontSmall
$lnkUpdate.Text = '启动后会自动检查 GitHub Releases 最新版本'
$lnkUpdate.Tag = $releasesPage
$form.Controls.Add($lnkUpdate)

$btnCopy = New-Object System.Windows.Forms.Button
$btnCopy.Text = '复制服务密钥'
$btnCopy.Location = New-Object System.Drawing.Point(16, 446)
$btnCopy.Size = New-Object System.Drawing.Size(118, 30)
$form.Controls.Add($btnCopy)

$btnSave = New-Object System.Windows.Forms.Button
$btnSave.Text = '保存'
$btnSave.Location = New-Object System.Drawing.Point(556, 446)
$btnSave.Size = New-Object System.Drawing.Size(88, 30)
$form.Controls.Add($btnSave)

$btnCancel = New-Object System.Windows.Forms.Button
$btnCancel.Text = '关闭'
$btnCancel.Location = New-Object System.Drawing.Point(460, 446)
$btnCancel.Size = New-Object System.Drawing.Size(88, 30)
$form.Controls.Add($btnCancel)

$form.AcceptButton = $btnSave
$form.CancelButton = $btnCancel

$btnBrowse.Add_Click({
  $dlg = New-Object System.Windows.Forms.OpenFileDialog
  $dlg.Title = '选择 gopeed.exe'
  $dlg.Filter = 'Gopeed (gopeed.exe)|gopeed.exe|可执行文件 (*.exe)|*.exe'
  $dlg.CheckFileExists = $true
  if ($pathBox.Text.Trim()) {
    try {
      $parent = Split-Path -Parent $pathBox.Text.Trim()
      if ($parent -and (Test-Path -LiteralPath $parent)) { $dlg.InitialDirectory = $parent }
    } catch { }
  }
  if ($dlg.ShowDialog() -eq 'OK') { $pathBox.Text = $dlg.FileName }
})

$btnProbe.Add_Click({
  $v = $null
  try {
    $v = Invoke-RestMethod -Uri "$base/config" -Headers @{ 'X-MFL-Client' = $secret } -TimeoutSec 3 -ErrorAction Stop
  } catch { $v = $null }
  if ($v -and $v.gopeedDetected) {
    $pathBox.Text = [string]$v.gopeedDetected
  } else {
    [void][System.Windows.Forms.MessageBox]::Show($form, "未自动发现 gopeed.exe。`r`n请安装 Gopeed，或点「浏览…」手动选择其可执行文件。", 'Mirror Fastlane', 'OK', 'Information')
  }
})

$btnDir.Add_Click({
  $fbd = New-Object System.Windows.Forms.FolderBrowserDialog
  $fbd.Description = '选择下载目录'
  $fbd.ShowNewFolderButton = $false
  if ($dirBox.Text.Trim() -and (Test-Path -LiteralPath $dirBox.Text.Trim())) { $fbd.SelectedPath = $dirBox.Text.Trim() }
  if ($fbd.ShowDialog() -eq 'OK') { $dirBox.Text = $fbd.SelectedPath }
})

$btnCancel.Add_Click({ $form.Close() })

$btnCopy.Add_Click({
  if (-not $secret) {
    [void][System.Windows.Forms.MessageBox]::Show($form, '尚未生成服务密钥；请先双击一次 release exe 完成初始化。', 'Mirror Fastlane', 'OK', 'Warning')
    return
  }
  try {
    [System.Windows.Forms.Clipboard]::SetText($secret)
    [void][System.Windows.Forms.MessageBox]::Show($form, '本机服务密钥已复制到剪贴板。', 'Mirror Fastlane', 'OK', 'Information')
  } catch {
    [void][System.Windows.Forms.MessageBox]::Show($form, ('复制失败：' + $_.Exception.Message), 'Mirror Fastlane', 'OK', 'Error')
  }
})

$btnSave.Add_Click({
  $payload = @{
    gopeedPath = $pathBox.Text.Trim()
    gopeedAutoLaunch = [bool]$cbLaunch.Checked
    gopeedAutoExit = [bool]$cbExit.Checked
    startupToast = [bool]$cbToast.Checked
    downloadDir = $dirBox.Text.Trim()
    gopeedApiUrl = $urlBox.Text.Trim()
  }
  $tok = $tokBox.Text.Trim()
  if ($tok) { $payload['apiToken'] = $tok }
  try {
    $json = $payload | ConvertTo-Json -Depth 4 -Compress
    $bytes = [System.Text.Encoding]::UTF8.GetBytes($json)
    $null = Invoke-RestMethod -Uri "$base/config" -Method Post -Headers @{ 'X-MFL-Client' = $secret } -ContentType 'application/json; charset=utf-8' -Body $bytes -TimeoutSec 5 -ErrorAction Stop
    [void][System.Windows.Forms.MessageBox]::Show($form, '已保存并立即生效。', 'Mirror Fastlane', 'OK', 'Information')
    $form.Close()
  } catch {
    $err = $_
    $httpErr = $false
    try { if ($err.Exception.Response) { $httpErr = $true } } catch { }
    if ($httpErr) {
      [void][System.Windows.Forms.MessageBox]::Show($form, ('保存失败：' + (Convert-ErrorText $err)), 'Mirror Fastlane', 'OK', 'Warning')
      return
    }
    try {
      Write-LocalConfig $payload $tok
      [void][System.Windows.Forms.MessageBox]::Show($form, '本机服务当前未运行，已写入 config.json；服务下次启动时生效。', 'Mirror Fastlane', 'OK', 'Information')
      $form.Close()
    } catch {
      [void][System.Windows.Forms.MessageBox]::Show($form, ('保存失败：' + $_.Exception.Message), 'Mirror Fastlane', 'OK', 'Error')
    }
  }
})

$btnUpdate.Add_Click({ Invoke-UpdateCheck $true })

$lnkUpdate.Add_Click({
  $url = $releasesPage
  if ($lnkUpdate.Tag) { $url = [string]$lnkUpdate.Tag }
  try { Start-Process $url } catch { }
})

$form.Add_Shown({ Invoke-UpdateCheck $false })

[void]$form.ShowDialog()
