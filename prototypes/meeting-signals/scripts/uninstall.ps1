# 現在のユーザーの Chrome と Edge から、会議信号のホストを外す。
# signals.jsonl は残す。もう一度実行しても、同じ結果になる。
$ErrorActionPreference = "Stop"

$HostName = "com.kiroscribe.proto.meeting_signals"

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

if ([string]::IsNullOrEmpty($env:LOCALAPPDATA)) {
  [Console]::Error.WriteLine("LOCALAPPDATA がありません。")
  exit 1
}

Remove-NativeHost "Software\Google\Chrome\NativeMessagingHosts" $HostName
Remove-NativeHost "Software\Microsoft\Edge\NativeMessagingHosts" $HostName

$destDir = [System.IO.Path]::Combine($env:LOCALAPPDATA, "kiroscribe-proto")
$exeDst = [System.IO.Path]::Combine($destDir, "kiroscribe-meeting-signals-host.exe")
$manifestDst = [System.IO.Path]::Combine($destDir, ($HostName + ".json"))
$busy = $false
foreach ($path in @($exeDst, $manifestDst, ($exeDst + ".new"), ($manifestDst + ".new"))) {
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

if ($busy) {
  [Console]::Error.WriteLine("ファイルが使用中です。Chrome と Edge を閉じて、もう一度実行してください。")
  exit 1
}

Write-Output "登録を外しました。"
$signals = [System.IO.Path]::Combine($destDir, "signals.jsonl")
if ([System.IO.File]::Exists($signals)) {
  Write-Output "signals.jsonl は残しています。"
}
exit 0
