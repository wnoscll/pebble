@echo off
title Pebble
echo.
if not exist "%~dp0files\setup.ps1" goto packed
set "PEBBLE_SETUP=%~dp0files\setup.ps1"
powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "try { & $env:PEBBLE_SETUP } catch { Write-Host ('  ' + $_.Exception.Message) -ForegroundColor Red; exit 1 }"
goto end
:packed
echo   This is still inside the zip. Close this window, right-click the zip,
echo   choose "Extract All", and start this file in the new folder.
:end
echo.
pause
