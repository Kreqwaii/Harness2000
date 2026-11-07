@echo off
title Harness2000 Stopper
cd /d "%~dp0"

echo Stopping Harness2000 backend...
taskkill /F /IM harness2000.exe >nul 2>&1

echo Stopped.
