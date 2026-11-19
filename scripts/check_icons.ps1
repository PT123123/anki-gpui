# 图标一致性检查：
#   1. ui.rs 里每个 icon(...) / disclosure(...) 用到的名字，都必须存在于 icons.rs 的 ICONS 表；
#   2. 每份 SVG 必须是合法 XML，并且带 viewBox（GPUI 按 viewBox 等比缩放）；
#   3. ICONS 表里不能有重复路径。
# 用法：powershell -NoProfile -ExecutionPolicy Bypass -File scripts/check_icons.ps1
# 退出码 0 = 全绿；1 = 有问题。
$ErrorActionPreference = "Stop"
Set-Location (Split-Path -Parent $PSScriptRoot)

$iconsSource = Get-Content src\icons.rs -Raw -Encoding UTF8
$uiSource = Get-Content src\ui.rs -Raw -Encoding UTF8

# ---- ICONS 表：("ui/<name>.svg", r#"..."#) ----
$entryPattern = '\(\s*(?://[^\n]*\n\s*)*"(?<path>[^"]+)"\s*,\s*r#"(?<svg>.*?)"#\s*,?\s*\)'
$table = @{}
$duplicates = @()
foreach ($entry in [regex]::Matches($iconsSource, $entryPattern, 'Singleline')) {
    $path = $entry.Groups['path'].Value
    if ($table.ContainsKey($path)) { $duplicates += $path }
    $table[$path] = $entry.Groups['svg'].Value
}
Write-Output "src/icons.rs: $($table.Count) icons"

$problems = @()
if ($duplicates.Count) { $problems += "duplicate paths: $($duplicates -join ', ')" }

foreach ($path in $table.Keys) {
    try {
        [xml]$document = $table[$path]
        if (-not $document.DocumentElement.HasAttribute('viewBox')) {
            $problems += "missing viewBox: $path"
        }
    } catch {
        $problems += "malformed SVG ${path}: $($_.Exception.Message)"
    }
}

# ---- ui.rs 里的 icon(...) 调用（第一个实参可能直接是名字，也可能先存进变量）----
$used = @{}
foreach ($call in [regex]::Matches($uiSource, '\bicon\(')) {
    $start = $call.Index + $call.Length
    $depth = 1
    $i = $start
    while ($i -lt $uiSource.Length -and $depth -gt 0) {
        $char = $uiSource[$i]
        if ($char -eq '(') {
            $depth++
        } elseif ($char -eq ')') {
            $depth--
        } elseif ($char -eq '"') {
            $i++
            while ($i -lt $uiSource.Length -and $uiSource[$i] -ne '"') {
                if ($uiSource[$i] -eq '\') { $i++ }
                $i++
            }
        }
        $i++
    }
    $argument = $uiSource.Substring($start, $i - $start - 1)
    foreach ($name in [regex]::Matches($argument, '"([^"]+)"')) {
        $used[$name.Groups[1].Value] = $true
    }
}
# disclosure() 在 chevron-right / chevron-down 之间切换
foreach ($pair in [regex]::Matches($uiSource, 'if collapsed \{ "([^"]+)" \} else \{ "([^"]+)" \}')) {
    $used[$pair.Groups[1].Value] = $true
    $used[$pair.Groups[2].Value] = $true
}

$missing = @()
foreach ($name in $used.Keys) {
    if (-not $table.ContainsKey("ui/$name.svg")) { $missing += $name }
}
$missing = @($missing | Sort-Object)
if ($missing.Count) { $problems += "icon() uses names absent from the table: $($missing -join ', ')" }

# 有些图标名先存进变量再传给 icon()（例如双链面板的箭头），
# 所以"有没有被引用"要看整个 ui.rs 里有没有出现过这个字面量。
$unused = @()
foreach ($path in $table.Keys) {
    $name = $path.Substring(3, $path.Length - 7)
    $literal = '"' + $name + '"'
    if (-not $uiSource.Contains($literal)) { $unused += $name }
}
$unused = @($unused | Sort-Object)

Write-Output "used: $($used.Count) distinct names"
if ($unused.Count) {
    Write-Output "declared but not referenced yet: $($unused -join ', ')"
} else {
    Write-Output "declared but not referenced yet: none"
}

if ($problems.Count) {
    Write-Output ""
    Write-Output "FAILED:"
    foreach ($problem in $problems) { Write-Output "  $problem" }
    exit 1
}
Write-Output ""
Write-Output "OK"
