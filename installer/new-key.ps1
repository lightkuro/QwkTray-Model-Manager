<#
.SYNOPSIS
Makes the key that signs releases, once. The app only installs updates signed with it.

Keep a copy of the key file somewhere safe and never upload it. If it's lost, make a new one and publish a version that
carries it: people then have to install that one by hand.
#>
param([string]$Key = (Join-Path $env:USERPROFILE ".qwk-release\key.pem"))
$ErrorActionPreference = "Stop"
if (Test-Path $Key) { throw "$Key is already there. It's the only copy of your release key, so it isn't replaced." }
New-Item -ItemType Directory -Force (Split-Path $Key -Parent) | Out-Null
$ec = [System.Security.Cryptography.ECDsa]::Create([System.Security.Cryptography.ECCurve+NamedCurves]::nistP256)
Set-Content -LiteralPath $Key -Value $ec.ExportPkcs8PrivateKeyPem() -NoNewline
$q = $ec.ExportParameters($false).Q
Write-Host "Key written to $Key"
Write-Host "Public half, for KEY in src/update.rs:"
Write-Host (((@($q.X) + @($q.Y)) | ForEach-Object { "0x{0:x2}" -f $_ }) -join ", ")
