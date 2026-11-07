# Harness2000 PowerShell Launcher
$ErrorActionPreference = 'SilentlyContinue'

Write-Host "========================================" -ForegroundColor Cyan
Write-Host "         Launching Harness2000          " -ForegroundColor Cyan
Write-Host "========================================" -ForegroundColor Cyan

# Stop old backend process if running
Stop-Process -Name harness2000 -Force -ErrorAction SilentlyContinue

Write-Host "[1/3] Starting Backend (Rust/Axum on :8377)..." -ForegroundColor Yellow
Start-Process cmd -ArgumentList '/k', "cd /d `"$PSScriptRoot\backend`" && cargo run" -WindowStyle Normal

Write-Host "[2/3] Starting Frontend (Vite/React on :5173)..." -ForegroundColor Yellow
Start-Process cmd -ArgumentList '/k', "cd /d `"$PSScriptRoot\frontend`" && npm run dev" -WindowStyle Normal

Write-Host "[3/3] Waiting for servers to initialize..." -ForegroundColor Yellow
Start-Sleep -Seconds 3

Write-Host "Opening http://localhost:5173 in default browser..." -ForegroundColor Green
Start-Process "http://localhost:5173"

Write-Host "Harness2000 is running!" -ForegroundColor Green
