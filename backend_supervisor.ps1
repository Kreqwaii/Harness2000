$ErrorActionPreference = "Stop"

$backendDir = Join-Path $PSScriptRoot "backend"
if (-not (Test-Path $backendDir)) {
    Write-Host "[Supervisor] Backend directory not found: $backendDir" -ForegroundColor Red
    exit 1
}

Set-Location $backendDir

$debugDir = Join-Path $backendDir "target\debug"
$pidFile = if ($env:HARNESS_SUPERVISOR_PID_FILE) { $env:HARNESS_SUPERVISOR_PID_FILE } else { Join-Path $debugDir ".supervisor.pid" }
$liveExe = if ($env:HARNESS_SUPERVISOR_LIVE_EXE) { $env:HARNESS_SUPERVISOR_LIVE_EXE } else { Join-Path $debugDir "harness2000.exe" }
$stagedExe = if ($env:HARNESS_SUPERVISOR_STAGED_EXE) { $env:HARNESS_SUPERVISOR_STAGED_EXE } else { Join-Path $debugDir "harness2000_staged.exe" }
$backupExe = if ($env:HARNESS_SUPERVISOR_BACKUP_EXE) { $env:HARNESS_SUPERVISOR_BACKUP_EXE } else { Join-Path $debugDir "harness2000.exe.bak" }
$logFile = if ($env:HARNESS_SUPERVISOR_LOG_FILE) { $env:HARNESS_SUPERVISOR_LOG_FILE } else { Join-Path $debugDir ".supervisor.log" }
$targetPort = 8377
if ($env:HARNESS_PORT -and ($env:HARNESS_PORT -match '^\d+$')) {
    $targetPort = [int]$env:HARNESS_PORT
}

foreach ($dir in @(
    (Split-Path -Parent $pidFile),
    (Split-Path -Parent $liveExe),
    (Split-Path -Parent $logFile)
)) {
    if ($dir -and -not (Test-Path $dir)) {
        New-Item -ItemType Directory -Path $dir -Force | Out-Null
    }
}

try {
    [System.IO.File]::WriteAllText($logFile, "", [System.Text.Encoding]::UTF8)
} catch {
    # Ignore initial log truncation errors
}

function Write-SupervisorLog {
    param(
        [string]$Message,
        [ConsoleColor]$Color = [ConsoleColor]::Gray
    )
    $ts = (Get-Date).ToString("yyyy-MM-dd HH:mm:ss.fff")
    $line = "$ts [Supervisor] $Message"
    Write-Host "[Supervisor] $Message" -ForegroundColor $Color
    try {
        [System.IO.File]::AppendAllText($logFile, "$line`r`n", [System.Text.Encoding]::UTF8)
    } catch {
        # Best-effort file logging
    }
}

function Wait-PortFree {
    param(
        [int]$Port,
        [int]$TimeoutMs = 5000
    )
    $deadline = (Get-Date).AddMilliseconds($TimeoutMs)
    while ((Get-Date) -lt $deadline) {
        try {
            $listeners = [System.Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners()
            $inUse = $false
            foreach ($ep in $listeners) {
                if ($ep.Port -eq $Port) {
                    $inUse = $true
                    break
                }
            }
            if (-not $inUse) {
                return $true
            }
        } catch {
            return $true
        }
        Start-Sleep -Milliseconds 50
    }
    return $false
}

function Invoke-StagedBinarySwap {
    if (-not (Test-Path $stagedExe)) {
        return $false
    }

    $deadline = (Get-Date).AddSeconds(8)
    $backedUp = $false
    $lastError = $null

    while ((Get-Date) -lt $deadline) {
        try {
            if (-not $backedUp -and (Test-Path $liveExe)) {
                Copy-Item -Path $liveExe -Destination $backupExe -Force
                $backedUp = $true
            }
            Move-Item -Path $stagedExe -Destination $liveExe -Force
            Write-SupervisorLog "Swapped staged backend binary (backup saved to $(Split-Path -Leaf $backupExe))" ([ConsoleColor]::Green)
            return $true
        } catch {
            $lastError = $_
            Start-Sleep -Milliseconds 100
        }
    }

    Write-SupervisorLog "Failed to swap staged binary after 8s: $lastError" ([ConsoleColor]::Yellow)
    return $false
}

$env:HARNESS_SUPERVISED = "1"
[System.IO.File]::WriteAllText($pidFile, "$PID", [System.Text.Encoding]::ASCII)
Write-SupervisorLog "Started (PID $PID) in $backendDir (port $targetPort)" ([ConsoleColor]::Cyan)

$rolledBack = $false

try {
    while ($true) {
        $justSwapped = Invoke-StagedBinarySwap
        if ($justSwapped) {
            $rolledBack = $false
        }

        if (-not (Test-Path $liveExe)) {
            Write-SupervisorLog "Backend binary not found: $liveExe" ([ConsoleColor]::Red)
            break
        }

        $startedAt = Get-Date
        $proc = Start-Process -FilePath $liveExe -WorkingDirectory $backendDir -NoNewWindow -PassThru
        # Cache the OS process handle before waiting so Windows PowerShell 5.1 always populates ExitCode.
        $null = $proc.Handle
        $proc.WaitForExit()
        $code = $proc.ExitCode
        $runSecs = ((Get-Date) - $startedAt).TotalSeconds

        if ($code -eq 42) {
            Write-SupervisorLog "Graceful restart requested (exit 42 after $([math]::Round($runSecs, 2))s). Waiting for port $targetPort release..." ([ConsoleColor]::Cyan)
            $freed = Wait-PortFree -Port $targetPort -TimeoutMs 5000
            if (-not $freed) {
                Write-SupervisorLog "Port $targetPort still appeared busy after 5s; backend bind retry will handle handoff" ([ConsoleColor]::Yellow)
            }
            Start-Sleep -Milliseconds 100
            continue
        }

        if ($justSwapped -and -not $rolledBack -and $code -ne 0 -and $runSecs -lt 5 -and (Test-Path $backupExe)) {
            Write-SupervisorLog "Newly swapped backend exited immediately with code $code ($([math]::Round($runSecs, 2))s). Rolling back to backup..." ([ConsoleColor]::Yellow)
            try {
                Copy-Item -Path $backupExe -Destination $liveExe -Force
                $rolledBack = $true
                $null = Wait-PortFree -Port $targetPort -TimeoutMs 5000
                Start-Sleep -Milliseconds 100
                continue
            } catch {
                Write-SupervisorLog "Rollback failed: $_" ([ConsoleColor]::Red)
            }
        }

        Write-SupervisorLog "Backend exited with code $code after $([math]::Round($runSecs, 2))s. Stopping supervisor." ([ConsoleColor]::Yellow)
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
