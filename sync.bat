@echo off
chcp 65001 >nul
rem Interactive wrapper: ask for two folders, show a preview, then ask before doing anything.
rem Tip: drag a folder from Explorer into this window to paste its path.
setlocal
cd /d "%~dp0"

if not exist "%~dp0mcm-cli.exe" (
  echo mcm-cli.exe 不在這個資料夾。請先執行 build.bat。
  pause
  exit /b 1
)

echo mcm 雙向同步：先預覽，你確認之後才會動檔案。
echo 被取代或被刪掉的舊版會放進各自資料夾的 .mc-recycle，不會真的刪除。
echo.
set /p A=資料夾 A（可以把資料夾拖進來）:
set /p B=資料夾 B:
echo.

"%~dp0mcm-cli.exe" sync %A% %B%
if errorlevel 2 (
  echo.
  echo 上面有錯誤，沒有動任何檔案。
  pause
  exit /b %errorlevel%
)

echo.
set /p GO=要照上面這樣同步嗎？輸入 yes 才會動手，其他任何輸入都結束:
if /i not "%GO%"=="yes" (
  echo 沒有動任何檔案。
  pause
  exit /b 0
)

echo.
"%~dp0mcm-cli.exe" sync %A% %B% --apply
echo.
pause
