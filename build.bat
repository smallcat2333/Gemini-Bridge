@echo off
cd /d "%~dp0"
where pwsh >nul 2>nul
if %errorlevel%==0 (
    pwsh -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" %*
) else (
    powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0build.ps1" %*
)
if errorlevel 1 (
    echo.
    echo Build failed, exit code %errorlevel%.
    pause
    exit /b %errorlevel%
)
echo.
echo Done. This window closes in 5 seconds.
timeout /t 5 >nul 2>nul || ver >nul
