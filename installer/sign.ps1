<#
.SYNOPSIS
Writes latest.json and latest.json.sig beside an installer. Attach all three files to the GitHub release.
#>
param(
    [Parameter(Mandatory)][string]$Setup,
    [Parameter(Mandatory)][string]$Version,
    [string]$Key = (Join-Path $env:USERPROFILE ".qwk-release\key.pem"),
    [string]$Url = "https://github.com/lightkuro/QwkTray-Model-Manager/releases/latest/download/QwkSetup.exe"
)
$ErrorActionPreference = "Stop"
$file = Get-Item -LiteralPath $Setup
$manifest = [ordered]@{
    version = $Version
    url     = $Url
    size    = $file.Length
    sha256  = (Get-FileHash -LiteralPath $file.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
} | ConvertTo-Json -Compress
$bytes = [Text.Encoding]::UTF8.GetBytes($manifest)
$ec = [System.Security.Cryptography.ECDsa]::Create()
$ec.ImportFromPem((Get-Content -LiteralPath $Key -Raw))
$signature = [Convert]::ToHexString($ec.SignData($bytes, [System.Security.Cryptography.HashAlgorithmName]::SHA256)).ToLowerInvariant()
[IO.File]::WriteAllBytes((Join-Path $file.DirectoryName "latest.json"), $bytes)
[IO.File]::WriteAllText((Join-Path $file.DirectoryName "latest.json.sig"), $signature)
