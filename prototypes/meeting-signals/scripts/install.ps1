# 現在のユーザーの Chrome と Edge に、会議信号のホストを登録する。
# 管理者の権限は要らない。もう一度実行しても、同じファイルと同じ登録になる。
$ErrorActionPreference = "Stop"

$ExtensionId = "cpmmoclnjpoikamdegnghkpjaoodjofd"
$HostName = "com.kiroscribe.proto.meeting_signals"
$script:Temps = @()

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

$failed = $false
try {
  if ($ExtensionId -notmatch "^[a-p]{32}$") {
    throw "拡張機能の ID の形が違います。"
  }
  if ([string]::IsNullOrEmpty($env:LOCALAPPDATA)) {
    throw "LOCALAPPDATA がありません。"
  }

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
  $manifestDst = [System.IO.Path]::Combine($destDir, ($HostName + ".json"))
  $exeNew = $exeDst + ".new"
  $manifestNew = $manifestDst + ".new"
  Add-Temp $exeNew
  Add-Temp $manifestNew

  [System.IO.File]::Copy($exeSrc, $exeNew, $true)
  $exeJson = $exeDst.Replace("\", "\\").Replace('"', '\"')
  $manifest = @"
{
  "name": "$HostName",
  "description": "Kiroscribe の会議信号の試作。届いた出来事を signals.jsonl に追記する。",
  "path": "$exeJson",
  "type": "stdio",
  "allowed_origins": [
    "chrome-extension://$ExtensionId/"
  ]
}
"@
  $utf8 = New-Object System.Text.UTF8Encoding $false
  [System.IO.File]::WriteAllText($manifestNew, $manifest.Trim() + "`n", $utf8)
  $written = [System.IO.File]::ReadAllText($manifestNew, $utf8)
  if (-not $written.Contains("chrome-extension://$ExtensionId/")) {
    throw "マニフェストの内容が違います。"
  }
  if (-not $written.Contains($HostName)) {
    throw "マニフェストの内容が違います。"
  }

  Install-Atomically $exeNew $exeDst
  Install-Atomically $manifestNew $manifestDst
  Set-NativeHost ("Software\Google\Chrome\NativeMessagingHosts\" + $HostName) $manifestDst
  Set-NativeHost ("Software\Microsoft\Edge\NativeMessagingHosts\" + $HostName) $manifestDst
} catch {
  [Console]::Error.WriteLine($_.Exception.Message)
  $failed = $true
} finally {
  Clear-Temps
}

if ($failed) {
  exit 1
}

Write-Output "登録しました。"
exit 0
