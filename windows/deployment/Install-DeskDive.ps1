[CmdletBinding()]
param(
    [string]$InstallDirectory = (Join-Path $env:LOCALAPPDATA 'DeskDive\App'),
    [switch]$NoShortcut
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$payload = Join-Path $PSScriptRoot 'app'
$target = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDirectory)
if (Test-Path -LiteralPath $target) {
    throw "Install location already exists: $target. Quit and uninstall the existing app first."
}
if (!(Test-Path -LiteralPath (Join-Path $payload 'DeskDive.App.exe') -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path $payload 'runtime\python.exe') -PathType Leaf)) {
    throw 'The unpacked DeskDive app payload is missing.'
}

$parent = Split-Path -Parent $target
[void][IO.Directory]::CreateDirectory($parent)
$staging = Join-Path $parent ('.deskdive-install-' + [Guid]::NewGuid().ToString('N'))
try {
    Copy-Item -LiteralPath $payload -Destination $staging -Recurse
    Set-Content -LiteralPath (Join-Path $staging '.deskdive-install') -Value 'DeskDive Windows app v1' -Encoding Ascii
    [IO.Directory]::Move($staging, $target)
} finally {
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force
    }
}

$exe = Join-Path $target 'DeskDive.App.exe'
if (!$NoShortcut) {
    $shortcutPath = Join-Path ([Environment]::GetFolderPath('Programs')) 'DeskDive.lnk'
    $shell = New-Object -ComObject WScript.Shell
    $shortcut = $shell.CreateShortcut($shortcutPath)
    $shortcut.TargetPath = $exe
    $shortcut.WorkingDirectory = $target
    $shortcut.Save()
}
Write-Output "Installed DeskDive at $exe"
