@echo off
chcp 65001 >nul
setlocal
cd /d "%~dp0"
set "PS1=%~dp0dev\lansync-rs\scripts\run-tests.ps1"
echo ============================================
echo   LanSync 本地测试（可能要几分钟，别关窗口）
echo ============================================
echo.
if not exist "%PS1%" (
  echo [错误] 找不到测试脚本：%PS1%
  echo 请确认项目目录完整。
  echo.
  pause
  exit /b 1
)
powershell -NoProfile -ExecutionPolicy Bypass -File "%PS1%"
echo.
echo ============================================
echo   窗口结束。结果已存到项目 .runtime\runs\ 下，
echo   Claude 可以直接读取，你只需回一句“跑完了”。
echo ============================================
pause