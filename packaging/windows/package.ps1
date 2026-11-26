param(
    [string]$Version = '',
    [string]$OutDir = 'dist'
)

$ErrorActionPreference = 'Stop'
# Older PowerShell turns a non-zero native exit into a silent continuation, and
# newer PowerShell 7.3+ turns it into a terminating error automatically. Pin the
# old behaviour and check $LASTEXITCODE by hand, so this script behaves the same
# on both.
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}

function Get-RepoRoot {
    return (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
}

function Invoke-Native {
    param([string]$Exe, [string[]]$Arguments)
    & $Exe @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "$Exe $($Arguments -join ' ') exited $LASTEXITCODE"
    }
}

$root = Get-RepoRoot
$release = Join-Path $root 'target\release'
$out = if ([System.IO.Path]::IsPathRooted($OutDir)) { $OutDir } else { Join-Path $root $OutDir }
New-Item -ItemType Directory -Force -Path $out | Out-Null

if (-not $Version) {
    $eix = Join-Path $release 'eix.exe'
    if (Test-Path $eix) {
        $line = & $eix --version 2>$null
        if ($LASTEXITCODE -eq 0 -and $line) {
            $match = [regex]::Match(($line -join ' '), '\d+\.\d+\.\d+')
            if ($match.Success) { $Version = $match.Value }
        }
    }
    if (-not $Version) { $Version = '0.0.0' }
}

$staging = Join-Path $out "eix-$Version-x86_64-pc-windows-msvc"
if (Test-Path $staging) { Remove-Item -Recurse -Force $staging }
New-Item -ItemType Directory -Force -Path $staging | Out-Null

foreach ($exe in 'eix.exe', 'eixd.exe', 'eix-desktop.exe') {
    $source = Join-Path $release $exe
    if (-not (Test-Path $source)) { throw "missing $source; run scripts/build-windows.ps1 first" }
    Copy-Item $source (Join-Path $staging $exe)
}

foreach ($icon in 'eix.png', 'eix.ico') {
    $source = Join-Path $root "assets\icon\$icon"
    if (-not (Test-Path $source)) { throw "missing $source" }
    Copy-Item $source (Join-Path $staging $icon)
}

$readme = @'
eix for Windows (experimental)

  1. Unzip anywhere and run eix-desktop.exe, or eix.exe for the terminal UI.
  2. To run the daemon as a service, open an administrator shell and run:
         eixd.exe --install-service
     It starts automatically and listens on the per-user named pipe.
  3. To uninstall: stop the service, then remove this directory.
         sc stop eixd
         eixd.exe --uninstall-service
  4. Configuration lives in %USERPROFILE%\.config\eix\config.toml and data in
     %LOCALAPPDATA%\eix. Set EIX_CONFIG or EIX_DATA_DIR to move either.

Known limits: the sandbox has no file or network isolation on Windows
(`eix doctor` warns, the desktop footer shows `iso —`), and the named pipe is
guarded by its default DACL rather than Unix 0600 permission bits.
'@
Set-Content -Path (Join-Path $staging 'README-WINDOWS.txt') -Value $readme -Encoding utf8

$zip = Join-Path $out "eix-$Version-x86_64-pc-windows-msvc.zip"
if (Test-Path $zip) { Remove-Item -Force $zip }
Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $zip -Force
Write-Host "wrote $zip"

$iscc = Get-Command iscc.exe -ErrorAction SilentlyContinue
if (-not $iscc) {
    Write-Host 'skipping the installer: iscc.exe is not on PATH (install Inno Setup 6)'
    return
}

$iss = Join-Path $PSScriptRoot 'eix.iss'
Invoke-Native $iscc.Source @("/DAppVersion=$Version", "/DSourceDir=$staging", "/O$out", $iss)
Write-Host "wrote $out\eix-$Version-setup-x86_64.exe"
