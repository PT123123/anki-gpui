# 打包 anki-gpui 的 dist 产物：out/dist/anki-gpui/{anki-gpui.exe, anki-gpui-probe.exe, LICENSE, README.md}
#
# 新鲜度检查（对齐 anki-qt package.ps1 的纪律）：release exe 的 mtime 必须**新于**
# 全部 src/**、Cargo.toml、Cargo.lock——否则抛错退出，防止"旧 exe 打进新包"。
# buildhash/mtime 都不动就不算证据（AGENTS.md 教训：产物没重链就不算新鲜）。

$ErrorActionPreference = "Stop"

$repo = Split-Path -Parent $PSScriptRoot
$targetExe = Join-Path $repo "..\anki-desktop\out\rust\release\anki-gpui.exe"
$targetProbe = Join-Path $repo "..\anki-desktop\out\rust\release\anki-gpui-probe.exe"
$dist = Join-Path $repo "out\dist\anki-gpui"

if (-not (Test-Path $targetExe)) {
    throw "release exe 不存在：$targetExe —— 先跑 just release"
}

# ---- 新鲜度：exe 必须新于所有源文件 ----
$exeTime = (Get-Item $targetExe).LastWriteTimeUtc
$stale = @()
foreach ($path in @(
    (Join-Path $repo "src"),
    (Join-Path $repo "Cargo.toml"),
    (Join-Path $repo "Cargo.lock"),
    (Join-Path $repo "..\anki-qt\backend\src"),
    (Join-Path $repo "..\anki-qt\backend\Cargo.toml")
)) {
    if (-not (Test-Path $path)) { continue }
    Get-ChildItem $path -Recurse -File | ForEach-Object {
        if ($_.LastWriteTimeUtc -gt $exeTime) {
            $stale += $_.FullName
        }
    }
}
if ($stale.Count -gt 0) {
    throw "release exe 比这些源文件旧（先 just release 再打包）：`n" + ($stale | Select-Object -First 10 | Out-String)
}

# ---- 组装 dist ----
New-Item -ItemType Directory -Force -Path $dist | Out-Null
Copy-Item $targetExe $dist -Force
if (Test-Path $targetProbe) { Copy-Item $targetProbe $dist -Force }
Copy-Item (Join-Path $repo "LICENSE") $dist -Force
Copy-Item (Join-Path $repo "README.md") $dist -Force

$version = (Select-String -Path (Join-Path $repo "Cargo.toml") -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$stamp = Join-Path $dist "version.txt"
Set-Content -Path $stamp -Value "anki-gpui $version`npacked: $(Get-Date -Format 'yyyy-MM-dd HH:mm:ss')"

Write-Output "PACKAGED $($dist)"
Write-Output "exe: $((Get-Item (Join-Path $dist 'anki-gpui.exe')).Length) bytes"
