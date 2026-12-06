# 自检辅助：把目标窗口临时设为 TOPMOST 再截图，避免被其他窗口遮挡。
#
# 用法（由上层脚本调用）：
#   powershell -NoProfile -ExecutionPolicy Bypass -File topmost-shot.ps1 -Title "WebDAV Mount" -Shot <shot.exe> -Out <out.bmp>
#
# SetForegroundWindow 在后台进程里经常被系统拒绝，所以改用 SetWindowPos(HWND_TOPMOST)，
# 它不需要前台权限，置顶后 BitBlt 一定能抓到目标窗口。

param(
    [Parameter(Mandatory = $true)][string]$Title,
    [Parameter(Mandatory = $true)][string]$Shot,
    [Parameter(Mandatory = $true)][string]$Out
)

$ErrorActionPreference = 'Stop'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;

public static class Win {
    [DllImport("user32.dll", CharSet = CharSet.Unicode)]
    public static extern IntPtr FindWindow(string cls, string title);

    [DllImport("user32.dll")]
    public static extern bool SetWindowPos(IntPtr hwnd, IntPtr after,
        int x, int y, int cx, int cy, uint flags);
}
'@

$HWND_TOPMOST    = [IntPtr](-1)
$HWND_NOTOPMOST  = [IntPtr](-2)
# SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE
$FLAGS = 0x0001 -bor 0x0002 -bor 0x0010

$hwnd = [Win]::FindWindow($null, $Title)
if ($hwnd -eq [IntPtr]::Zero) {
    Write-Error "找不到标题为 '$Title' 的窗口"
    exit 1
}

[Win]::SetWindowPos($hwnd, $HWND_TOPMOST, 0, 0, 0, 0, $FLAGS) | Out-Null
Start-Sleep -Milliseconds 700
try {
    & $Shot $Out title $Title
} finally {
    [Win]::SetWindowPos($hwnd, $HWND_NOTOPMOST, 0, 0, 0, 0, $FLAGS) | Out-Null
}
