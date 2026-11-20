param(
    [switch]$Release,
    [switch]$RunTests
)

$ErrorActionPreference = "Stop"

$backendDir = Join-Path $PSScriptRoot "backend"
if (-not (Test-Path $backendDir)) {
    Write-Host "[Rebuild] Backend directory not found: $backendDir" -ForegroundColor Red
    exit 1
}

$profile = if ($Release) { "release" } else { "debug" }
$buildArgs = @("build", "--target-dir", "target_stage")
if ($Release) {
    $buildArgs += "--release"
}

Push-Location $backendDir
try {
    Write-Host "[Rebuild] Running: cargo $($buildArgs -join ' ')" -ForegroundColor Cyan
    & cargo @buildArgs
    if ($LASTEXITCODE -ne 0) {
        Write-Host "[Rebuild] cargo build failed with exit code $LASTEXITCODE." -ForegroundColor Red
        exit $LASTEXITCODE
    }

    if ($RunTests) {
        $testArgs = @("test", "--target-dir", "target_stage")
        if ($Release) {
            $testArgs += "--release"
        }
        Write-Host "[Rebuild] Running: cargo $($testArgs -join ' ')" -ForegroundColor Cyan
        & cargo @testArgs
        if ($LASTEXITCODE -ne 0) {
            Write-Host "[Rebuild] cargo test failed with exit code $LASTEXITCODE." -ForegroundColor Red
            exit $LASTEXITCODE
        }
    }

    $builtExe = Join-Path $backendDir "target_stage\$profile\harness2000.exe"
    if (-not (Test-Path $builtExe)) {
        Write-Host "[Rebuild] Built binary not found: $builtExe" -ForegroundColor Red
        exit 1
    }

    $debugDir = Join-Path $backendDir "target\debug"
    if (-not (Test-Path $debugDir)) {
        New-Item -ItemType Directory -Path $debugDir -Force | Out-Null
    }

    $stagedTmp = Join-Path $debugDir "harness2000_staged.exe.tmp"
    $stagedExe = Join-Path $debugDir "harness2000_staged.exe"

    Copy-Item -Path $builtExe -Destination $stagedTmp -Force
    Move-Item -Path $stagedTmp -Destination $stagedExe -Force

    $info = Get-Item -Path $stagedExe
    $sizeMb = [Math]::Round($info.Length / 1MB, 2)

    Write-Host ""
    Write-Host "[Rebuild] Staged binary ready!" -ForegroundColor Green
    Write-Host "  Path:  $($info.FullName)"
    Write-Host "  Size:  $sizeMb MB ($($info.Length) bytes)"
    Write-Host "  MTime: $($info.LastWriteTime.ToString('yyyy-MM-dd HH:mm:ss'))"
    Write-Host "  Next:  Нажми «Обновить бэкенд» в UI (или включи авто-рестарт)" -ForegroundColor Cyan
} finally {
    Pop-Location
}
