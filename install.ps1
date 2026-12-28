param(
    [string]$BinDir = $env:BINDIR,
    [string]$TargetDir = $env:CARGO_TARGET_DIR
)

$ErrorActionPreference = 'Stop'
if (-not $BinDir) { $BinDir = Join-Path $HOME '.cargo\bin' }
if (-not $TargetDir) { $TargetDir = 'target' }

Push-Location -LiteralPath $PSScriptRoot
try {
    $packages = 'pie', 'pie-app', 'pie-cu', 'pie-dive'
    $packageArgs = foreach ($name in $packages) { '-p'; $name }
    cargo build --locked --release @packageArgs --all-features --target-dir $TargetDir
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build failed (exit code $LASTEXITCODE)."
    }

    $binaries = foreach ($name in $packages) {
        $path = Join-Path $TargetDir "release\$name.exe"
        if (-not (Test-Path -LiteralPath $path -PathType Leaf)) {
            throw "Missing build output: $path"
        }
        $path
    }

    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
    Copy-Item -LiteralPath $binaries -Destination $BinDir -Force
    Write-Host "Installed pie.exe, pie-app.exe, pie-cu.exe and pie-dive.exe in $BinDir"
}
finally {
    Pop-Location
}
