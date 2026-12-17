@echo off
setlocal
pushd "%~dp0"
chcp 65001 >nul
echo [1/2] Building per-monitor-desk (Release, 无控制台静默版)...
cargo build --release
if %ERRORLEVEL% neq 0 (
    set "BUILD_ERR=%ERRORLEVEL%"
    echo.
    echo [ERROR] 编译失败，请检查 Rust 工具链或查看上方报错信息。
    popd
    pause
    exit /b %BUILD_ERR%
)

echo.
echo [2/2] 编译成功！输出文件：
dir /-c target\release\per-monitor-desk.exe | findstr "per-monitor-desk.exe"
echo.
echo 路径: %CD%\target\release\per-monitor-desk.exe
popd
pause
