@echo off
rem IPTV Rust server launcher (project root is the parent folder)
rem Restarts after 5 seconds if the server exits; log: rust\server.log
setlocal
cd /d "%~dp0"
rem Double-click (no args): relaunch through the VBS launcher with a hidden window.
if not "%~1"=="" goto main
wscript //nologo "%~dp0run-hidden.vbs"
exit /b 0
:main
"%SystemRoot%\System32\tasklist.exe" /FI "IMAGENAME eq iptv-server.exe" | "%SystemRoot%\System32\find.exe" /I "iptv-server.exe"
if not errorlevel 1 (
  echo IPTV server is already running.
  exit /b 0
)
:loop
"%~dp0target\release\iptv-server.exe" --root "%~dp0.." --port 18090 >> "%~dp0server.log" 2>&1
if errorlevel 2 (
  rem Port already in use.
  exit /b 0
)
rem Tray menu "Exit" writes quit.flag: do not restart after a requested shutdown.
if not exist "%~dp0quit.flag" goto restart
del "%~dp0quit.flag"
exit /b 0
:restart
ping -n 6 127.0.0.1 >nul
goto loop
