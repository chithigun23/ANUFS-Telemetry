@echo off
rem Build the logger and flash it. See flash-logger.ps1 for what it does.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0flash-logger.ps1" %*
if errorlevel 1 pause
