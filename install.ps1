param(
    [string]$BinDir = $env:BINDIR,
    [string]$TargetDir = $env:CARGO_TARGET_DIR,
    [string]$Python,
    [switch]$SkipPython
)

$ErrorActionPreference = 'Stop'
if (-not $BinDir) { $BinDir = Join-Path $HOME '.cargo\bin' }
if (-not $TargetDir) { $TargetDir = 'target' }

function Install-PiePythonBinding([string]$Interpreter) {
    Write-Host "Installing IPython and the local Pie binding with $Interpreter"
    $mode = & $Interpreter -c "import importlib.util, sys; print('uv' if not importlib.util.find_spec('pip') else 'venv' if sys.prefix != sys.base_prefix else 'user')"
    if ($LASTEXITCODE -ne 0) { throw "Unable to run $Interpreter. Use -Python to select an interpreter." }

    if ($mode -eq 'uv') {
        if (-not (Get-Command uv -ErrorAction SilentlyContinue)) {
            throw "No pip in $Interpreter. Install pip or uv, or use -SkipPython."
        }
        & uv pip install --python $Interpreter --reinstall-package pie ipython .\bindings\python
    } else {
        # Keep a one-item array for splatting. An if expression unwraps it into a string.
        $scope = @()
        if ($mode -eq 'user') { $scope = @('--user') }
        & $Interpreter -m pip install @scope ipython
        if ($LASTEXITCODE -ne 0) { throw 'IPython installation failed.' }
        # Local Rust changes can leave the package version unchanged.
        & $Interpreter -m pip install @scope --force-reinstall --no-deps .\bindings\python
    }
    if ($LASTEXITCODE -ne 0) { throw 'Pie Python binding installation failed.' }
    & $Interpreter -c "import IPython, sys; from pie import cu; print('Verified pie.cu and IPython with', sys.executable)"
    if ($LASTEXITCODE -ne 0) { throw 'Python binding verification failed.' }
}

$previousTarget = $env:CARGO_TARGET_DIR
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

    if (-not $SkipPython) {
        if (-not $Python) {
            $Python = & (Join-Path $TargetDir 'release\pie-dive.exe') --print-python
            if ($LASTEXITCODE -ne 0 -or -not $Python) {
                throw 'Cannot resolve the Dive Python interpreter. Use -Python or -SkipPython.'
            }
        }
        $env:CARGO_TARGET_DIR = (Resolve-Path -LiteralPath $TargetDir).Path
        Install-PiePythonBinding $Python
    }

    New-Item -ItemType Directory -Path $BinDir -Force | Out-Null
    Copy-Item -LiteralPath $binaries -Destination $BinDir -Force
    Write-Host "Installed pie.exe, pie-app.exe, pie-cu.exe and pie-dive.exe in $BinDir"
}
finally {
    $env:CARGO_TARGET_DIR = $previousTarget
    Pop-Location
}
