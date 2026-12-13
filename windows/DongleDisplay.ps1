<#
 dongle-display for Windows 10/11 (Windows PowerShell 5.1, no extra dependencies)

 Dongle present  -> extend onto the external monitor   (DisplaySwitch.exe /extend)
 Dongle absent   -> built-in screen only               (DisplaySwitch.exe /internal)
 Toggle OFF      -> hands-off

 Dongle absent + "keep external" -> external screen only     (DisplaySwitch.exe /external)

 Usage: DongleDisplay.ps1 [run|settings|status|enable|disable|toggle|apply]   (default: run = tray app)
#>
param([ValidateSet('run', 'settings', 'status', 'enable', 'disable', 'toggle', 'apply')][string]$Cmd = 'run')

# ---- config (edit via the Settings window: `DongleDisplay.ps1 settings` or tray -> Settings) ----
$CfgDir = Join-Path $env:APPDATA 'DongleDisplay'
$Flag = Join-Path $CfgDir 'disabled'        # file exists => mechanism OFF
$CfgFile = Join-Path $CfgDir 'config.json'
# -----------------------------------------------------------------------------

New-Item -ItemType Directory -Force -Path $CfgDir | Out-Null
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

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

# Idempotent: only switches when the current shape differs from the wanted one.
#   dongle present -> /extend
#   dongle absent  -> /internal (keep built-in) or /external (keep external), per config
function Sync-Display {
    $c = Get-Cfg
    $present = Test-Dongle
    $n = Get-ScreenCount
    if ($present -and $n -lt 2) { Invoke-DisplaySwitch '/extend'; return 'extended (if an external is connected)' }
    if (-not $present -and $n -gt 1) {
        if ($c.keep_on -eq 'external') { Invoke-DisplaySwitch '/external'; return 'external only' }
        Invoke-DisplaySwitch '/internal'; return 'built-in only'
    }
    return 'none'
}

# Attached USB devices (hubs and interface children excluded): vendor, product, name
function Get-UsbDevices {
    $seen = @{}
    $list = @()
    foreach ($d in (Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue)) {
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

# Best-effort friendly names of the connected monitors (WMI), used only for labels
function Get-MonitorNames {
    try {
        Get-CimInstance -Namespace root\wmi -ClassName WmiMonitorID -ErrorAction Stop | ForEach-Object {
            $n = -join ($_.UserFriendlyName | Where-Object { $_ -ne 0 } | ForEach-Object { [char]$_ })
            if ($n) { $n }
        }
    } catch { @() }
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
    $rf.Text = 'Rescan USB devices'; $rf.Location = New-Object System.Drawing.Point(16, 184); $rf.Size = New-Object System.Drawing.Size(140, 26)
    $f.Controls.Add($rf)

    $script:devs = @()
    $fill = {
        param($checked)   # array of "VID:PID" strings that should be ticked
        $lb.Items.Clear(); $script:devs = @(Get-UsbDevices)
        foreach ($d in $c.dongles) {
            if (-not ($script:devs | Where-Object { $_.Vendor -eq $d.vendor -and $_.Product -eq $d.product })) {
                $script:devs += [pscustomobject]@{ Vendor = $d.vendor; Product = $d.product; Name = "$($d.name) (not connected)" }
            }
        }
        for ($i = 0; $i -lt $script:devs.Count; $i++) {
            $d = $script:devs[$i]
            $idx = $lb.Items.Add("$($d.Name)  [$($d.Vendor):$($d.Product)]")
            $lb.SetItemChecked($idx, ($checked -contains "$($d.Vendor):$($d.Product)"))
        }
    }
    & $fill @($c.dongles | ForEach-Object { "$($_.vendor):$($_.product)" })
    $rf.Add_Click({
        $now = @()
        for ($i = 0; $i -lt $script:devs.Count; $i++) { if ($lb.GetItemChecked($i)) { $now += "$($script:devs[$i].Vendor):$($script:devs[$i].Product)" } }
        & $fill $now
    })

    New-Lbl 'Screen kept ON when the dongles are unplugged' 222 $true
    New-Lbl 'The other screen is switched off. With a dongle plugged in, both are extended.' 242 $false
    $names = @(Get-MonitorNames)
    $extLabel = 'External monitor'
    if ($names.Count -gt 0) { $extLabel += ' (' + ($names -join ', ') + ')' }
    $mk = New-Object System.Windows.Forms.ComboBox
    $mk.DropDownStyle = 'DropDownList'; $mk.Location = New-Object System.Drawing.Point(16, 266); $mk.Size = New-Object System.Drawing.Size(428, 24)
    [void]$mk.Items.Add('Built-in display (laptop screen)')
    [void]$mk.Items.Add($extLabel)
    $mk.SelectedIndex = $(if ($c.keep_on -eq 'external') { 1 } else { 0 })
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
    $save.Add_Click({
        $picked = @()
        for ($i = 0; $i -lt $script:devs.Count; $i++) {
            if ($lb.GetItemChecked($i)) {
                $d = $script:devs[$i]
                $picked += [pscustomobject]@{ vendor = $d.Vendor; product = $d.Product; name = ($d.Name -replace ' \(not connected\)$', '') }
            }
        }
        if ($picked.Count -eq 0) { $st.Text = 'Tick at least one dongle.'; return }
        $c.dongles = $picked
        Save-Cfg ([ordered]@{ dongles = $picked; keep_on = $(if ($mk.SelectedIndex -eq 1) { 'external' } else { 'builtin' }) })
        Set-Enabled $cb.Checked
        $st.Text = 'Saved. The tray app applies it within a couple of seconds.'
    })
    [void]$f.ShowDialog()
}

# ---- CLI modes (no tray) ----------------------------------------------------
switch ($Cmd) {
    'settings' { Show-Settings; return }
    'status' {
        $c = Get-Cfg
        'auto-extend : ' + $(if (Test-Enabled) { 'ON' } else { 'OFF' })
        'dongles      : ' + (($c.dongles | ForEach-Object { "$($_.vendor):$($_.product) ($($_.name))" }) -join ', ') + ' -> ' + $(if (Test-Dongle) { 'PRESENT' } else { 'absent' })
        "keep on when unplugged: $($c.keep_on)"
        'active screens: ' + (Get-ScreenCount)
        return
    }
    'enable' { Set-Enabled $true; 'enabled (the running tray app picks it up within ~2s)'; return }
    'disable' { Set-Enabled $false; 'disabled: display left alone'; return }
    'toggle' { Set-Enabled (-not (Test-Enabled)); 'now ' + $(if (Test-Enabled) { 'ON' } else { 'OFF' }); return }
    'apply' { Sync-Display; return }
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
