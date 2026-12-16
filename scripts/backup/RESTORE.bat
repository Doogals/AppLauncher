@echo off
rem Double-click to restore TakeOff on this PC. See RESTORE.md.
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0restore.ps1" %*
echo.
pause
