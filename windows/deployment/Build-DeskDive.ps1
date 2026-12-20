[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BuildPython,
    [Parameter(Mandatory)][string]$EmbeddedPythonZip,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$Wheelhouse
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$source = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).ProviderPath
$python = (Resolve-Path -LiteralPath $BuildPython).ProviderPath
$embeddedZip = (Resolve-Path -LiteralPath $EmbeddedPythonZip).ProviderPath
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
if (Test-Path -LiteralPath $output) {
    throw "Build output already exists: $output"
}

function Invoke-BuildCommand {
    param([string]$Command, [string[]]$Arguments)
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Command exited with code $LASTEXITCODE."
    }
}

$probe = "import sys, sysconfig; assert sys.version_info >= (3,12) and sysconfig.get_platform() == 'win-amd64'; print('.'.join(map(str, sys.version_info[:2])))"
$version = ((Invoke-BuildCommand $python @('-I', '-c', $probe)) | Select-Object -Last 1).Trim()
$parent = Split-Path -Parent $output
[void][IO.Directory]::CreateDirectory($parent)
$staging = Join-Path $parent ('.deskdive-build-' + [Guid]::NewGuid().ToString('N'))
$payload = Join-Path $staging 'app'
$runtime = Join-Path $payload 'runtime'
$wheels = Join-Path $staging 'wheels'
$artifacts = Join-Path $staging 'artifacts'
Push-Location -LiteralPath $source
try {
    Invoke-BuildCommand 'dotnet' @(
        'publish', (Join-Path $source 'windows\DeskDive.App\DeskDive.App.csproj'),
        '-c', 'Release', '-r', 'win-x64', '-p:Platform=x64', '--self-contained', 'true',
        '-p:WindowsAppSDKSelfContained=true', '--artifacts-path', $artifacts, '-o', $payload
    )
    # Unpackaged WinUI publish omits the application resource index.
    $appPri = Join-Path $artifacts 'bin\DeskDive.App\release_win-x64\DeskDive.App.pri'
    if (-not (Test-Path -LiteralPath $appPri)) {
        throw 'WinUI application resource index was not generated.'
    }
    Copy-Item -LiteralPath $appPri -Destination $payload
    Expand-Archive -LiteralPath $embeddedZip -DestinationPath $runtime
    $runtimePython = Join-Path $runtime 'python.exe'
    $runtimeVersion = ((Invoke-BuildCommand $runtimePython @('-I', '-c', $probe)) | Select-Object -Last 1).Trim()
    if ($runtimeVersion -ne $version) {
        throw "The build and embedded interpreters need the same CPython major/minor version."
    }

    Invoke-BuildCommand $python @(
        '-I', '-m', 'maturin', 'build', '--release', '--locked', '--auditwheel', 'repair',
        '--interpreter', $python, '--out', $wheels
    )
    $wheel = @(Get-ChildItem -LiteralPath $wheels -Filter '*.whl')
    if ($wheel.Count -ne 1) {
        throw 'Expected exactly one DeskDive wheel.'
    }

    $sitePackages = Join-Path $runtime 'Lib\site-packages'
    $pipArguments = @('-I', '-m', 'pip', '--isolated', 'install', '--only-binary=:all:',
        '--target', $sitePackages, '--report', (Join-Path $staging 'python-dependencies.json'), $wheel[0].FullName)
    if ($Wheelhouse) {
        $pipArguments += @('--no-index', '--find-links', (Resolve-Path -LiteralPath $Wheelhouse).ProviderPath)
    }
    Invoke-BuildCommand $python $pipArguments

    $pathFile = Join-Path $runtime ('python' + $version.Replace('.', '') + '._pth')
    $runtimePaths = @(
        Get-Content -LiteralPath $pathFile | Where-Object { $_ -ne '#import site' -and $_ -ne 'import site' }
        'Lib\site-packages'
        'import site'
    )
    Set-Content -LiteralPath $pathFile -Value $runtimePaths -Encoding Ascii
    # Import the wheel and runtime dependencies without starting a desktop session.
    Invoke-BuildCommand $runtimePython @(
        '-I', '-c', "from deskdive import _native, desktop_worker; from deskdive.session import run; assert hasattr(_native, 'set_agent_control')"
    )

    Remove-Item -LiteralPath $wheels, $artifacts -Recurse -Force
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Install-DeskDive.ps1') -Destination $staging
    Copy-Item -LiteralPath (Join-Path $PSScriptRoot 'Uninstall-DeskDive.ps1') -Destination $payload
    [IO.Directory]::Move($staging, $output)
    Write-Output "DeskDive package built at $output"
} finally {
    Pop-Location
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force
    }
}
