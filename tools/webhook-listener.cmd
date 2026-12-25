@echo off
setlocal
set "DIR=%~dp0"
set "NODE="

for /f "delims=" %%i in ('where node 2^>nul') do if not defined NODE set "NODE=%%i"

if not defined NODE (
  for /f "delims=" %%i in ('dir /b /o-d "%USERPROFILE%\.workbuddy\binaries\node\versions\*\node.exe" 2^>nul') do if not defined NODE set "NODE=%USERPROFILE%\.workbuddy\binaries\node\versions\%%i"
)

if not defined NODE (
  for %%p in ("D:\scoop\apps\nodejs\current\node.exe" "C:\Program Files\nodejs\node.exe") do (
    if not defined NODE if exist %%~p set "NODE=%%~p"
  )
)

if not defined NODE (
  echo Node.js not found. Please install Node.js or add it to PATH.
  exit /b 1
)

start "" /min "%NODE%" "%DIR%webhook-listener.mjs" --port 19317 --mirrors "%DIR%builtin-mirrors.json"
