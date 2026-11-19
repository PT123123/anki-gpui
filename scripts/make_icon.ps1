# 生成应用图标：午夜蓝圆角底 + 香槟金衬线 A 字标 → assets/app.ico（多尺寸 PNG-in-ICO）
# 用法：powershell -NoProfile -ExecutionPolicy Bypass -File scripts/make_icon.ps1
$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$repo = Split-Path -Parent $PSScriptRoot
$tmp = Join-Path $repo "assets\icon-tmp"
New-Item -ItemType Directory -Force -Path $tmp | Out-Null

function Draw-Icon([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap $size, $size
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.TextRenderingHint = [System.Drawing.Text.TextRenderingHint]::AntiAliasGridFit
    $g.Clear([System.Drawing.Color]::Transparent)

    $margin = [Math]::Max(1, [int]($size * 0.04))
    $radius = [int]($size * 0.22)
    $rect = New-Object System.Drawing.Rectangle $margin, $margin, ($size - 2 * $margin), ($size - 2 * $margin)

    # 午夜蓝圆角底（带一点垂直渐变：上深下浅的柔光材质）
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $radius * 2
    $path.AddArc($rect.X, $rect.Y, $d, $d, 180, 90)
    $path.AddArc($rect.Right - $d, $rect.Y, $d, $d, 270, 90)
    $path.AddArc($rect.Right - $d, $rect.Bottom - $d, $d, $d, 0, 90)
    $path.AddArc($rect.X, $rect.Bottom - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    $c1 = [System.Drawing.Color]::FromArgb(255, 30, 36, 44)
    $c2 = [System.Drawing.Color]::FromArgb(255, 20, 24, 30)
    $brush = New-Object System.Drawing.Drawing2D.LinearGradientBrush -ArgumentList $rect, $c1, $c2, ([single]90)
    $g.FillPath($brush, $path)

    # 发丝描边（香槟金 35%）
    $pen = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(90, 196, 174, 130)), `
        ([Math]::Max(1.0, $size * 0.02))
    $g.DrawPath($pen, $path)

    # 香槟金衬线 A 字标
    $fontSize = [int]($size * 0.58)
    $font = New-Object System.Drawing.Font ("Georgia", $fontSize, `
        [System.Drawing.FontStyle]::Regular, [System.Drawing.GraphicsUnit]::Pixel)
    $fmt = New-Object System.Drawing.StringFormat
    $fmt.Alignment = [System.Drawing.StringAlignment]::Center
    $fmt.LineAlignment = [System.Drawing.StringAlignment]::Center
    $ink = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(235, 201, 180, 138))
    $textRect = New-Object System.Drawing.RectangleF $rect.X, ($rect.Y - $size * 0.02), $rect.Width, $rect.Height
    $g.DrawString("A", $font, $ink, $textRect, $fmt)

    $g.Dispose()
    return $bmp
}

$pngs = @()
foreach ($size in 256, 64, 48, 32, 16) {
    $bmp = Draw-Icon $size
    $pngPath = Join-Path $tmp "icon-$size.png"
    $bmp.Save($pngPath, [System.Drawing.Imaging.ImageFormat]::Png)
    $bmp.Dispose()
    $pngs += ,@($size, $pngPath)
}

# ---- 打包 ICO（PNG-in-ICO，Vista+）----
$icoPath = Join-Path $repo "assets\app.ico"
$images = @()
foreach ($entry in $pngs) {
    $size = $entry[0]
    $bytes = [System.IO.File]::ReadAllBytes($entry[1])
    $images += ,@($size, $bytes)
}

$ms = New-Object System.IO.MemoryStream
$writer = New-Object System.IO.BinaryWriter $ms
$writer.Write([uint16]0)      # reserved
$writer.Write([uint16]1)      # type: icon
$writer.Write([uint16]$images.Count)
$offset = 6 + 16 * $images.Count
foreach ($entry in $images) {
    $size = $entry[0]
    $bytes = $entry[1]
    $side = if ($size -ge 256) { 0 } else { $size }
    $writer.Write([byte]$side)          # width (0 = 256)
    $writer.Write([byte]$side)          # height
    $writer.Write([byte]0)              # palette
    $writer.Write([byte]0)              # reserved
    $writer.Write([uint16]1)            # planes
    $writer.Write([uint16]32)           # bpp
    $writer.Write([uint32]$bytes.Length)
    $writer.Write([uint32]$offset)
    $offset += $bytes.Length
}
foreach ($entry in $images) {
    $writer.Write($entry[1])
}
$writer.Flush()
[System.IO.File]::WriteAllBytes($icoPath, $ms.ToArray())
$writer.Dispose(); $ms.Dispose()
Remove-Item $tmp -Recurse -Force

Write-Output "ICO $icoPath $((Get-Item $icoPath).Length) bytes"
