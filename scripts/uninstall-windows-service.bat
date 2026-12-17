@echo off
setlocal
title Wodenbase Windows Service Uninstaller
net session >nul 2>&1
if not "%errorlevel%"=="0" (
  echo Administrator privileges are required. Requesting elevation...
  powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)
set "PS=%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"
"%PS%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-windows-service.ps1" -InteractiveUninstall
set "RC=%ERRORLEVEL%"
echo.
if not "%RC%"=="0" (
  echo Uninstall command failed with exit code %RC%.
) else (
  echo Uninstall finished.
)
pause
endlocal & exit /b %RC%
