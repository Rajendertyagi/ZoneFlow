@echo off
setlocal EnableExtensions

rem ============================================================
rem  ZoneFlow portable package builder
rem  Creates a single self-contained folder (exe + dist) that can
rem  be copied to any machine and run with screenlayout.exe.
rem ============================================================

set "ROOT=%~dp0"
set "OUT=%ROOT%ZoneFlow-portable"
set "EXE=%ROOT%target\release\screenlayout.exe"
set "DIST=%ROOT%dist"

echo.
echo === ZoneFlow portable package ===
echo.

if not exist "%EXE%" (
  echo ERROR: release executable not found:
  echo   %EXE%
  echo Build it first with:  cargo build --release
  echo.
  exit /b 1
)

if not exist "%DIST%\index.html" (
  echo ERROR: embedded assets not found in:
  echo   %DIST%
  echo Build the frontend and sync dist/ first.
  echo.
  exit /b 1
)

echo Removing old package folder (if any)...
if exist "%OUT%" rmdir /s /q "%OUT%" 2>nul
if exist "%OUT%" (
  echo ERROR: could not remove existing folder:
  echo   %OUT%
  echo Close any program using it and try again.
  echo.
  exit /b 1
)

echo Creating folder: %OUT%
mkdir "%OUT%" 2>nul || goto :fail
mkdir "%OUT%\dist" 2>nul || goto :fail

echo Copying executable...
copy /y "%EXE%" "%OUT%\screenlayout.exe" >nul 2>&1 || goto :fail

echo Copying dist assets...
xcopy /e /i /y /q /h "%DIST%\*" "%OUT%\dist\" >nul 2>&1 || goto :fail

echo.
echo === Done ===
echo Portable folder: %OUT%
echo.
echo Contents:
dir /b "%OUT%"
echo.
echo Copy the whole "ZoneFlow-portable" folder anywhere and run
echo screenlayout.exe from inside it.
echo.
exit /b 0

:fail
echo.
echo ERROR: packaging failed. Check paths and permissions.
echo.
exit /b 1
