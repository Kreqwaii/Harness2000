# Harness2000 PowerShell Launcher
$ErrorActionPreference = 'SilentlyContinue'

Write-Host "========================================" -ForegroundColor Cyan
Write-Host "         Launching Harness2000          " -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan

# Stop old backend process if running
Stop-Process -Name harness2000 -Force -ErrorAction SilentlyContinue

Write-Host "Starting Backend (Rust/Axum on :8377)..." -ForegroundColor Yellow
Start-Process cmd -ArgumentList '/k', "cd /d `"$PSScriptRoot\backend`" && cargo run" -WindowStyle Normal

Write-Host "Starting Frontend (Vite/React on :5173)..." -ForegroundColor Yellow
Start-Process cmd -ArgumentList '/k', "cd /d `"$PSScriptRoot\frontend`" && npm run dev" -WindowStyle Normal

Write-Host "========================================" -ForegroundColor Cyan
Write-Host " Backend:  http://127.0.0.1:8377" -ForegroundColor Green
Write-Host " Frontend: http://localhost:5173" -ForegroundColor Green
Write-Host "========================================" -ForegroundColor Cyan
