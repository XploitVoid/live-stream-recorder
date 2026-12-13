@echo off
setlocal
REM Build the client AND start the server in one go
REM Use this for: edit -> see results in one click
for %%I in ("%~dp0..\..") do set "ROOT_DIR=%%~fI"
cd /d "%ROOT_DIR%"
call :ensure_node || exit /b 1
echo.
echo === [1/2] Building client ===
echo.
call npm.cmd --prefix client run build
if errorlevel 1 (
    echo.
    echo [ERROR] Build failed
    pause
    exit /b 1
)
echo.
echo === [2/2] Starting server ===
echo Open: http://localhost:3000
echo Press Ctrl+C to stop
echo.
node --max-http-header-size=65536 server.js
set "EXIT_CODE=%errorlevel%"
if not "%EXIT_CODE%"=="0" (
    echo.
    echo [ERROR] Server exited with code %EXIT_CODE%
    pause
)
exit /b %EXIT_CODE%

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
