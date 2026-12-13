# Stops the tray app and removes the startup shortcut + installed files.
Get-CimInstance Win32_Process -Filter "Name='powershell.exe'" |
    Where-Object { $_.CommandLine -like '*DongleDisplay.ps1*' -and $_.ProcessId -ne $PID } |
    ForEach-Object { Stop-Process -Id $_.ProcessId -Force }
Remove-Item (Join-Path ([Environment]::GetFolderPath('Startup')) 'DongleDisplay.lnk') -ErrorAction SilentlyContinue
Remove-Item (Join-Path $env:LOCALAPPDATA 'DongleDisplay') -Recurse -Force -ErrorAction SilentlyContinue
Write-Host 'removed (settings in %APPDATA%\DongleDisplay kept)'
