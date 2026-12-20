[CmdletBinding()]
param()

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$target = (Resolve-Path -LiteralPath $PSScriptRoot).ProviderPath
$marker = Join-Path $target '.deskdive-install'
if (!(Test-Path -LiteralPath $marker -PathType Leaf) -or
    (Get-Content -LiteralPath $marker -Raw).Trim() -ne 'DeskDive Windows app v1') {
    throw 'Run this script from an installed DeskDive app folder.'
}
if ((Get-Item -LiteralPath $target).Attributes -band [IO.FileAttributes]::ReparsePoint) {
    throw 'Run this script from the real install folder.'
}

$exe = Join-Path $target 'DeskDive.App.exe'
$running = Get-Process -Name 'DeskDive.App' -ErrorAction SilentlyContinue |
    Where-Object { $_.Path -eq $exe }
if ($running) {
    throw 'Quit DeskDive from the tray before uninstalling.'
}

$runKey = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$startup = Get-ItemProperty -LiteralPath $runKey -Name 'DeskDive' -ErrorAction SilentlyContinue
if ($startup -and $startup.DeskDive -eq ('"{0}" --background' -f $exe)) {
    Remove-ItemProperty -LiteralPath $runKey -Name 'DeskDive'
}
$shortcutPath = Join-Path ([Environment]::GetFolderPath('Programs')) 'DeskDive.lnk'
if (Test-Path -LiteralPath $shortcutPath) {
    $shell = New-Object -ComObject WScript.Shell
    if ($shell.CreateShortcut($shortcutPath).TargetPath -eq $exe) {
        Remove-Item -LiteralPath $shortcutPath
    }
}

Set-Location -LiteralPath (Split-Path -Parent $target)
Remove-Item -LiteralPath $target -Recurse -Force
Write-Output 'DeskDive uninstalled. Per-user settings were kept.'
