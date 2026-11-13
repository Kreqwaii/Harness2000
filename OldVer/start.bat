@echo off
setlocal enabledelayedexpansion
title Harness2000 Launcher
cd /d "%~dp0"

echo ========================================
echo         Launching Harness2000
echo ========================================

echo [1/3] Stopping previous instances...
taskkill /F /IM harness2000.exe >nul 2>&1

echo [2/3] Building backend...
pushd backend
cargo build
if errorlevel 1 (
    echo [error] backend build failed - frontend not started.
    popd
    pause
    exit /b 1
)
popd
echo [ok] backend built.

echo [3/3] Starting backend and frontend...
start "Harness2000 Backend" cmd /k ""%~dp0run-backend.bat""
start "Harness2000 Frontend" cmd /k "cd /d "%~dp0frontend" && npm run dev"

echo.
echo ========================================
echo  Backend:  http://127.0.0.1:8377
echo  Frontend: http://localhost:5173
echo ========================================
