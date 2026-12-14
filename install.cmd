@echo off
setlocal
chcp 65001 >nul 2>&1

set "SCRIPT_DIR=%~dp0"
set "PS_SCRIPT=%SCRIPT_DIR%scripts\install.ps1"

if not exist "%PS_SCRIPT%" (
    echo [ERROR] Installer script not found: "%PS_SCRIPT%"
    pause
    exit /b 1
)

powershell.exe -NoProfile -ExecutionPolicy Bypass -File "%PS_SCRIPT%" %*
set "EXIT_CODE=%ERRORLEVEL%"

echo.
if "%EXIT_CODE%"=="0" (
    echo GemLatch setup finished.
) else (
    echo GemLatch setup exited with code %EXIT_CODE%.
)

echo %CMDCMDLINE% | find /i "/c" >nul
if not errorlevel 1 (
    echo.
    pause
)

exit /b %EXIT_CODE%
