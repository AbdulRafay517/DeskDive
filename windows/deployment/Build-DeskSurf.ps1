[CmdletBinding()]
param(
    [Parameter(Mandatory)][string]$BuildPython,
    [Parameter(Mandatory)][string]$EmbeddedPythonZip,
    [Parameter(Mandatory)][string]$OutputDirectory,
    [string]$Version,
    [string]$Wheelhouse
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$source = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).ProviderPath
$python = (Resolve-Path -LiteralPath $BuildPython).ProviderPath
$embeddedZip = (Resolve-Path -LiteralPath $EmbeddedPythonZip).ProviderPath
# Velopack release directory. It may already hold earlier releases, which vpk uses to build delta updates.
$output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
$projectVersion = ([regex]::Match((Get-Content -Raw (Join-Path $source 'pyproject.toml')), '(?m)^version = "([^"]+)"')).Groups[1].Value
if (-not $Version) {
    $Version = $projectVersion
}
# Test builds carry a pre-release suffix (1.2.3-rc.1); the core version must match the source.
if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.]+)?$' -or $Version.Split('-')[0] -ne $projectVersion) {
    throw "Version $Version does not match pyproject.toml version $projectVersion."
}

function Invoke-BuildCommand {
    param([string]$Command, [string[]]$Arguments)
    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Command exited with code $LASTEXITCODE."
    }
}

$probe = "import sys, sysconfig; assert sys.version_info >= (3,12) and sysconfig.get_platform() == 'win-amd64'; print('.'.join(map(str, sys.version_info[:2])))"
$pythonVersion = ((Invoke-BuildCommand $python @('-I', '-c', $probe)) | Select-Object -Last 1).Trim()
$parent = Split-Path -Parent $output
[void][IO.Directory]::CreateDirectory($parent)
$staging = Join-Path $parent ('.desksurf-build-' + [Guid]::NewGuid().ToString('N'))
$payload = Join-Path $staging 'app'
$runtime = Join-Path $payload 'runtime'
$wheels = Join-Path $staging 'wheels'
$artifacts = Join-Path $staging 'artifacts'
Push-Location -LiteralPath $source
try {
    Invoke-BuildCommand 'dotnet' @(
        'publish', (Join-Path $source 'windows\DeskSurf.App\DeskSurf.App.csproj'),
        '-c', 'Release', '-r', 'win-x64', '-p:Platform=x64', '--self-contained', 'true',
        '-p:WindowsAppSDKSelfContained=true', "-p:Version=$Version", '--artifacts-path', $artifacts, '-o', $payload
    )
    # Unpackaged WinUI publish omits the application resource index.
    $appPri = Join-Path $artifacts 'bin\DeskSurf.App\release_win-x64\DeskSurf.App.pri'
    if (-not (Test-Path -LiteralPath $appPri)) {
        throw 'WinUI application resource index was not generated.'
    }
    Copy-Item -LiteralPath $appPri -Destination $payload
    Expand-Archive -LiteralPath $embeddedZip -DestinationPath $runtime
    $runtimePython = Join-Path $runtime 'python.exe'
    $runtimeVersion = ((Invoke-BuildCommand $runtimePython @('-I', '-c', $probe)) | Select-Object -Last 1).Trim()
    if ($runtimeVersion -ne $pythonVersion) {
        throw "The build and embedded interpreters need the same CPython major/minor version."
    }

    Invoke-BuildCommand $python @(
        '-I', '-m', 'maturin', 'build', '--release', '--locked', '--auditwheel', 'repair',
        '--interpreter', $python, '--out', $wheels
    )
    # The worker executable links against the same Python, and loads it from the folder it is started in.
    $env:PYO3_PYTHON = $python
    Invoke-BuildCommand 'cargo' @('build', '--release', '--locked', '--bin', 'desksurf-core', '--target-dir', (Join-Path $source 'target'))
    Copy-Item -LiteralPath (Join-Path $source 'target\release\desksurf-core.exe') -Destination $runtime
    $wheel = @(Get-ChildItem -LiteralPath $wheels -Filter '*.whl')
    if ($wheel.Count -ne 1) {
        throw 'Expected exactly one DeskSurf wheel.'
    }

    $sitePackages = Join-Path $runtime 'Lib\site-packages'
    $pipArguments = @('-I', '-m', 'pip', '--isolated', 'install', '--only-binary=:all:',
        '--target', $sitePackages, '--report', (Join-Path $staging 'python-dependencies.json'), $wheel[0].FullName)
    if ($Wheelhouse) {
        $pipArguments += @('--no-index', '--find-links', (Resolve-Path -LiteralPath $Wheelhouse).ProviderPath)
    }
    Invoke-BuildCommand $python $pipArguments

    $pathFile = Join-Path $runtime ('python' + $pythonVersion.Replace('.', '') + '._pth')
    $runtimePaths = @(
        Get-Content -LiteralPath $pathFile | Where-Object { $_ -ne '#import site' -and $_ -ne 'import site' }
        'Lib\site-packages'
        'import site'
    )
    Set-Content -LiteralPath $pathFile -Value $runtimePaths -Encoding Ascii
    # Import the wheel and runtime dependencies without starting a desktop session.
    Invoke-BuildCommand $runtimePython @(
        '-I', '-c', "from desksurf import _native, desktop_worker; from desksurf.session import run; import desksurf_sdk.openai_api, desksurf_sdk.gemini_api; assert hasattr(_native, 'set_agent_control')"
    )

    # The package id names the install folder (%LOCALAPPDATA%\DeskSurf.App), which uninstall deletes.
    # It must differ from %LOCALAPPDATA%\DeskSurf, where settings live, so they survive.
    Invoke-BuildCommand 'vpk' @(
        'pack', '--runtime', 'win-x64', '--packId', 'DeskSurf.App', '--packVersion', $Version, '--packDir', $payload,
        '--mainExe', 'DeskSurf.App.exe', '--packTitle', 'DeskSurf', '--packAuthors', 'DeskSurf contributors',
        '--icon', (Join-Path $source 'windows\DeskSurf.App\DeskSurf.ico'), '--outputDir', $output
    )
    Write-Output "DeskSurf $Version installer built in $output"
} finally {
    Pop-Location
    if (Test-Path -LiteralPath $staging) {
        Remove-Item -LiteralPath $staging -Recurse -Force
    }
}
