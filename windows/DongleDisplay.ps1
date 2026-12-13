<#
 dongle-display for Windows 10/11 (Windows PowerShell 5.1, no extra dependencies)

 Dongle present  -> extend onto the external monitor   (DisplaySwitch.exe /extend)
 Dongle absent   -> built-in screen only               (DisplaySwitch.exe /internal)
 Toggle OFF      -> hands-off

 Usage: DongleDisplay.ps1 [run|status|enable|disable|toggle|apply]   (default: run = tray app)
#>
param([ValidateSet('run', 'status', 'enable', 'disable', 'toggle', 'apply')][string]$Cmd = 'run')

# ---- config ----------------------------------------------------------------
$VID = '3554'   # Compx VXE NordicMouse 1K Dongle
$PID_ = 'F58A'
$CfgDir = Join-Path $env:APPDATA 'DongleDisplay'
$Flag = Join-Path $CfgDir 'disabled'   # file exists => mechanism OFF
# -----------------------------------------------------------------------------

New-Item -ItemType Directory -Force -Path $CfgDir | Out-Null
Add-Type -AssemblyName System.Windows.Forms, System.Drawing

function Test-Enabled { -not (Test-Path $Flag) }
function Set-Enabled([bool]$on) {
    if ($on) { Remove-Item $Flag -ErrorAction SilentlyContinue } else { New-Item -ItemType File -Force -Path $Flag | Out-Null }
}
function Test-Dongle {
    $prefix = "USB\VID_${VID}&PID_${PID_}*"
    [bool](Get-PnpDevice -PresentOnly -ErrorAction SilentlyContinue | Where-Object { $_.InstanceId -like $prefix })
}
function Get-ScreenCount { [System.Windows.Forms.Screen]::AllScreens.Length }
function Invoke-DisplaySwitch([string]$mode) {
    Start-Process -FilePath "$env:SystemRoot\System32\DisplaySwitch.exe" -ArgumentList $mode -Wait -WindowStyle Hidden
}

# Idempotent: only switches when the current shape differs from the wanted one.
function Sync-Display {
    $present = Test-Dongle
    $n = Get-ScreenCount
    if ($present -and $n -lt 2) { Invoke-DisplaySwitch '/extend'; return 'extended (if an external is connected)' }
    if (-not $present -and $n -gt 1) { Invoke-DisplaySwitch '/internal'; return 'built-in only' }
    return 'none'
}

# ---- CLI modes (no tray) ----------------------------------------------------
switch ($Cmd) {
    'status' {
        'auto-extend : ' + $(if (Test-Enabled) { 'ON' } else { 'OFF' })
        "dongle ${VID}:${PID_} : " + $(if (Test-Dongle) { 'PRESENT' } else { 'absent' })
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
$poll.Add_Tick({ if ((Test-Enabled) -ne $script:lastEnabled) { Request-Reconcile } })
$poll.Start()

$miToggle.Add_Click({ Set-Enabled (-not (Test-Enabled)); Request-Reconcile })
$miApply.Add_Click({ Request-Reconcile })
$miQuit.Add_Click({ $tray.Visible = $false; $ctx.ExitThread() })
$tray.Add_MouseClick({ param($s, $e) if ($e.Button -eq 'Left') { Set-Enabled (-not (Test-Enabled)); Request-Reconcile } })

Invoke-Reconcile
[System.Windows.Forms.Application]::Run($ctx)
$tray.Dispose(); $mutex.ReleaseMutex()
