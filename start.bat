@echo off
setlocal enabledelayedexpansion
title Harness2000 Launcher
cd /d "%~dp0"

echo ========================================
echo         Launching Harness2000
echo ========================================

echo [1/2] Stopping any previous backend instances...
taskkill /F /IM harness2000.exe >nul 2>&1

echo [2/2] Starting Backend and Frontend...
start "Harness2000 Backend" cmd /k "cd /d "%~dp0backend" && cargo run"
start "Harness2000 Frontend" cmd /k "cd /d "%~dp0frontend" && npm run dev"

echo ========================================
echo  Backend:  http://127.0.0.1:8377
echo  Frontend: http://localhost:5173
echo ========================================
