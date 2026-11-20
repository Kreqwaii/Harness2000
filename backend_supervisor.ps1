$ErrorActionPreference = "Stop"

$backendDir = Join-Path $PSScriptRoot "backend"
if (-not (Test-Path $backendDir)) {
    Write-Host "[Supervisor] Backend directory not found: $backendDir" -ForegroundColor Red
    exit 1
}

Set-Location $backendDir

$debugDir = Join-Path $backendDir "target\debug"
$pidFile = Join-Path $debugDir ".supervisor.pid"
$liveExe = Join-Path $debugDir "harness2000.exe"
$stagedExe = Join-Path $debugDir "harness2000_staged.exe"
$backupExe = Join-Path $debugDir "harness2000.exe.bak"

if (-not (Test-Path $debugDir)) {
    New-Item -ItemType Directory -Path $debugDir -Force | Out-Null
}

[System.IO.File]::WriteAllText($pidFile, "$PID", [System.Text.Encoding]::ASCII)
Write-Host "[Supervisor] Started (PID $PID) in $backendDir" -ForegroundColor Cyan

try {
    while ($true) {
        if (Test-Path $stagedExe) {
            $deadline = (Get-Date).AddSeconds(5)
            $swapped = $false
            $lastError = $null

            while ((Get-Date) -lt $deadline) {
                try {
                    if (Test-Path $liveExe) {
                        Copy-Item -Path $liveExe -Destination $backupExe -Force
                    }
                    Move-Item -Path $stagedExe -Destination $liveExe -Force
                    $swapped = $true
                    break
                } catch {
                    $lastError = $_
                    Start-Sleep -Milliseconds 100
                }
            }

            if ($swapped) {
                Write-Host "[Supervisor] Swapped staged backend binary (backup saved to harness2000.exe.bak)" -ForegroundColor Green
            } else {
                Write-Host "[Supervisor] Failed to swap staged binary after 5s: $lastError" -ForegroundColor Yellow
            }
        }

        if (-not (Test-Path $liveExe)) {
            Write-Host "[Supervisor] Backend binary not found: $liveExe" -ForegroundColor Red
            break
        }

        $proc = Start-Process -FilePath $liveExe -WorkingDirectory $backendDir -NoNewWindow -Wait -PassThru
        $code = $proc.ExitCode

        if ($code -eq 42) {
            Write-Host "[Supervisor] Graceful restart requested (exit 42). Restarting in 200ms..." -ForegroundColor Cyan
            Start-Sleep -Milliseconds 200
            continue
        }

        Write-Host "[Supervisor] Backend exited with code $code. Stopping supervisor." -ForegroundColor Yellow
        break
    }
} finally {
    if (Test-Path $pidFile) {
        try {
            $storedPid = (Get-Content -Path $pidFile -ErrorAction SilentlyContinue | Out-String).Trim()
            if ($storedPid -eq "$PID") {
                Remove-Item -Path $pidFile -Force -ErrorAction SilentlyContinue
            }
        } catch {
            # Ignore cleanup errors on exit
        }
    }
}
