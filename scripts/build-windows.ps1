param(
    [ValidateSet('debug', 'release')]
    [string]$Profile = 'release',
    [switch]$Test
)

$ErrorActionPreference = 'Stop'
# See packaging/windows/package.ps1: keep native exit codes explicit instead of
# letting PowerShell 7.3+ turn them into terminating errors.
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    Write-Error 'cargo was not found. Install Rust with https://rustup.rs, then reopen the shell.'
    exit 1
}

$root = (Resolve-Path (Join-Path $PSScriptRoot '..')).Path
Push-Location $root
try {
    $cargoProfile = if ($Profile -eq 'debug') { 'dev' } else { 'release' }

    & cargo build --profile $cargoProfile -p eixd -p eix-tui -p eix-desktop
    if ($LASTEXITCODE -ne 0) { throw "cargo build exited $LASTEXITCODE" }

    if ($Test) {
        & cargo test --profile $cargoProfile -p eix-core -p eixd -p eix-desktop
        if ($LASTEXITCODE -ne 0) { throw "cargo test exited $LASTEXITCODE" }
    }

    $out = Join-Path $root "target\$Profile"
    foreach ($exe in 'eix.exe', 'eixd.exe', 'eix-desktop.exe') {
        $path = Join-Path $out $exe
        if (-not (Test-Path $path)) { throw "missing $path" }
        Write-Host "built $((Resolve-Path $path).Path)"
    }
}
finally {
    Pop-Location
}
