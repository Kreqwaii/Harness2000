@echo off
setlocal
set "SUPERVISOR_PID_FILE=%~dp0backend\target\debug\.supervisor.pid"
if exist "%SUPERVISOR_PID_FILE%" (
    for /f "usebackq delims=" %%p in ("%SUPERVISOR_PID_FILE%") do (
        taskkill /F /PID %%p >nul 2>&1
    )
    del /F /Q "%SUPERVISOR_PID_FILE%" >nul 2>&1
)
taskkill /F /IM harness2000.exe >nul 2>&1
for /f "tokens=5" %%a in ('netstat -ano ^| findstr ":5173 " ^| findstr "LISTENING"') do (
    taskkill /F /PID %%a >nul 2>&1
)
echo Harness2000 processes stopped.
endlocal
