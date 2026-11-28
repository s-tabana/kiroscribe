# signals.jsonl を時刻の昇順で表示する。
# ホストと同じミューテックスを、読んでいる間だけ持つ。
$ErrorActionPreference = "Stop"

$LockName = "Local\KiroscribeProtoMeetingSignals"

if ([string]::IsNullOrEmpty($env:LOCALAPPDATA)) {
  [Console]::Error.WriteLine("LOCALAPPDATA がありません。")
  exit 1
}

$path = [System.IO.Path]::Combine($env:LOCALAPPDATA, "kiroscribe-proto", "signals.jsonl")
if (-not [System.IO.File]::Exists($path)) {
  Write-Output "記録はありません。"
  exit 0
}

$mutex = New-Object System.Threading.Mutex($false, $LockName)
$owned = $false
$lockFailed = $false
$bytes = $null
try {
  try {
    $owned = $mutex.WaitOne(30000)
  } catch {
    $exception = $_.Exception
    $abandoned = $exception -is [System.Threading.AbandonedMutexException]
    if (-not $abandoned -and $null -ne $exception.InnerException) {
      $abandoned = $exception.InnerException -is [System.Threading.AbandonedMutexException]
    }
    if ($abandoned) {
      # 前のプロセスがロックを持ったまま終わっている。このプロセスが持っている。
      $owned = $true
    } else {
      throw
    }
  }
  if (-not $owned) {
    $lockFailed = $true
  } else {
  $stream = New-Object System.IO.FileStream(
    $path,
    [System.IO.FileMode]::Open,
    [System.IO.FileAccess]::Read,
    [System.IO.FileShare]::ReadWrite
  )
  try {
    $memory = New-Object System.IO.MemoryStream
    $stream.CopyTo($memory)
    $bytes = $memory.ToArray()
    $memory.Dispose()
  } finally {
    $stream.Dispose()
  }
  }
} finally {
  if ($owned) {
    $mutex.ReleaseMutex() | Out-Null
  }
  $mutex.Dispose()
}

if ($lockFailed) {
  [Console]::Error.WriteLine("記録のロックを取れませんでした。")
  exit 1
}

if ($null -eq $bytes -or $bytes.Length -eq 0) {
  Write-Output "記録はありません。"
  exit 0
}

$utf8 = New-Object System.Text.UTF8Encoding $false
$text = $utf8.GetString($bytes)
if ($text.Length -gt 0 -and [int]$text[0] -eq 0xFEFF) {
  $text = $text.Substring(1)
}
$text = $text.Replace("`r", "")
if (-not $text.EndsWith("`n")) {
  $index = $text.LastIndexOf("`n")
  if ($index -lt 0) {
    Write-Output "記録はありません。"
    exit 0
  }
  $text = $text.Substring(0, $index + 1)
}

$rows = @()
$skipped = 0
$order = 0
foreach ($line in $text.Split("`n")) {
  if ([string]::IsNullOrEmpty($line)) {
    continue
  }
  try {
    $item = $line | ConvertFrom-Json
  } catch {
    $skipped += 1
    continue
  }
  $kind = [string]$item.kind
  $hostName = [string]$item.host
  $time = [string]$item.time
  $tabText = [string]$item.tabId
  if ($kind -notmatch "^[a-z0-9-]{1,64}$") {
    $skipped += 1
    continue
  }
  if ($time -notmatch "^[0-9]{4}-[0-9]{2}-[0-9]{2}T[0-9]{2}:[0-9]{2}:[0-9]{2}\.[0-9]{3}Z$") {
    $skipped += 1
    continue
  }
  if ([string]::IsNullOrEmpty($hostName) -or $hostName -match "[\r\n\s/\\?#@]" -or $tabText -notmatch "^[0-9]{1,10}$") {
    $skipped += 1
    continue
  }
  $rows += [pscustomobject]@{
    Time = $time
    TabId = $tabText
    Host = $hostName
    Kind = $kind
    Index = $order
  }
  $order += 1
}

if ($rows.Count -eq 0) {
  Write-Output "記録はありません。"
} else {
  $sorted = $rows | Sort-Object @{ Expression = "Time" }, @{ Expression = "Index" }
  foreach ($row in $sorted) {
    Write-Output ("{0}  tab={1}  {2}  {3}" -f $row.Time, $row.TabId, $row.Host, $row.Kind)
  }
}
if ($skipped -gt 0) {
  Write-Output ("読み飛ばした行: " + $skipped)
}
exit 0
