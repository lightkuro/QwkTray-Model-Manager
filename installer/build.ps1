<#
.SYNOPSIS
Builds QwkSetup.exe: QwkTray and QwkChat in one installer. Needs PowerShell 7 and Inno Setup (https://jrsoftware.org/isinfo.php).

.EXAMPLE
installer\build.ps1
.EXAMPLE
installer\build.ps1 -ChatProject D:\code\QwkChat-Multimodal
#>
param(
    [string]$ChatProject = "",
    # for trying the installer while your own QwkTray is running
    [switch]$Test
)
$ErrorActionPreference = "Stop"
$tray = Split-Path $PSScriptRoot -Parent
if (-not $ChatProject) {
    $ChatProject = "QwkChat-Multimodal", "qwen-chat" | ForEach-Object { Join-Path (Split-Path $tray -Parent) $_ } |
        Where-Object { Test-Path (Join-Path $_ "Cargo.toml") } | Select-Object -First 1
    if (-not $ChatProject) { throw "QwkChat's source wasn't found beside this folder: pass -ChatProject <folder>" }
}
$chat = (Resolve-Path $ChatProject).Path

$iscc = @(
    (Get-Command ISCC.exe -ErrorAction SilentlyContinue).Source
    foreach ($root in "$env:LOCALAPPDATA\Programs", ${env:ProgramFiles}, ${env:ProgramFiles(x86)}) {
        foreach ($v in 7, 6) { Join-Path $root "Inno Setup $v\ISCC.exe" }
    }
) | Where-Object { $_ -and (Test-Path $_) } | Select-Object -First 1
if (-not $iscc) { throw "Inno Setup isn't installed: https://jrsoftware.org/isdl.php" }

& (Join-Path $tray "tools\release.ps1") -Project $tray
& (Join-Path $tray "tools\release.ps1") -Project $chat

$version = (Select-String -Path (Join-Path $tray "Cargo.toml") -Pattern '^version = "(.+)"').Matches[0].Groups[1].Value
$out = Join-Path $tray "target\installer"
$flags = @("/Qp", "/DTrayDir=$tray", "/DChatDir=$chat", "/DOutDir=$out", "/DVersion=$version")
if ($Test) { $flags += "/DTest" }
& $iscc @flags (Join-Path $PSScriptRoot "qwk.iss")
if ($LASTEXITCODE) { throw "Inno Setup failed" }
# what the app's "Check for updates" reads
if (-not $Test) {
    & (Join-Path $PSScriptRoot "sign.ps1") -Setup (Join-Path $out "QwkSetup.exe") -Version $version
    Write-Host "Attach QwkSetup.exe, latest.json and latest.json.sig to the release, tagged v$version."
}
Write-Host ("{0}  {1:N1} MB" -f (Join-Path $out "QwkSetup.exe"), ((Get-Item (Join-Path $out "QwkSetup.exe")).Length / 1MB))
