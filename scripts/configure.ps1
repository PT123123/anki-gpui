$ErrorActionPreference = "Stop"
$repo = (Resolve-Path (Join-Path (Split-Path -Parent $MyInvocation.MyCommand.Path) "..")).Path
$root = (Resolve-Path (Join-Path $repo "..")).Path
$root = $root.Replace("\", "/")
$template = Get-Content (Join-Path $repo ".cargo/config.toml.example") -Raw
$rendered = $template.Replace("<anki-root>", $root)
Set-Content -Path (Join-Path $repo ".cargo/config.toml") -Value $rendered -Encoding ASCII
Write-Output "wrote $repo/.cargo/config.toml"
Write-Output "anki root: $root"
