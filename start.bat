@echo off
setlocal
cd /d "%~dp0"

taskkill /F /IM harness2000.exe >nul 2>&1

echo Building Harness2000 backend...
pushd backend
cargo build
if errorlevel 1 (
    popd
    echo Backend build failed.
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

start "Harness2000 Backend" cmd /k "cd /d "%~dp0backend" && target\debug\harness2000.exe"
start "Harness2000 Frontend" cmd /k "cd /d "%~dp0frontend" && npm run dev"

echo Backend:  http://127.0.0.1:8377
echo Frontend: http://localhost:5173
endlocal
