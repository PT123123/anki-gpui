# 向 anki-gpui 主窗口 PostMessage 模拟按键（不抢焦点）。用法：
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/key.ps1 <VK码> [次数]
# VK_SPACE=0x20, '1'-'9'=0x31-0x39
param(
    [Parameter(Mandatory = $true)][int]$Vk,
    [int]$Times = 1
)

$ErrorActionPreference = "Stop"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinKey {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
}
"@

Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinSend {
    [DllImport("user32.dll")] public static extern bool SetForegroundWindow(IntPtr hwnd);
    [DllImport("user32.dll")] public static extern void keybd_event(byte vk, byte scan, uint flags, UIntPtr extra);
}
"@
$process = Get-Process "anki-gpui" -ErrorAction Stop | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
$hwnd = $process.MainWindowHandle
[WinSend]::SetForegroundWindow($hwnd) | Out-Null
Start-Sleep -Milliseconds 300
for ($i = 0; $i -lt $Times; $i++) {
    [WinSend]::keybd_event([byte]$Vk, 0, 0, [UIntPtr]::Zero)
    Start-Sleep -Milliseconds 60
    [WinSend]::keybd_event([byte]$Vk, 0, 2, [UIntPtr]::Zero)  # KEYEVENTF_KEYUP
    Start-Sleep -Milliseconds 280
}
Write-Output "KEY-SENT $Vk x$Times"
