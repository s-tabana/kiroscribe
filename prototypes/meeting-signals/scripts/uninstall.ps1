# 現在のユーザーの Chrome、Edge、Brave、Zen から、会議信号のホストを外す。
# signals.jsonl は残す。もう一度実行しても、同じ結果になる。
$ErrorActionPreference = "Stop"

$HostName = "com.kiroscribe.proto.meeting_signals"
$SetupLock = "Local\KiroscribeProtoMeetingSignalsSetup"
$script:SetupMutex = $null
$script:SetupOwned = $false

$Parents = @(
  "Software\Google\Chrome\NativeMessagingHosts",
  "Software\Microsoft\Edge\NativeMessagingHosts",
  "Software\Chromium\NativeMessagingHosts",
  "Software\Mozilla\NativeMessagingHosts",
  "Software\Zen Team\NativeMessagingHosts"
)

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

function Remove-NativeHost {
  param([string]$Parent, [string]$Name)
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($Parent, $true)
  if ($null -eq $key) {
    return
  }
  try {
    $child = $key.OpenSubKey($Name)
    if ($null -eq $child) {
      return
    }
    $child.Close()
    $key.DeleteSubKeyTree($Name)
  } finally {
    $key.Close()
  }
}

function Remove-EmptyRegistryKey {
  param([string]$Path)
  $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($Path, $true)
  if ($null -eq $key) {
    return
  }
  $empty = $false
  try {
    $empty = ($key.SubKeyCount -eq 0 -and $key.ValueCount -eq 0)
  } finally {
    $key.Close()
  }
  if (-not $empty) {
    return
  }
  $slash = $Path.LastIndexOf("\")
  if ($slash -lt 1) {
    return
  }
  $parentPath = $Path.Substring(0, $slash)
  $name = $Path.Substring($slash + 1)
  $parent = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey($parentPath, $true)
  if ($null -eq $parent) {
    return
  }
  try {
    $parent.DeleteSubKey($name)
  } finally {
    $parent.Close()
  }
}

if ([string]::IsNullOrEmpty($env:LOCALAPPDATA)) {
  [Console]::Error.WriteLine("LOCALAPPDATA がありません。")
  exit 1
}

$failed = $false
$busy = $false
try {
  Enter-SetupLock

  foreach ($parent in $Parents) {
    try {
      Remove-NativeHost $parent $HostName
    } catch {
      [Console]::Error.WriteLine($_.Exception.Message)
      $failed = $true
    }
    try {
      Remove-EmptyRegistryKey $parent
    } catch {
      # ほかのホストが残っていれば、親は消さない。
    }
  }
  try {
    Remove-EmptyRegistryKey "Software\Zen Team"
  } catch {
    # ほかの値が入っていれば残す。
  }

  $destDir = [System.IO.Path]::Combine($env:LOCALAPPDATA, "kiroscribe-proto")
  $exeDst = [System.IO.Path]::Combine($destDir, "kiroscribe-meeting-signals-host.exe")
  $chromiumDst = [System.IO.Path]::Combine($destDir, ($HostName + ".json"))
  $firefoxDst = [System.IO.Path]::Combine($destDir, ($HostName + ".firefox.json"))
  foreach ($path in @(
    $exeDst,
    $chromiumDst,
    $firefoxDst,
    ($exeDst + ".new"),
    ($chromiumDst + ".new"),
    ($firefoxDst + ".new")
  )) {
    if (-not [System.IO.File]::Exists($path)) {
      continue
    }
    try {
      [System.IO.File]::Delete($path)
    } catch {
      $busy = $true
    }
  }

  if ([System.IO.Directory]::Exists($destDir)) {
    $left = [System.IO.Directory]::GetFileSystemEntries($destDir)
    if ($left.Length -eq 0) {
      try {
        [System.IO.Directory]::Delete($destDir)
      } catch {
        # ディレクトリが使用中でも、登録は外れている。
      }
    }
  }
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  $failed = $true
} finally {
  Exit-SetupLock
}

if ($busy) {
  [Console]::Error.WriteLine("ファイルが使用中です。Chrome、Edge、Brave、Zen を閉じて、もう一度実行してください。")
  exit 1
}
if ($failed) {
  exit 1
}

Write-Output "登録を外しました。"
$signals = [System.IO.Path]::Combine($env:LOCALAPPDATA, "kiroscribe-proto", "signals.jsonl")
if ([System.IO.File]::Exists($signals)) {
  Write-Output "signals.jsonl は残しています。"
}
exit 0
