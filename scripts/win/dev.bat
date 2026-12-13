@echo off
setlocal
REM Development mode with hot reload
REM Opens 2 terminals: backend (port 3000) + Vite dev server (port 5173)
REM Use http://localhost:5173 for frontend with hot reload
for %%I in ("%~dp0..\..") do set "ROOT_DIR=%%~fI"
cd /d "%ROOT_DIR%"
call :ensure_node || exit /b 1
echo.
echo === Starting DEV mode ===
echo Backend:  http://localhost:3000
echo Frontend: http://localhost:5173  (use this for hot reload)
echo.
start "Backend (port 3000)" /D "%ROOT_DIR%" cmd /k "set ALLOWED_HOSTS=localhost:5173,127.0.0.1:5173,[::1]:5173&& node --max-http-header-size=65536 server.js"
timeout /t 2 /nobreak >nul
start "Frontend dev (port 5173)" /D "%ROOT_DIR%\client" cmd /k "npm.cmd run dev"
echo.
echo Two windows opened. Close them to stop.
timeout /t 3 /nobreak >nul
exit /b 0

:ensure_node
where node >nul 2>nul && exit /b 0
for /f "usebackq delims=" %%P in (`%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -Command "$s=New-Object System.Collections.Generic.HashSet[string]([StringComparer]::OrdinalIgnoreCase); $r=@(); foreach($x in (($env:Path+';'+[Environment]::GetEnvironmentVariable('Path','Machine')+';'+[Environment]::GetEnvironmentVariable('Path','User')) -split ';')){ $t=$x.Trim(); if($t -and $s.Add($t.TrimEnd('\'))){ $r+=$t } }; [string]::Join(';',$r)" 2^>nul`) do set "PATH=%%P"
where node >nul 2>nul && exit /b 0
for %%D in ("%ProgramFiles%\nodejs" "%ProgramFiles(x86)%\nodejs" "%LOCALAPPDATA%\Programs\nodejs" "%NVM_SYMLINK%" "%USERPROFILE%\.volta\bin" "%USERPROFILE%\scoop\shims") do (
    if exist "%%~D\node.exe" call :prepend_path "%%~D"
)
where node >nul 2>nul && exit /b 0
echo.
echo [ERROR] Node.js was not found.
echo Please install Node.js 20+ from https://nodejs.org/ and run this script again.
pause
exit /b 1

:prepend_path
if "%~1"=="" exit /b 0
set "PATH=%~1;%PATH%"
exit /b 0
