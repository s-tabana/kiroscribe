# Pack46 の Windows 10 用ドライバを、E2E が想定する形にする。
# 16 チャンネルの出力を無効にし、ドライバのループバックを有効にし、
# 既定の出力を Speakers、既定の入力を CABLE Output にする。
# ランナーは捨てるので、無効にした端点とレジストリは戻さない。
# 装置そのものを止めたときは、失敗しても有効に戻す。

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

$script:Speakers = 'Speakers (VB-Audio Virtual Cable)'
$script:CableOutput = 'CABLE Output (VB-Audio Virtual Cable)'
$script:LoopKeys = @(
  @{ Path = 'HKLM:\SYSTEM\CurrentControlSet\Services\VB-Cable'; Label = 'Services\VB-Cable' }
  @{ Path = 'HKLM:\SOFTWARE\VB-Audio\Cable'; Label = 'Software\VB-Audio\Cable' }
)
$script:Roles = @(
  @{ Id = 0; Name = 'コンソール' }
  @{ Id = 1; Name = 'マルチメディア' }
  @{ Id = 2; Name = '通信' }
)

$csharp = @'
using System;
using System.Runtime.InteropServices;
using System.Text;

public static class KiroscribeCableAudio {
    public static string ListLines() {
        IMMDeviceEnumerator enumerator = (IMMDeviceEnumerator)new MMDeviceEnumeratorCom();
        IMMDeviceCollection collection;
        enumerator.EnumAudioEndpoints(2, 15, out collection);
        int count;
        collection.GetCount(out count);
        StringBuilder sb = new StringBuilder();
        for (int i = 0; i < count; i++) {
            try {
                IMMDevice device;
                collection.Item(i, out device);
                int flow;
                ((IMMEndpoint)device).GetDataFlow(out flow);
                IntPtr idPtr;
                device.GetId(out idPtr);
                if (idPtr == IntPtr.Zero) continue;
                string id = Marshal.PtrToStringUni(idPtr);
                Marshal.FreeCoTaskMem(idPtr);
                if (id == null || id.Length == 0) continue;
                int state;
                device.GetState(out state);
                int rate = 0;
                int bits = 0;
                int channels = 0;
                try {
                    Guid iid = new Guid("1CB9AD4C-DBFA-4c32-B178-C2F568A703B2");
                    IAudioClient client;
                    device.Activate(ref iid, 23, IntPtr.Zero, out client);
                    IntPtr fmt;
                    client.GetMixFormat(out fmt);
                    if (fmt != IntPtr.Zero) {
                        channels = Marshal.ReadInt16(fmt, 2);
                        rate = Marshal.ReadInt32(fmt, 4);
                        bits = Marshal.ReadInt16(fmt, 14);
                    int tag = Marshal.ReadInt16(fmt, 0) & 0xFFFF;
                    int extra = Marshal.ReadInt16(fmt, 16) & 0xFFFF;
                    if (tag == 0xFFFE && extra >= 2) {
                        int valid = Marshal.ReadInt16(fmt, 18) & 0xFFFF;
                        if (valid > 0) bits = valid;
                    }
                        Marshal.FreeCoTaskMem(fmt);
                    }
                } catch {
                    rate = 0;
                    bits = 0;
                    channels = 0;
                }
                sb.Append(FlowName(flow)).Append('\t');
                sb.Append(StateName(state)).Append('\t');
                sb.Append(id).Append('\t');
                sb.Append(rate.ToString()).Append('\t');
                sb.Append(bits.ToString()).Append('\t');
                sb.Append(channels.ToString()).Append('\n');
            } catch {
                continue;
            }
        }
        return sb.ToString();
    }

    public static string DefaultId(int flow, int role) {
        try {
            IMMDeviceEnumerator enumerator = (IMMDeviceEnumerator)new MMDeviceEnumeratorCom();
            IMMDevice device;
            enumerator.GetDefaultAudioEndpoint(flow, role, out device);
            IntPtr idPtr;
            device.GetId(out idPtr);
            if (idPtr == IntPtr.Zero) return "";
            string id = Marshal.PtrToStringUni(idPtr);
            Marshal.FreeCoTaskMem(idPtr);
            return id == null ? "" : id;
        } catch {
            return "";
        }
    }

    public static void SetDefaultAllRoles(string id) {
        IPolicyConfig policy = (IPolicyConfig)new PolicyConfigClient();
        policy.SetDefaultEndpoint(id, 0);
        policy.SetDefaultEndpoint(id, 1);
        policy.SetDefaultEndpoint(id, 2);
    }

    static string FlowName(int flow) {
        if (flow == 0) return "render";
        if (flow == 1) return "capture";
        return flow.ToString();
    }

    static string StateName(int state) {
        if (state == 1) return "Active";
        if (state == 2) return "Disabled";
        if (state == 4) return "NotPresent";
        if (state == 8) return "Unplugged";
        return state.ToString();
    }
}

[ComImport, Guid("BCDE0395-E52F-467C-8E3D-C4579291692E")]
class MMDeviceEnumeratorCom {}

[ComImport, Guid("870af99c-171d-4f9e-af0d-e63df40c2bc9")]
class PolicyConfigClient {}

[ComImport, Guid("A95664D2-9614-4F35-A746-DE8DB63617E6"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceEnumerator {
    void EnumAudioEndpoints(int dataFlow, uint stateMask, out IMMDeviceCollection devices);
    void GetDefaultAudioEndpoint(int dataFlow, int role, out IMMDevice device);
}

[ComImport, Guid("0BD7A1BE-7A1A-44DB-8397-CC5392387B5E"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDeviceCollection {
    void GetCount(out int count);
    void Item(int index, out IMMDevice device);
}

[ComImport, Guid("D666063F-1587-4E43-81F1-B948E807363F"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMDevice {
    void Activate(ref Guid iid, uint clsCtx, IntPtr activationParams, out IAudioClient client);
    void OpenPropertyStore(uint access, out IntPtr store);
    void GetId(out IntPtr id);
    void GetState(out int state);
}

[ComImport, Guid("1BE09788-6894-4089-8586-9A2A6C265AC5"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IMMEndpoint {
    void GetDataFlow(out int flow);
}

[ComImport, Guid("1CB9AD4C-DBFA-4c32-B178-C2F568A703B2"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IAudioClient {
    void Unused1();
    void Unused2();
    void Unused3();
    void Unused4();
    void Unused5();
    void GetMixFormat(out IntPtr format);
}

[ComImport, Guid("F8679F50-850A-41CF-9C72-430F290290C8"), InterfaceType(ComInterfaceType.InterfaceIsIUnknown)]
interface IPolicyConfig {
    void Unused1();
    void Unused2();
    void Unused3();
    void Unused4();
    void Unused5();
    void Unused6();
    void Unused7();
    void Unused8();
    void Unused9();
    void Unused10();
    void SetDefaultEndpoint([MarshalAs(UnmanagedType.LPWStr)] string id, int role);
}
'@

Add-Type -TypeDefinition $csharp -Language CSharp

function Get-LoopValue($path) {
  if (-not (Test-Path $path)) { return $null }
  $item = Get-ItemProperty -Path $path -Name VBAudioCableWDM_LoopBack -ErrorAction SilentlyContinue
  if ($null -eq $item -or $null -eq $item.VBAudioCableWDM_LoopBack) { return $null }
  return [int]$item.VBAudioCableWDM_LoopBack
}

function Set-LoopBack {
  $changed = $false
  foreach ($key in $script:LoopKeys) {
    $before = Get-LoopValue $key.Path
    $shown = if ($null -eq $before) { '無い' } else { "$before" }
    if ($before -ne 1) { $changed = $true }
    if (-not (Test-Path $key.Path)) { New-Item -Path $key.Path -Force | Out-Null }
    New-ItemProperty -Path $key.Path -Name VBAudioCableWDM_LoopBack -PropertyType DWord -Value 1 -Force | Out-Null
    Write-Host "VBAudioCableWDM_LoopBack $($key.Label): $shown -> 1"
  }
  return $changed
}

function Get-CableMedia {
  @(Get-PnpDevice -Class MEDIA -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -like '*VB-Audio Virtual Cable*' })
}

function Restart-CableDriver {
  $ids = @((Get-CableMedia).InstanceId | Where-Object { $_ })
  if ($ids.Count -eq 0) { throw '仮想ケーブルの装置が見つかりません' }
  $broughtBack = $false
  try {
    foreach ($id in $ids) {
      Disable-PnpDevice -InstanceId $id -Confirm:$false | Out-Null
      Write-Host "ドライバを止めるため無効にしました: $id"
    }
    foreach ($id in $ids) {
      Enable-PnpDevice -InstanceId $id -Confirm:$false | Out-Null
      Write-Host "ドライバを読み直すため有効にしました: $id"
    }
    $broughtBack = $true
  } catch {
    throw "仮想ケーブルのドライバを読み直せませんでした: $($_.Exception.Message)"
  } finally {
    if (-not $broughtBack) {
      foreach ($id in $ids) {
        Enable-PnpDevice -InstanceId $id -Confirm:$false -ErrorAction Continue | Out-Null
        Write-Host "失敗したので装置を有効に戻しました: $id"
      }
    }
  }
}

function Disable-Cable16 {
  $extra = @(Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue |
    Where-Object { $_.FriendlyName -like 'CABLE In 16 Ch*' -and $_.Status -eq 'OK' })
  foreach ($d in $extra) {
    Disable-PnpDevice -InstanceId $d.InstanceId -Confirm:$false | Out-Null
    Write-Host "無効にしました: $($d.FriendlyName)"
  }
  return $extra.Count
}

function Restart-AudioServices {
  foreach ($svc in 'AudioEndpointBuilder', 'AudioSrv') {
    Restart-Service -Name $svc -Force
    Write-Host "再起動しました: $svc"
  }
}

function Get-ActiveEndpointNames {
  Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue |
    Where-Object { $_.Status -eq 'OK' } |
    ForEach-Object { $_.FriendlyName }
}

function Test-CableReady {
  $names = @(Get-ActiveEndpointNames)
  Write-Host ($names -join ', ')
  $has16 = @($names | Where-Object { $_ -like 'CABLE In 16 Ch*' }).Count -gt 0
  $hasSpeakers = @($names | Where-Object { $_ -eq $script:Speakers }).Count -gt 0
  $hasOutput = @($names | Where-Object { $_ -eq $script:CableOutput }).Count -gt 0
  return ((-not $has16) -and $hasSpeakers -and $hasOutput)
}

function Wait-CableShape {
  for ($i = 0; $i -lt 10; $i++) {
    Start-Sleep -Seconds 2
    if (Test-CableReady) { return $true }
  }
  return $false
}

function Get-NameMap {
  $map = @{}
  Get-PnpDevice -Class AudioEndpoint -ErrorAction SilentlyContinue | ForEach-Object {
    if ($_.InstanceId -match '\{0\.0\.[01]\.00000000\}\.\{[0-9a-fA-F-]+\}') {
      $map[$Matches[0].ToUpperInvariant()] = $_.FriendlyName
    }
  }
  , $map
}

function Get-EndpointRows {
  try {
    $lines = [KiroscribeCableAudio]::ListLines()
  } catch {
    throw "音声装置の一覧を読めませんでした: $($_.Exception.Message)"
  }
  $map = Get-NameMap
  $rows = @()
  foreach ($line in ($lines -split "`n")) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $p = $line.Split("`t")
    if ($p.Count -lt 6) { continue }
    $name = $map[$p[2].ToUpperInvariant()]
    if (-not $name) { $name = '' }
    $rows += [pscustomobject]@{
      Flow     = $p[0]
      State    = $p[1]
      Id       = $p[2]
      Rate     = [int]$p[3]
      Bits     = [int]$p[4]
      Channels = [int]$p[5]
      Name     = $name
    }
  }
  return $rows
}

function Write-EndpointReport {
  Write-Host '--- 端点と音声形式 ---'
  foreach ($row in @(Get-EndpointRows)) {
    $name = if ($row.Name) { $row.Name } else { '(名前なし)' }
    Write-Host "$($row.Flow) $($row.State) $name $($row.Rate)Hz $($row.Bits)bit $($row.Channels)ch $($row.Id)"
  }
}

function Write-DefaultReport {
  $rows = @(Get-EndpointRows)
  Write-Host '--- 既定の入出力 ---'
  foreach ($flow in @(
    @{ Code = 0; Label = '出力' }
    @{ Code = 1; Label = '入力' }
  )) {
    foreach ($role in $script:Roles) {
      $id = [KiroscribeCableAudio]::DefaultId($flow.Code, $role.Id)
      $row = $rows | Where-Object { $_.Id -and $id -and $_.Id.ToUpperInvariant() -eq $id.ToUpperInvariant() } | Select-Object -First 1
      if ($row) {
        $name = if ($row.Name) { $row.Name } else { $row.Id }
        Write-Host "既定の$($flow.Label) $($role.Name): $name $($row.Rate)Hz $($row.Bits)bit $($row.Channels)ch"
      } else {
        $shown = if ($id) { $id } else { '無い' }
        Write-Host "既定の$($flow.Label) $($role.Name): $shown"
      }
    }
  }
}

function Set-RoleDefaults {
  $rows = @(Get-EndpointRows)
  foreach ($pair in @(
    @{ Flow = 'render'; Name = $script:Speakers }
    @{ Flow = 'capture'; Name = $script:CableOutput }
  )) {
    $row = $rows | Where-Object { $_.Flow -eq $pair.Flow -and $_.State -eq 'Active' -and $_.Name -eq $pair.Name } | Select-Object -First 1
    if (-not $row) { continue }
    try {
      [KiroscribeCableAudio]::SetDefaultAllRoles($row.Id)
    } catch {
      throw "既定の装置を設定できませんでした（$($row.Name)）: $($_.Exception.Message)"
    }
    Write-Host "既定にしました: $($row.Name)"
  }
}

function Collect-Problems {
  $names = @(Get-ActiveEndpointNames)
  if (@($names | Where-Object { $_ -like 'CABLE In 16 Ch*' }).Count -gt 0) {
    '16 チャンネルの出力が有効'
  }
  if (@($names | Where-Object { $_ -eq $script:Speakers }).Count -eq 0) {
    "$script:Speakers が有効でない"
  }
  if (@($names | Where-Object { $_ -eq $script:CableOutput }).Count -eq 0) {
    "$script:CableOutput が有効でない"
  }
  $rows = @(Get-EndpointRows)
  foreach ($flow in @(
    @{ Code = 0; Label = '出力'; Expected = $script:Speakers }
    @{ Code = 1; Label = '入力'; Expected = $script:CableOutput }
  )) {
    foreach ($role in $script:Roles) {
      $id = [KiroscribeCableAudio]::DefaultId($flow.Code, $role.Id)
      $row = $rows | Where-Object { $_.Id -and $id -and $_.Id.ToUpperInvariant() -eq $id.ToUpperInvariant() } | Select-Object -First 1
      $actual = if ($row -and $row.Name) { $row.Name } elseif ($id) { $id } else { '無い' }
      if ($actual -ne $flow.Expected) {
        "既定の$($flow.Label)（$($role.Name)）が $($flow.Expected) ではない（実際: $actual）"
      }
    }
  }
  foreach ($key in $script:LoopKeys) {
    $value = Get-LoopValue $key.Path
    $shown = if ($null -eq $value) { '無い' } else { "$value" }
    if ($value -ne 1) {
      "$($key.Label) の VBAudioCableWDM_LoopBack が 1 ではない（実際: $shown）"
    }
  }
}

$changedLoop = Set-LoopBack
if ($changedLoop) { Restart-CableDriver }
$disabled16 = Disable-Cable16
if ($changedLoop -or $disabled16 -gt 0) {
  Restart-AudioServices
  Wait-CableShape | Out-Null
}
$problems = @('音声装置をまだ確認していません')
for ($i = 0; $i -lt 5; $i++) {
  try {
    Set-RoleDefaults
    $problems = @(Collect-Problems)
  } catch {
    $problems = @("音声装置を確認できませんでした: $($_.Exception.Message)")
  }
  if ($problems.Count -eq 0) { break }
  if ($i -lt 4) { Start-Sleep -Seconds 1 }
}
try { Write-EndpointReport } catch { Write-Host "端点の一覧を出せませんでした: $($_.Exception.Message)" }
try { Write-DefaultReport } catch { Write-Host "既定の入出力を出せませんでした: $($_.Exception.Message)" }
if ($problems.Count -gt 0) {
  throw "仮想ケーブルがテストの形になりませんでした: $($problems -join '、')"
}
Write-Host '仮想ケーブルはテストの形です'
