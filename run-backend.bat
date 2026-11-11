@echo off
setlocal
title Harness2000 Backend
cd /d "%~dp0backend"

echo [build] compiling backend...
cargo build
if errorlevel 1 (
    echo [error] build failed, backend not started.
    pause
    exit /b 1
)

echo [run] starting backend on 127.0.0.1:8377...
cargo run --quiet
echo.
echo [exit] backend stopped. Press any key to close.
pause >nul
