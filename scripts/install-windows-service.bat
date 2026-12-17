@echo off
setlocal
title Wodenbase Windows Service Installer
net session >nul 2>&1
if not "%errorlevel%"=="0" (
  echo Administrator privileges are required. Requesting elevation...
  powershell -NoProfile -ExecutionPolicy Bypass -Command "Start-Process -FilePath '%~f0' -Verb RunAs"
  exit /b
)
set "PS=%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe"
"%PS%" -NoProfile -ExecutionPolicy Bypass -File "%~dp0install-windows-service.ps1" -Interactive
set "RC=%ERRORLEVEL%"
echo.
if not "%RC%"=="0" (
  echo Installation command failed with exit code %RC%.
) else (
  echo Installation finished.
)
pause
endlocal & exit /b %RC%
