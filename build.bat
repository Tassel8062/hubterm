@echo off
setlocal
cd /d "%~dp0"
echo === HubTerm build ===
where cargo >nul 2>nul || (echo Rust is not installed. See README.md, "Build on Windows". & pause & exit /b 1)
where npm   >nul 2>nul || (echo Node.js is not installed. See README.md, "Build on Windows". & pause & exit /b 1)
call npm install || (pause & exit /b 1)
call npm run tauri build || (echo. & echo BUILD FAILED - check the error above. & pause & exit /b 1)
copy /y "target\release\hubterm.exe" "HubTerm.exe" >nul
for %%f in ("target\release\bundle\nsis\*.exe") do copy /y "%%f" . >nul
for %%f in ("target\release\bundle\msi\*.msi") do copy /y "%%f" . >nul
echo.
echo Done. HubTerm.exe (portable) and the installer are in this folder.
explorer .
pause
