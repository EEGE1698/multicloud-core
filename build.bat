@echo off
rem Build mcm.exe (window app) and mcm-cli.exe (command line), then copy both next to this file.
rem Needs: Rust (https://rustup.rs) + "Desktop development with C++" build tools + WebView2 (built into Windows 11).
rem First build downloads libraries from crates.io (internet needed) and takes several minutes.
setlocal
cd /d "%~dp0"

where cargo >nul 2>nul
if errorlevel 1 (
  echo [ERROR] cargo not found. Install Rust from https://rustup.rs and open a NEW terminal.
  pause
  exit /b 1
)

echo Updating Rust (needs 1.95 or newer)...
rustup update stable >nul 2>nul

cargo build --release -p mcm-gui -p mcm
if errorlevel 1 (
  echo.
  echo [ERROR] Build failed. If you see "link.exe not found", install the C++ build tools:
  echo         Visual Studio Installer ^> Build Tools 2022 ^> Modify ^> "Desktop development with C++"
  pause
  exit /b 1
)

copy /y "target\release\mcm.exe" "%~dp0mcm.exe" >nul
if errorlevel 1 goto copyfail
copy /y "target\release\mcm-cli.exe" "%~dp0mcm-cli.exe" >nul
if errorlevel 1 goto copyfail

echo.
echo OK:
echo   %~dp0mcm.exe       (double-click: window app)
echo   %~dp0mcm-cli.exe   (command line)
pause
exit /b 0

:copyfail
echo [ERROR] Could not copy the exe files next to build.bat. Is mcm.exe still running?
pause
exit /b 1
