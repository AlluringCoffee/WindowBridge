@echo off
setlocal
rem WindowBridge uninstaller (Windows). Run from the WindowBridge folder.
set "HERE=%~dp0"
if exist "%HERE%windowbridge-ui.exe" (
    echo Stopping WindowBridge, restoring parked windows and removing autostart...
    "%HERE%windowbridge-ui.exe" --do uninstall-cleanup
) else (
    echo windowbridge-ui.exe not found next to this script; skipping cleanup step.
)
echo.
echo Your pairing identity and settings are kept unless you remove them:
echo    %APPDATA%\WindowBridge
echo    %LOCALAPPDATA%\WindowBridge
set /p PURGE=Delete these settings too? (y/N): 
if /i "%PURGE%"=="y" (
    rmdir /s /q "%APPDATA%\WindowBridge"
    rmdir /s /q "%LOCALAPPDATA%\WindowBridge"
    echo Settings removed.
) else (
    echo Settings kept.
)
echo.
echo WindowBridge does not install anything else. You can now delete this folder:
echo    %HERE%
pause
