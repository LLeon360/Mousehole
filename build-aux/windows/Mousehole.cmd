@echo off
rem Starts Mousehole and writes its log to mousehole.log in this folder.
cd /d "%~dp0"
move /y mousehole.log mousehole-previous.log >nul 2>&1
rem The log cannot be moved while Mousehole is running. Starting it again opens its window.
set LOG=mousehole.log
if exist mousehole.log set LOG=mousehole-second-start.log
bin\mousehole.exe %* >"%LOG%" 2>&1
