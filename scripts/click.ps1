﻿# 向 anki-gpui 主窗口 PostMessage 模拟左键点击（不移动鼠标、不抢焦点）。用法：
#   powershell -NoProfile -ExecutionPolicy Bypass -File scripts/click.ps1 <x> <y>
# 坐标是**客户区**像素。可选 -Double 双击。
param(
    [Parameter(Mandatory = $true)][int]$X,
    [Parameter(Mandatory = $true)][int]$Y,
    [switch]$Double
)

$ErrorActionPreference = "Stop"
Add-Type @"
using System;
using System.Runtime.InteropServices;
public class WinClick {
    [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr hwnd, uint msg, IntPtr wParam, IntPtr lParam);
    [DllImport("user32.dll")] public static extern bool GetClientRect(IntPtr hwnd, out RECT rect);
    [StructLayout(LayoutKind.Sequential)] public struct RECT { public int Left, Top, Right, Bottom; }
}
"@

$process = Get-Process "anki-gpui" -ErrorAction Stop | Where-Object { $_.MainWindowHandle -ne 0 } | Select-Object -First 1
$hwnd = $process.MainWindowHandle
$rect = New-Object WinClick+RECT
[WinClick]::GetClientRect($hwnd, [ref]$rect) | Out-Null
$lparam = [IntPtr](($Y -shl 16) -bor ($X -band 0xFFFF))
[uint32]$wmDown = 0x0002  # WM_LBUTTONDOWN
[uint32]$wmUp = 0x0004    # WM_LBUTTONUP
[WinClick]::PostMessage($hwnd, $wmDown, [IntPtr]1, $lparam) | Out-Null
Start-Sleep -Milliseconds 60
[WinClick]::PostMessage($hwnd, $wmUp, [IntPtr]0, $lparam) | Out-Null
if ($Double) {
    Start-Sleep -Milliseconds 60
    [WinClick]::PostMessage($hwnd, $wmDown, [IntPtr]1, $lparam) | Out-Null
    Start-Sleep -Milliseconds 60
    [WinClick]::PostMessage($hwnd, $wmUp, [IntPtr]0, $lparam) | Out-Null
}
Write-Output "CLICKED ${X},${Y} (client $($rect.Right - $($rect.Left))x$($rect.Bottom - $($rect.Top)))"
