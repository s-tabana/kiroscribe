# 現在のユーザーの Chrome、Edge、Brave、Zen に、会議信号のホストを登録する。
# 管理者の権限は要らない。もう一度実行しても、同じファイルと同じ登録になる。
$ErrorActionPreference = "Stop"

$ExtensionId = "cpmmoclnjpoikamdegnghkpjaoodjofd"
$GeckoId = "kiroscribe-proto-meeting-signals@kiroscribe.invalid"
$HostName = "com.kiroscribe.proto.meeting_signals"
$SetupLock = "Local\KiroscribeProtoMeetingSignalsSetup"
$script:Temps = @()
$script:SetupMutex = $null
$script:SetupOwned = $false

$ChromiumParents = @(
  "Software\Google\Chrome\NativeMessagingHosts",
  "Software\Microsoft\Edge\NativeMessagingHosts",
  "Software\Chromium\NativeMessagingHosts"
)
$FirefoxParents = @(
  "Software\Mozilla\NativeMessagingHosts",
  "Software\Zen Team\NativeMessagingHosts"
)

function Add-Temp {
  param([string]$Path)
  $script:Temps += $Path
}

function Clear-Temps {
  foreach ($path in $script:Temps) {
    if ([System.IO.File]::Exists($path)) {
      try {
        [System.IO.File]::Delete($path)
      } catch {
        # 次の実行で同じ一時ファイルを上書きする。
      }
    }
  }
}

function Enter-SetupLock {
  $script:SetupMutex = New-Object System.Threading.Mutex($false, $SetupLock)
  try {
    $script:SetupOwned = $script:SetupMutex.WaitOne(60000)
  } catch [System.Threading.AbandonedMutexException] {
    $script:SetupOwned = $true
  }
  if (-not $script:SetupOwned) {
    throw "ほかの登録処理が実行中です。終わってから、もう一度実行してください。"
  }
}

function Exit-SetupLock {
  if ($script:SetupOwned -and $null -ne $script:SetupMutex) {
    try {
      $script:SetupMutex.ReleaseMutex() | Out-Null
    } catch {
      # すでに外れている。
    }
    $script:SetupOwned = $false
  }
  if ($null -ne $script:SetupMutex) {
    $script:SetupMutex.Dispose()
    $script:SetupMutex = $null
  }
}

function Install-Atomically {
  param([string]$Source, [string]$Destination)
  if ([System.IO.File]::Exists($Destination)) {
    [System.IO.File]::Replace($Source, $Destination, [NullString]::Value)
  } else {
    [System.IO.File]::Move($Source, $Destination)
  }
}

function Set-NativeHost {
  param([string]$Subkey, [string]$ManifestPath)
  $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey($Subkey)
  if ($null -eq $key) {
    throw "レジストリを書けませんでした。"
  }
  try {
    $key.SetValue("", $ManifestPath, [Microsoft.Win32.RegistryValueKind]::String)
  } finally {
    $key.Close()
  }
}

function Write-Utf8 {
  param([string]$Path, [string]$Text)
  $utf8 = New-Object System.Text.UTF8Encoding $false
  [System.IO.File]::WriteAllText($Path, $Text.Trim() + "`n", $utf8)
}

$failed = $false
try {
  if ($ExtensionId -notmatch "^[a-p]{32}$") {
    throw "拡張機能の ID の形が違います。"
  }
  if ($GeckoId -notmatch "^[A-Za-z0-9._+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}$") {
    throw "拡張機能の ID の形が違います。"
  }
  if ([string]::IsNullOrEmpty($env:LOCALAPPDATA)) {
    throw "LOCALAPPDATA がありません。"
  }

  Enter-SetupLock

  $root = Split-Path -Parent $PSScriptRoot
  $exeSrc = [System.IO.Path]::Combine($root, "bin", "kiroscribe-meeting-signals-host.exe")
  if (-not [System.IO.File]::Exists($exeSrc)) {
    throw "bin\kiroscribe-meeting-signals-host.exe がありません。"
  }
  $exeInfo = New-Object System.IO.FileInfo $exeSrc
  if ($exeInfo.Length -lt 1) {
    throw "ホストの実行ファイルが空です。"
  }

  $destDir = [System.IO.Path]::Combine($env:LOCALAPPDATA, "kiroscribe-proto")
  [System.IO.Directory]::CreateDirectory($destDir) | Out-Null
  $exeDst = [System.IO.Path]::Combine($destDir, "kiroscribe-meeting-signals-host.exe")
  $chromiumDst = [System.IO.Path]::Combine($destDir, ($HostName + ".json"))
  $firefoxDst = [System.IO.Path]::Combine($destDir, ($HostName + ".firefox.json"))
  $exeNew = $exeDst + ".new"
  $chromiumNew = $chromiumDst + ".new"
  $firefoxNew = $firefoxDst + ".new"
  Add-Temp $exeNew
  Add-Temp $chromiumNew
  Add-Temp $firefoxNew

  [System.IO.File]::Copy($exeSrc, $exeNew, $true)
  $exeJson = $exeDst.Replace("\", "\\").Replace('"', '\"')
  $description = "Kiroscribe の会議信号の試作。届いた出来事を signals.jsonl に追記する。"
  Write-Utf8 $chromiumNew @"
{
  "name": "$HostName",
  "description": "$description",
  "path": "$exeJson",
  "type": "stdio",
  "allowed_origins": [
    "chrome-extension://$ExtensionId/"
  ]
}
"@
  Write-Utf8 $firefoxNew @"
{
  "name": "$HostName",
  "description": "$description",
  "path": "$exeJson",
  "type": "stdio",
  "allowed_extensions": [
    "$GeckoId"
  ]
}
"@

  $utf8 = New-Object System.Text.UTF8Encoding $false
  $chromiumText = [System.IO.File]::ReadAllText($chromiumNew, $utf8)
  $firefoxText = [System.IO.File]::ReadAllText($firefoxNew, $utf8)
  if (-not $chromiumText.Contains("chrome-extension://$ExtensionId/")) {
    throw "マニフェストの内容が違います。"
  }
  if (-not $chromiumText.Contains($HostName)) {
    throw "マニフェストの内容が違います。"
  }
  if ($chromiumText.Contains("allowed_extensions")) {
    throw "マニフェストの内容が違います。"
  }
  if (-not $firefoxText.Contains($GeckoId)) {
    throw "マニフェストの内容が違います。"
  }
  if (-not $firefoxText.Contains($HostName)) {
    throw "マニフェストの内容が違います。"
  }
  if ($firefoxText.Contains("allowed_origins")) {
    throw "マニフェストの内容が違います。"
  }

  Install-Atomically $exeNew $exeDst
  Install-Atomically $chromiumNew $chromiumDst
  Install-Atomically $firefoxNew $firefoxDst
  foreach ($parent in $ChromiumParents) {
    Set-NativeHost ($parent + "\" + $HostName) $chromiumDst
  }
  foreach ($parent in $FirefoxParents) {
    Set-NativeHost ($parent + "\" + $HostName) $firefoxDst
  }
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  $failed = $true
} finally {
  Clear-Temps
  Exit-SetupLock
}

if ($failed) {
  exit 1
}

Write-Output "登録しました。"
exit 0
