# Per-user install, no admin needed: copies the script and drops a Startup shortcut.
# Run from PowerShell:  powershell -ExecutionPolicy Bypass -File .\install.ps1
$ErrorActionPreference = 'Stop'
$dest = Join-Path $env:LOCALAPPDATA 'DongleDisplay'
New-Item -ItemType Directory -Force -Path $dest | Out-Null
Copy-Item (Join-Path $PSScriptRoot 'DongleDisplay.ps1') $dest -Force
$script = Join-Path $dest 'DongleDisplay.ps1'

$lnk = Join-Path ([Environment]::GetFolderPath('Startup')) 'DongleDisplay.lnk'
$sh = New-Object -ComObject WScript.Shell
$s = $sh.CreateShortcut($lnk)
$s.TargetPath = "$env:SystemRoot\System32\WindowsPowerShell\v1.0\powershell.exe"
$s.Arguments = "-NoProfile -STA -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$script`" run"
$s.WorkingDirectory = $dest
$s.WindowStyle = 7
$s.Save()

Start-Process powershell.exe -ArgumentList "-NoProfile -STA -WindowStyle Hidden -ExecutionPolicy Bypass -File `"$script`" run" -WindowStyle Hidden
Write-Host "installed to $dest; starts at logon. Tray icon may be under the ^ overflow arrow."
Write-Host "CLI: powershell -File `"$script`" status|toggle|enable|disable|apply"
