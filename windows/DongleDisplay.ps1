<#
 dongle-display for Windows 10/11 (Windows PowerShell 5.1, no extra dependencies)

 Dongle present  -> extend onto the external monitor   (DisplaySwitch.exe /extend)
 Dongle absent   -> built-in screen only               (DisplaySwitch.exe /internal)
 Toggle OFF      -> hands-off

 Dongle absent + "keep external" -> external screen only     (DisplaySwitch.exe /external)

 Usage: DongleDisplay.ps1 [run|settings|status|enable|disable|toggle|apply|extend]   (default: run = tray app)
#>
param([ValidateSet('run', 'settings', 'status', 'enable', 'disable', 'toggle', 'apply', 'extend')][string]$Cmd = 'run')

# ---- config (edit via the Settings window: `DongleDisplay.ps1 settings` or tray -> Settings) ----
$CfgDir = Join-Path $env:APPDATA 'DongleDisplay'
$Flag = Join-Path $CfgDir 'disabled'        # file exists => mechanism OFF
$CfgFile = Join-Path $CfgDir 'config.json'
# -----------------------------------------------------------------------------

New-Item -ItemType Directory -Force -Path $CfgDir | Out-Null
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

# Win32 display helper: list monitors individually and keep just one of them on.
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;

public class MonInfo
{
    public string Output;     // \\.\DISPLAY2
    public string MonitorId;  // MONITOR\GSM5B09\{guid}\0007 (stable key stored in config)
    public string Name;       // driver string, often "Generic PnP Monitor"
    public bool Attached;     // currently part of the desktop
    public bool Primary;
}

public static class DispTool
{
    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct DISPLAY_DEVICE
    {
        public int cb;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string DeviceName;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceString;
        public int StateFlags;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceID;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 128)] public string DeviceKey;
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    struct DEVMODE
    {
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmDeviceName;
        public ushort dmSpecVersion, dmDriverVersion, dmSize, dmDriverExtra;
        public uint dmFields;
        public int dmPositionX, dmPositionY;
        public uint dmDisplayOrientation, dmDisplayFixedOutput;
        public short dmColor, dmDuplex, dmYResolution, dmTTOption, dmCollate;
        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 32)] public string dmFormName;
        public ushort dmLogPixels;
        public uint dmBitsPerPel, dmPelsWidth, dmPelsHeight, dmDisplayFlags, dmDisplayFrequency;
        public uint dmICMMethod, dmICMIntent, dmMediaType, dmDitherType, dmReserved1, dmReserved2, dmPanningWidth, dmPanningHeight;
    }

    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern bool EnumDisplayDevices(string lpDevice, uint iDevNum, ref DISPLAY_DEVICE lpDisplayDevice, uint dwFlags);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern bool EnumDisplaySettings(string deviceName, int modeNum, ref DEVMODE devMode);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int ChangeDisplaySettingsEx(string lpszDeviceName, ref DEVMODE lpDevMode, IntPtr hwnd, uint dwflags, IntPtr lParam);
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    static extern int ChangeDisplaySettingsEx(string lpszDeviceName, IntPtr lpDevMode, IntPtr hwnd, uint dwflags, IntPtr lParam);

    const uint CDS_UPDATEREGISTRY = 0x1, CDS_SET_PRIMARY = 0x10, CDS_NORESET = 0x10000000;
    const uint DM_POSITION = 0x20, DM_PELSWIDTH = 0x80000, DM_PELSHEIGHT = 0x100000;

    // Every output that currently has a monitor connected (attached to the desktop or not).
    public static List<MonInfo> List()
    {
        var res = new List<MonInfo>();
        for (uint i = 0; ; i++)
        {
            var dd = new DISPLAY_DEVICE();
            dd.cb = Marshal.SizeOf(dd);
            if (!EnumDisplayDevices(null, i, ref dd, 0)) break;
            if ((dd.StateFlags & 0x8) != 0) continue;  // mirroring pseudo-driver
            var mon = new DISPLAY_DEVICE();
            mon.cb = Marshal.SizeOf(mon);
            if (!EnumDisplayDevices(dd.DeviceName, 0, ref mon, 0)) continue;  // nothing plugged in
            var m = new MonInfo();
            m.Output = dd.DeviceName;
            m.MonitorId = mon.DeviceID;
            m.Name = mon.DeviceString;
            m.Attached = (dd.StateFlags & 0x1) != 0;
            m.Primary = (dd.StateFlags & 0x4) != 0;
            res.Add(m);
        }
        return res;
    }

    const uint DM_BITSPERPEL = 0x40000, DM_DISPLAYFREQUENCY = 0x400000;

    // Filled by KeepOnly: the layout BEFORE it changed anything (output|x|y|w|h|hz|bpp|primary;...)
    public static string LastSnapshot = "";

    static string Snap(List<MonInfo> all)
    {
        var sb = new System.Text.StringBuilder();
        foreach (var m in all)
        {
            if (!m.Attached) continue;
            var d = new DEVMODE();
            d.dmSize = (ushort)Marshal.SizeOf(typeof(DEVMODE));
            if (!EnumDisplaySettings(m.Output, -1, ref d)) continue;
            sb.AppendFormat("{0}|{1}|{2}|{3}|{4}|{5}|{6}|{7};", m.Output, d.dmPositionX, d.dmPositionY,
                d.dmPelsWidth, d.dmPelsHeight, d.dmDisplayFrequency, d.dmBitsPerPel, m.Primary ? 1 : 0);
        }
        return sb.ToString();
    }

    // Put every output back exactly as the snapshot says (original positions, modes, main display).
    public static string Restore(string snap)
    {
        var items = new List<string[]>();
        foreach (var part in snap.Split(new char[] { ';' }, StringSplitOptions.RemoveEmptyEntries)) items.Add(part.Split('|'));
        if (items.Count == 0) return "empty snapshot";
        items.Sort(delegate (string[] a, string[] b) { return string.Compare(b[7], a[7]); });  // main display first
        foreach (var it in items)
        {
            var dm = new DEVMODE();
            dm.dmSize = (ushort)Marshal.SizeOf(typeof(DEVMODE));
            dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT | DM_DISPLAYFREQUENCY | DM_BITSPERPEL;
            dm.dmPositionX = int.Parse(it[1]); dm.dmPositionY = int.Parse(it[2]);
            dm.dmPelsWidth = uint.Parse(it[3]); dm.dmPelsHeight = uint.Parse(it[4]);
            dm.dmDisplayFrequency = uint.Parse(it[5]); dm.dmBitsPerPel = uint.Parse(it[6]);
            uint flags = CDS_UPDATEREGISTRY | CDS_NORESET;
            if (it[7] == "1") flags |= CDS_SET_PRIMARY;
            int r = ChangeDisplaySettingsEx(it[0], ref dm, IntPtr.Zero, flags, IntPtr.Zero);
            if (r != 0) return "restore " + it[0] + " failed (" + r + ")";
        }
        int a2 = ChangeDisplaySettingsEx(null, IntPtr.Zero, IntPtr.Zero, 0, IntPtr.Zero);
        return a2 == 0 ? "ok" : "apply failed (" + a2 + ")";
    }

    // --- exact topology capture/restore (CCD API): what Windows itself uses to remember layouts ---
    [DllImport("user32.dll")]
    static extern int GetDisplayConfigBufferSizes(uint flags, out uint numPath, out uint numMode);
    [DllImport("user32.dll")]
    static extern int QueryDisplayConfig(uint flags, ref uint numPath, byte[] paths, ref uint numMode, byte[] modes, IntPtr topologyId);
    [DllImport("user32.dll")]
    static extern int SetDisplayConfig(uint numPath, byte[] paths, uint numMode, byte[] modes, uint flags);
    const int PATH_SIZE = 72, MODE_SIZE = 64;  // sizeof(DISPLAYCONFIG_PATH_INFO / _MODE_INFO)

    public static string LastTopology = "";

    public static string CaptureTopology()
    {
        uint np, nm;
        if (GetDisplayConfigBufferSizes(0x2, out np, out nm) != 0) return "";  // QDC_ONLY_ACTIVE_PATHS
        var paths = new byte[np * PATH_SIZE];
        var modes = new byte[nm * MODE_SIZE];
        if (QueryDisplayConfig(0x2, ref np, paths, ref nm, modes, IntPtr.Zero) != 0) return "";
        return np + ":" + nm + ":" + Convert.ToBase64String(paths, 0, (int)np * PATH_SIZE) + ":" + Convert.ToBase64String(modes, 0, (int)nm * MODE_SIZE);
    }

    public static string ApplyTopology(string s)
    {
        var p = s.Split(':');
        if (p.Length != 4) return "bad topology data";
        uint np = uint.Parse(p[0]), nm = uint.Parse(p[1]);
        var paths = Convert.FromBase64String(p[2]);
        var modes = Convert.FromBase64String(p[3]);
        // SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE | SDC_ALLOW_CHANGES
        int r = SetDisplayConfig(np, paths, nm, modes, 0x80 | 0x20 | 0x200 | 0x400);
        return r == 0 ? "ok" : "SetDisplayConfig failed (" + r + ")";
    }

    // Make `keeper` the main display at (0,0) and detach every other attached output.
    public static string KeepOnly(string keeper)
    {
        var all = List();
        LastSnapshot = Snap(all);
        LastTopology = CaptureTopology();
        var dm = new DEVMODE();
        dm.dmSize = (ushort)Marshal.SizeOf(typeof(DEVMODE));
        if (!EnumDisplaySettings(keeper, -1, ref dm)) return "cannot read mode of " + keeper;
        dm.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;
        dm.dmPositionX = 0; dm.dmPositionY = 0;
        int r = ChangeDisplaySettingsEx(keeper, ref dm, IntPtr.Zero, CDS_SET_PRIMARY | CDS_UPDATEREGISTRY | CDS_NORESET, IntPtr.Zero);
        if (r != 0) return "set primary failed (" + r + ")";
        foreach (var m in all)
        {
            if (!m.Attached || m.Output == keeper) continue;
            var off = new DEVMODE();
            off.dmSize = (ushort)Marshal.SizeOf(typeof(DEVMODE));
            off.dmFields = DM_POSITION | DM_PELSWIDTH | DM_PELSHEIGHT;  // 0x0 at (0,0) == detach
            r = ChangeDisplaySettingsEx(m.Output, ref off, IntPtr.Zero, CDS_UPDATEREGISTRY | CDS_NORESET, IntPtr.Zero);
            if (r != 0) return "detach " + m.Output + " failed (" + r + ")";
        }
        r = ChangeDisplaySettingsEx(null, IntPtr.Zero, IntPtr.Zero, 0, IntPtr.Zero);  // apply the batch
        return r == 0 ? "ok" : "apply failed (" + r + ")";
    }
}
'@

function Get-Cfg {
    # defaults: the VXE dongle, built-in screen stays on when everything is unplugged
    $c = [ordered]@{
        dongles = @([pscustomobject]@{ vendor = '3554'; product = 'F58A'; name = 'Compx VXE NordicMouse 1K Dongle' })
        keep_on = 'builtin'
    }
    if (Test-Path $CfgFile) {
        try {
            $j = Get-Content $CfgFile -Raw | ConvertFrom-Json
            if ($j.dongles) {
                $c.dongles = @($j.dongles | ForEach-Object { [pscustomobject]@{ vendor = [string]$_.vendor; product = [string]$_.product; name = [string]$_.name } })
            } elseif ($j.vendor) {  # old single-dongle config
                $c.dongles = @([pscustomobject]@{ vendor = [string]$j.vendor; product = [string]$j.product; name = [string]$j.dongle_name })
            }
            if ($j.keep_on) { $c.keep_on = [string]$j.keep_on }
        } catch { }
    }
    return $c
}
function Save-Cfg($c) { $c | ConvertTo-Json -Depth 4 | Set-Content -Path $CfgFile -Encoding UTF8 }

function Test-Enabled { -not (Test-Path $Flag) }
function Set-Enabled([bool]$on) {
    if ($on) { Remove-Item $Flag -ErrorAction SilentlyContinue } else { New-Item -ItemType File -Force -Path $Flag | Out-Null }
}
function Test-Dongle {
    # True if ANY configured dongle is attached
    $c = Get-Cfg
    $ids = @(Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | ForEach-Object { $_.InstanceId })
    foreach ($d in $c.dongles) {
        $prefix = "USB\VID_$($d.vendor)&PID_$($d.product)*"
        if ($ids | Where-Object { $_ -like $prefix }) { return $true }
    }
    return $false
}
function Get-ScreenCount { [System.Windows.Forms.Screen]::AllScreens.Length }
function Invoke-DisplaySwitch([string]$mode) {
    Start-Process -FilePath "$env:SystemRoot\System32\DisplaySwitch.exe" -ArgumentList $mode -Wait -WindowStyle Hidden
}

# Connected monitors, individually, with friendly names where WMI knows them
function Get-Monitors {
    param([switch]$NoNames)   # skip the slow WMI name lookup when only Attached/Primary matter
    $friendly = @{}
    if (-not $NoNames) { try {
        Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorID -ErrorAction Stop | ForEach-Object {
            $n = -join ($_.UserFriendlyName | Where-Object { $_ -ne 0 } | ForEach-Object { [char]$_ })
            $code = ($_.InstanceName -split '\\')[1]
            if ($n -and $code -and -not $friendly.ContainsKey($code)) { $friendly[$code] = $n }
        }
    } catch { } }
    $list = @()
    foreach ($m in [DispTool]::List()) {
        $code = ($m.MonitorId -split '\\')[1]
        $name = if ($code -and $friendly.ContainsKey($code)) { $friendly[$code] } else { $m.Name }
        $label = "$name  ($($m.Output -replace '^\\\\\.\\', ''))"
        if ($m.Primary) { $label += '  - main display' }
        $list += [pscustomobject]@{ Key = $m.MonitorId; Output = $m.Output; Label = $label; Attached = $m.Attached; Primary = $m.Primary }
    }
    return $list
}

$SnapFile = Join-Path $CfgDir 'layout.snap'   # layout saved right before a monitor was switched off

function Write-Log([string]$msg) {
    try {
        $log = Join-Path $CfgDir 'log.txt'
        if ((Test-Path $log) -and (Get-Item $log).Length -gt 200KB) { Remove-Item $log -ErrorAction SilentlyContinue }
        Add-Content -Path $log -Value ("{0}  {1}" -f (Get-Date -Format 'yyyy-MM-dd HH:mm:ss'), $msg)
    } catch { }
}

# Bring every monitor back. A detached monitor can vanish from the enumeration, so do NOT rely on
# "attached < connected": use the saved layout if we have one (exact topology first, then per-output
# modes), else fall back to /extend.
function Invoke-Extend([int]$attachedCount, [int]$connectedCount, [switch]$Force) {
    if (Test-Path $SnapFile) {
        $lines = @(Get-Content $SnapFile)
        $dev = if ($lines.Count -gt 0) { $lines[0] } else { '' }
        $ccd = if ($lines.Count -gt 1) { $lines[1] } else { '' }
        Remove-Item $SnapFile -ErrorAction SilentlyContinue
        $how = ''
        if ($ccd) {
            $r = [DispTool]::ApplyTopology($ccd)
            Write-Log "restore via topology: $r"
            if ($r -eq 'ok') { return 'extended (layout restored)' }
            $how = "topology: $r; "
        }
        if ($dev) {
            $r = [DispTool]::Restore($dev)
            Write-Log "restore via per-output modes: $r"
            if ($r -eq 'ok') { return 'extended (layout restored)' }
            $how += "modes: $r; "
        }
        Invoke-DisplaySwitch '/extend'
        Write-Log "restore failed ($how) -> /extend"
        return "extended via /extend ($how)"
    }
    # no snapshot (e.g. isolated by an older version): /extend if a monitor looks missing, but not more than every 30s
    if ($Force -or $attachedCount -lt $connectedCount -or $attachedCount -le 1) {
        if (-not $Force -and $script:lastExtend -and ((Get-Date) - $script:lastExtend).TotalSeconds -lt 30) { return 'none' }
        $script:lastExtend = Get-Date
        Invoke-DisplaySwitch '/extend'
        Write-Log 'no snapshot -> /extend'
        return 'extended'
    }
    return 'none'
}

# Idempotent: only changes the display when the current shape differs from the wanted one.
#   any dongle present -> extend onto every connected monitor
#   all unplugged      -> only the monitor picked in Settings (keep_on) stays on
function Sync-Display {
    $c = Get-Cfg
    $present = Test-Dongle
    $mons = @(Get-Monitors -NoNames)
    if ($mons.Count -eq 0) { return 'none' }   # enumeration failed: never touch anything
    $attached = @($mons | Where-Object { $_.Attached })

    if ($present) { return Invoke-Extend $attached.Count $mons.Count }

    # old configs from before per-monitor selection: 'builtin' / 'external'
    if ($c.keep_on -eq 'builtin' -or $c.keep_on -eq 'external') {
        if ($attached.Count -gt 1) {
            if ($c.keep_on -eq 'external') { Invoke-DisplaySwitch '/external'; return 'second screen only' }
            Invoke-DisplaySwitch '/internal'; return 'main screen only'
        }
        return 'none'
    }

    $keeper = $mons | Where-Object { $_.Key -eq $c.keep_on } | Select-Object -First 1
    if (-not $keeper) { $keeper = $mons | Where-Object { $_.Primary } | Select-Object -First 1 }  # picked monitor gone: keep the main one
    if (-not $keeper) { $keeper = $mons[0] }
    if (-not $keeper.Attached) {  # currently off: bring everything back first, then isolate it
        Invoke-DisplaySwitch '/extend'; Start-Sleep -Seconds 3
        $mons = @(Get-Monitors -NoNames)
        $keeper = $mons | Where-Object { $_.Key -eq $keeper.Key } | Select-Object -First 1
        if (-not $keeper) { return 'none' }
        $attached = @($mons | Where-Object { $_.Attached })
    }
    $others = @($attached | Where-Object { $_.Output -ne $keeper.Output })
    if ($others.Count -eq 0) { return 'none' }
    $r = [DispTool]::KeepOnly($keeper.Output)
    if ($r -ne 'ok') { return "failed: $r" }
    if (-not (Test-Path $SnapFile) -and [DispTool]::LastSnapshot) {
        @([DispTool]::LastSnapshot, [DispTool]::LastTopology) | Set-Content -Path $SnapFile -Encoding ASCII
        Write-Log "isolated $($keeper.Output); saved layout: $([DispTool]::LastSnapshot)"
    }
    return "only: $($keeper.Label)"
}

# Attached USB devices (hubs and interface children excluded): vendor, product, name
function Get-UsbDevices {
    $seen = @{}
    $list = @()
    foreach ($d in (Get-PnpDevice -PresentOnly -Class USB -ErrorAction SilentlyContinue)) {
        if ($d.InstanceId -notmatch '^USB\\VID_([0-9A-F]{4})&PID_([0-9A-F]{4})\\') { continue }
        $v = $Matches[1]; $p = $Matches[2]
        if ($seen.ContainsKey("$v$p")) { continue }
        $name = $null
        try { $name = (Get-PnpDeviceProperty -InstanceId $d.InstanceId -KeyName 'DEVPKEY_Device_BusReportedDeviceDesc' -ErrorAction Stop).Data } catch { }
        if (-not $name) { $name = $d.FriendlyName }
        if (-not $name) { $name = 'USB device' }
        if ($name -match 'Hub') { continue }
        $seen["$v$p"] = $true
        $list += [pscustomobject]@{ Vendor = $v; Product = $p; Name = [string]$name }
    }
    return $list
}

function Show-Settings {
    $c = Get-Cfg
    $f = New-Object System.Windows.Forms.Form
    $f.Text = 'jankyKVM settings'; $f.StartPosition = 'CenterScreen'
    $f.FormBorderStyle = 'FixedDialog'; $f.MaximizeBox = $false; $f.MinimizeBox = $false
    $f.ClientSize = New-Object System.Drawing.Size(460, 410)
    $f.Font = New-Object System.Drawing.Font('Segoe UI', 9)

    function New-Lbl($text, $y, $bold) {
        $l = New-Object System.Windows.Forms.Label
        $l.Text = $text; $l.Location = New-Object System.Drawing.Point(16, $y)
        $l.Size = New-Object System.Drawing.Size(428, 18)
        if ($bold) { $l.Font = New-Object System.Drawing.Font('Segoe UI', 9, [System.Drawing.FontStyle]::Bold) }
        else { $l.ForeColor = [System.Drawing.Color]::DimGray }
        $f.Controls.Add($l)
    }
    New-Lbl 'Trigger dongles' 14 $true
    New-Lbl 'Tick one or more. When ANY ticked device is plugged in, the displays are extended.' 34 $false
    $lb = New-Object System.Windows.Forms.CheckedListBox
    $lb.CheckOnClick = $true; $lb.Location = New-Object System.Drawing.Point(16, 58); $lb.Size = New-Object System.Drawing.Size(428, 120)
    $f.Controls.Add($lb)
    $rf = New-Object System.Windows.Forms.Button
    $rf.Text = 'Rescan devices'; $rf.Location = New-Object System.Drawing.Point(16, 184); $rf.Size = New-Object System.Drawing.Size(140, 26)
    $f.Controls.Add($rf)

    New-Lbl 'Screen kept ON when the dongles are unplugged' 222 $true
    New-Lbl 'The other monitors are switched off. With a dongle plugged in, all are extended.' 242 $false
    $mk = New-Object System.Windows.Forms.ComboBox
    $mk.DropDownStyle = 'DropDownList'; $mk.Location = New-Object System.Drawing.Point(16, 266); $mk.Size = New-Object System.Drawing.Size(428, 24)
    $f.Controls.Add($mk)

    $cb = New-Object System.Windows.Forms.CheckBox
    $cb.Text = 'Automatic switching enabled'; $cb.Checked = (Test-Enabled)
    $cb.Location = New-Object System.Drawing.Point(16, 310); $cb.Size = New-Object System.Drawing.Size(428, 22)
    $f.Controls.Add($cb)

    $st = New-Object System.Windows.Forms.Label
    $st.Location = New-Object System.Drawing.Point(16, 346); $st.Size = New-Object System.Drawing.Size(428, 18)
    $f.Controls.Add($st)

    $save = New-Object System.Windows.Forms.Button
    $save.Text = 'Save'; $save.Location = New-Object System.Drawing.Point(288, 372); $save.Size = New-Object System.Drawing.Size(75, 28)
    $close = New-Object System.Windows.Forms.Button
    $close.Text = 'Close'; $close.Location = New-Object System.Drawing.Point(369, 372); $close.Size = New-Object System.Drawing.Size(75, 28)
    $f.Controls.Add($save); $f.Controls.Add($close)
    $f.AcceptButton = $save; $f.CancelButton = $close
    $close.Add_Click({ $f.Close() })

    $script:devs = @(); $script:mons = @()
    $script:scanning = $false
    $script:pendChecked = @($c.dongles | ForEach-Object { "$($_.vendor):$($_.product)" })
    $script:pendKey = $c.keep_on

    # Fill both lists from a finished scan
    $populate = {
        param($data)
        $lb.Items.Clear(); $script:devs = @($data.usb)
        foreach ($d in $c.dongles) {   # configured but unplugged: keep it visible
            if (-not ($script:devs | Where-Object { $_.Vendor -eq $d.vendor -and $_.Product -eq $d.product })) {
                $script:devs += [pscustomobject]@{ Vendor = $d.vendor; Product = $d.product; Name = "$($d.name) (not connected)" }
            }
        }
        for ($i = 0; $i -lt $script:devs.Count; $i++) {
            $d = $script:devs[$i]
            $idx = $lb.Items.Add("$($d.Name)  [$($d.Vendor):$($d.Product)]")
            $lb.SetItemChecked($idx, ($script:pendChecked -contains "$($d.Vendor):$($d.Product)"))
        }
        $mk.Items.Clear(); $script:mons = @($data.mons)
        $sel = -1
        for ($i = 0; $i -lt $script:mons.Count; $i++) {
            [void]$mk.Items.Add($script:mons[$i].Label)
            if ($script:mons[$i].Key -eq $script:pendKey) { $sel = $i }
        }
        if ($sel -lt 0) { for ($i = 0; $i -lt $script:mons.Count; $i++) { if ($script:mons[$i].Primary) { $sel = $i } } }  # default: main display
        if ($mk.Items.Count -gt 0) { $mk.SelectedIndex = [Math]::Max(0, $sel) }
    }

    # The scans (PnP + WMI) take seconds: run them in a background runspace so the window opens instantly.
    $scanTimer = New-Object System.Windows.Forms.Timer
    $scanTimer.Interval = 150
    $scanTimer.Add_Tick({
        if (-not $script:h.IsCompleted) { return }
        $scanTimer.Stop()
        try { $res = @($script:ps.EndInvoke($script:h)); & $populate $res[0]; $st.Text = '' }
        catch { $st.Text = "Scan failed: $($_.Exception.Message)" }
        $script:ps.Dispose(); $script:scanning = $false; $rf.Enabled = $true; $save.Enabled = $true
    })
    $startScan = {
        if ($script:scanning) { return }
        $script:scanning = $true; $rf.Enabled = $false; $save.Enabled = $false; $st.Text = 'Scanning devices and monitors...'
        $defs = "function Get-UsbDevices {`n$((Get-Item function:Get-UsbDevices).Definition)`n}`nfunction Get-Monitors {`n$((Get-Item function:Get-Monitors).Definition)`n}`n"
        $script:ps = [powershell]::Create()
        [void]$script:ps.AddScript($defs + '@{ usb = @(Get-UsbDevices); mons = @(Get-Monitors) }')
        $script:h = $script:ps.BeginInvoke()
        $scanTimer.Start()
    }
    $rf.Add_Click({
        $now = @()
        for ($i = 0; $i -lt $script:devs.Count; $i++) { if ($lb.GetItemChecked($i)) { $now += "$($script:devs[$i].Vendor):$($script:devs[$i].Product)" } }
        if ($now.Count -gt 0) { $script:pendChecked = $now }
        if ($mk.SelectedIndex -ge 0 -and $mk.SelectedIndex -lt $script:mons.Count) { $script:pendKey = $script:mons[$mk.SelectedIndex].Key }
        & $startScan
    })

    $save.Add_Click({
        $picked = @()
        for ($i = 0; $i -lt $script:devs.Count; $i++) {
            if ($lb.GetItemChecked($i)) {
                $d = $script:devs[$i]
                $picked += [pscustomobject]@{ vendor = $d.Vendor; product = $d.Product; name = ($d.Name -replace ' \(not connected\)$', '') }
            }
        }
        if ($picked.Count -eq 0) { $st.Text = 'Tick at least one dongle.'; return }
        $keep = if ($mk.SelectedIndex -ge 0 -and $mk.SelectedIndex -lt $script:mons.Count) { $script:mons[$mk.SelectedIndex].Key } else { $c.keep_on }
        $c.dongles = $picked
        Save-Cfg ([ordered]@{ dongles = $picked; keep_on = $keep })
        Set-Enabled $cb.Checked
        $st.Text = 'Saved. The tray app applies it within a couple of seconds.'
    })

    $f.Add_Shown({ & $startScan })   # window is already on screen when the scan starts
    [void]$f.ShowDialog()
    $scanTimer.Stop()
}

# ---- CLI modes (no tray) ----------------------------------------------------
switch ($Cmd) {
    'settings' { Show-Settings; return }
    'status' {
        $c = Get-Cfg
        'auto-extend : ' + $(if (Test-Enabled) { 'ON' } else { 'OFF' })
        'dongles      : ' + (($c.dongles | ForEach-Object { "$($_.vendor):$($_.product) ($($_.name))" }) -join ', ') + ' -> ' + $(if (Test-Dongle) { 'PRESENT' } else { 'absent' })
        "keep on when unplugged: $($c.keep_on)"
        'monitors     :'
        Get-Monitors | ForEach-Object { '  ' + $(if ($_.Attached) { '[on] ' } else { '[off]' }) + ' ' + $_.Label + $(if ($_.Key -eq $c.keep_on) { '   <- kept on when unplugged' }) }
        return
    }
    'enable' { Set-Enabled $true; 'enabled (the running tray app picks it up within ~2s)'; return }
    'disable' { Set-Enabled $false; 'disabled: display left alone'; return }
    'toggle' { Set-Enabled (-not (Test-Enabled)); 'now ' + $(if (Test-Enabled) { 'ON' } else { 'OFF' }); return }
    'apply' { Sync-Display; return }
    'extend' { Invoke-Extend 0 0 -Force; return }   # manual: bring all monitors back right now
}

# ---- tray app ---------------------------------------------------------------
$created = $false
$mutex = New-Object System.Threading.Mutex($true, 'Local\DongleDisplayTray', [ref]$created)
if (-not $created) { Write-Host 'already running'; return }

Add-Type -ReferencedAssemblies System.Windows.Forms -TypeDefinition @'
using System;
using System.Windows.Forms;
public class DeviceWatcher : NativeWindow
{
    public Action OnChange;
    public DeviceWatcher() { CreateHandle(new CreateParams()); }
    protected override void WndProc(ref Message m)
    {
        // WM_DEVICECHANGE (USB/devnode changes, incl. HDMI) and WM_DISPLAYCHANGE (monitor changes)
        if ((m.Msg == 0x0219 || m.Msg == 0x007E) && OnChange != null) OnChange();
        base.WndProc(ref m);
    }
}
'@

function New-TrayIcon([bool]$joined) {
    $bmp = New-Object System.Drawing.Bitmap 16, 16
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $pen = New-Object System.Drawing.Pen ([System.Drawing.Color]::White), 2
    if ($joined) {
        $g.DrawRectangle($pen, 1, 3, 6, 9); $g.DrawRectangle($pen, 8, 3, 6, 9)
    } else {
        $g.DrawRectangle($pen, 2, 3, 12, 9)
        $g.DrawLine($pen, 5, 14, 11, 14)
    }
    $g.Dispose(); $pen.Dispose()
    $h = $bmp.GetHicon()
    $ico = [System.Drawing.Icon]::FromHandle($h)
    return $ico
}

$ctx = New-Object System.Windows.Forms.ApplicationContext
$tray = New-Object System.Windows.Forms.NotifyIcon
$tray.Visible = $true
$menu = New-Object System.Windows.Forms.ContextMenuStrip
$miToggle = $menu.Items.Add('toggle')
$miApply = $menu.Items.Add('Apply now')
$miInfo = $menu.Items.Add('...'); $miInfo.Enabled = $false
$miSettings = $menu.Items.Add('Settings...')
$miQuit = $menu.Items.Add('Quit')
$tray.ContextMenuStrip = $menu

$script:lastEnabled = $null
function Update-Tray {
    $on = Test-Enabled
    $script:lastEnabled = $on
    $tray.Icon = New-TrayIcon $on
    $text = if ($on) { 'Dongle display: ON (auto)' } else { 'Dongle display: OFF (manual)' }
    $tray.Text = $text
    $miToggle.Text = if ($on) { [string][char]0x2714 + ' Auto-extend with dongle: ON' } else { [string][char]0x2716 + ' Auto-extend with dongle: OFF' }
    $miApply.Enabled = $on
}

function Invoke-Reconcile {
    Update-Tray
    if (-not (Test-Enabled)) { $miInfo.Text = 'paused'; return }
    try {
        $r = Sync-Display
        if ($r -ne 'none') { Write-Log "sync: $r" }
        $miInfo.Text = "dongle: $(if (Test-Dongle) {'yes'} else {'no'}) | screens: $(Get-ScreenCount)"
        if ($r -ne 'none') {
            $tray.BalloonTipTitle = 'Dongle display'; $tray.BalloonTipText = $r; $tray.ShowBalloonTip(2000)
        }
    } catch { $miInfo.Text = "error: $($_.Exception.Message)" }
}

# Debounce: device events come in bursts; also guards against our own display change re-triggering us.
$debounce = New-Object System.Windows.Forms.Timer
$debounce.Interval = 1500
$debounce.Add_Tick({ $debounce.Stop(); Invoke-Reconcile })
function Request-Reconcile { $debounce.Stop(); $debounce.Start() }

$watcher = New-Object DeviceWatcher
$watcher.OnChange = [Action]{ Request-Reconcile }

# Pick up CLI enable/disable made from another process
$poll = New-Object System.Windows.Forms.Timer
$poll.Interval = 2000
$script:cfgStamp = if (Test-Path $CfgFile) { (Get-Item $CfgFile).LastWriteTimeUtc } else { $null }
$poll.Add_Tick({
    $stamp = if (Test-Path $CfgFile) { (Get-Item $CfgFile).LastWriteTimeUtc } else { $null }
    if ($stamp -ne $script:cfgStamp) { $script:cfgStamp = $stamp; Request-Reconcile }  # settings changed
    elseif ((Test-Enabled) -ne $script:lastEnabled) { Request-Reconcile }
})
$script:settingsOpen = $false
$miSettings.Add_Click({
    if ($script:settingsOpen) { return }
    $script:settingsOpen = $true
    try { Show-Settings } finally { $script:settingsOpen = $false }
})
$poll.Start()

$miToggle.Add_Click({ Set-Enabled (-not (Test-Enabled)); Request-Reconcile })
$miApply.Add_Click({ Request-Reconcile })
$miQuit.Add_Click({ $tray.Visible = $false; $ctx.ExitThread() })
$tray.Add_MouseClick({ param($s, $e) if ($e.Button -eq 'Left') { Set-Enabled (-not (Test-Enabled)); Request-Reconcile } })

Invoke-Reconcile
[System.Windows.Forms.Application]::Run($ctx)
$tray.Dispose(); $mutex.ReleaseMutex()
