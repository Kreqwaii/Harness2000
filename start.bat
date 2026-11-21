@echo off
setlocal
cd /d "%~dp0"

set "SUPERVISOR_PID_FILE=%~dp0backend\target\debug\.supervisor.pid"
if exist "%SUPERVISOR_PID_FILE%" (
    for /f "usebackq delims=" %%p in ("%SUPERVISOR_PID_FILE%") do (
        taskkill /F /T /PID %%p >nul 2>&1
    )
    del /F /Q "%SUPERVISOR_PID_FILE%" >nul 2>&1
)
taskkill /F /IM harness2000.exe >nul 2>&1
for /f "tokens=5" %%a in ('netstat -ano ^| findstr ":8377 " ^| findstr "LISTENING"') do (
    taskkill /F /T /PID %%a >nul 2>&1
)
for /f "tokens=5" %%a in ('netstat -ano ^| findstr ":5173 " ^| findstr "LISTENING"') do (
    taskkill /F /T /PID %%a >nul 2>&1
)
del /F /Q "%~dp0backend\target\debug\harness2000_staged.exe" >nul 2>&1
del /F /Q "%~dp0backend\target\debug\harness2000_staged.exe.tmp" >nul 2>&1

echo Building Harness2000 backend...
pushd backend
cargo build --target-dir target_stage
if errorlevel 1 (
    popd
    echo Backend build failed.
    pause
    exit /b 1
)
if not exist "target\debug" mkdir "target\debug"
copy /Y "target_stage\debug\harness2000.exe" "target\debug\harness2000.exe" >nul
if errorlevel 1 (
    popd
    echo Failed to copy backend binary into target\debug.
    pause
    exit /b 1
)
popd

echo Building Harness2000 frontend...
pushd frontend
call npm run build
if errorlevel 1 (
    popd
    echo Frontend build failed.
    pause
    exit /b 1
)
popd

if exist "%~dp0tools\desktop-control\DesktopControl.exe" "%~dp0tools\desktop-control\DesktopControl.exe" fast-status >nul 2>&1

start "Harness2000 Backend" powershell -NoExit -ExecutionPolicy Bypass -File "%~dp0backend_supervisor.ps1"
echo Waiting for Harness2000 backend on http://127.0.0.1:8377/api/health...
powershell -NoProfile -Command "$deadline = (Get-Date).AddSeconds(15); while ((Get-Date) -lt $deadline) { try { $r = Invoke-WebRequest -UseBasicParsing -Uri 'http://127.0.0.1:8377/api/health' -TimeoutSec 1; if ($r.StatusCode -eq 200) { exit 0 } } catch {}; Start-Sleep -Milliseconds 150 }"

for /f "tokens=5" %%a in ('netstat -ano ^| findstr ":5173 " ^| findstr "LISTENING"') do (
    taskkill /F /T /PID %%a >nul 2>&1
)
powershell -NoProfile -Command "$deadline = (Get-Date).AddSeconds(3); while ((Get-Date) -lt $deadline) { $inUse = [System.Net.NetworkInformation.IPGlobalProperties]::GetIPGlobalProperties().GetActiveTcpListeners() | Where-Object { $_.Port -eq 5173 }; if (-not $inUse) { exit 0 }; Start-Sleep -Milliseconds 100 }"
start "Harness2000 Frontend" cmd /k "cd /d "%~dp0frontend" && npm run dev"

echo Backend:  http://127.0.0.1:8377
echo Frontend: http://localhost:5173
endlocal
