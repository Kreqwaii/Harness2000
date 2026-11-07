@echo off
setlocal enabledelayedexpansion
title Harness2000 Launcher
cd /d "%~dp0"

echo ========================================
echo         Launching Harness2000
echo ========================================

echo [1/3] Stopping any previous backend instances...
taskkill /F /IM harness2000.exe >nul 2>&1

echo [2/3] Starting Backend (Rust/Axum on http://127.0.0.1:8377)...
start "Harness2000 Backend" cmd /k "cd /d "%~dp0backend" && cargo run"

echo [3/3] Starting Frontend (Vite/React on http://localhost:5173)...
start "Harness2000 Frontend" cmd /k "cd /d "%~dp0frontend" && npm run dev"

echo Waiting for servers to start...
timeout /t 3 /nobreak >nul

echo Opening browser at http://localhost:5173 ...
start http://localhost:5173

echo ========================================
echo  Harness2000 started successfully!
echo ========================================
