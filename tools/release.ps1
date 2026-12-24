<#
.SYNOPSIS
Builds a release program without this PC's folder names in it, and checks that.

.DESCRIPTION
A normal release build holds the full path of many source files (for error messages), and so the name of the Windows
account that built it. This one replaces those paths with short ones, then searches the finished program for the user
folder and fails if it's still there. It builds in a target folder of its own, so normal builds stay as they are.

Works for any Cargo project: copy it, or point -Project at one.

.EXAMPLE
tools\release.ps1
.EXAMPLE
tools\release.ps1 -Project ..\other-app -Features "one two"
#>
param(
    [string]$Project = (Split-Path $PSScriptRoot -Parent),
    [string]$Features = "",
    [string]$TargetDir = ""
)
$ErrorActionPreference = "Stop"
$Project = (Resolve-Path $Project).Path
if (-not $TargetDir) { $TargetDir = Join-Path $Project "target\public" }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE ".cargo" }

# from, to: rustc uses the last one that matches, so the most general comes first
$maps = @(
    @($env:USERPROFILE, "home"),
    @($cargoHome, "cargo"),
    @($Project, "."),
    @($TargetDir, "target")
)
$flags = @()
foreach ($m in $maps) { $flags += "--remap-path-prefix=$($m[0])=$($m[1])" }

$old = $env:CARGO_ENCODED_RUSTFLAGS, $env:CL
try {
    # (separated by 0x1f, so folders with spaces work)
    $env:CARGO_ENCODED_RUSTFLAGS = $flags -join [string][char]0x1f
    # the same for C code in dependencies, with Microsoft's compiler
    $env:CL = (@($env:CL) + ($maps | ForEach-Object { "/d1trimfile:`"$($_[0])\`"" }) | Where-Object { $_ }) -join " "
    $cargo = @("build", "--release", "--locked", "--manifest-path", (Join-Path $Project "Cargo.toml"), "--target-dir", $TargetDir)
    if ($Features) { $cargo += @("--features", $Features) }
    & cargo @cargo
    if ($LASTEXITCODE) { throw "cargo build failed" }
} finally {
    $env:CARGO_ENCODED_RUSTFLAGS, $env:CL = $old
}

$meta = & cargo metadata --format-version 1 --no-deps --locked --manifest-path (Join-Path $Project "Cargo.toml") | ConvertFrom-Json
$names = $meta.packages.targets | Where-Object { $_.kind -contains "bin" } | ForEach-Object { $_.name }

# The user folder and the account's name, as plain and as 16-bit text, with either slash.
$user = Split-Path $env:USERPROFILE -Leaf
$found = $false
foreach ($n in $names) {
    $exe = Join-Path $TargetDir "release\$n.exe"
    $bytes = [IO.File]::ReadAllBytes($exe)
    # (16-bit text can start at an odd place too)
    $texts = [Text.Encoding]::Latin1.GetString($bytes), [Text.Encoding]::Unicode.GetString($bytes), [Text.Encoding]::Unicode.GetString($bytes, 1, $bytes.Length - 1)
    foreach ($what in @($env:USERPROFILE, $env:USERPROFILE.Replace("\", "/"), "Users\$user", "Users/$user", $user, $env:COMPUTERNAME) | Select-Object -Unique) {
        $count = 0
        foreach ($t in $texts) { $count += [regex]::Matches($t, [regex]::Escape($what), "IgnoreCase").Count }
        if ($count) {
            $found = $true
            Write-Host "${n}.exe: '$what' is in it $count times" -ForegroundColor Red
            foreach ($t in $texts) {
                [regex]::Matches($t, "[\x20-\x7e]{0,60}" + [regex]::Escape($what) + "[\x20-\x7e]{0,120}", "IgnoreCase") | Select-Object -First 5 | ForEach-Object { Write-Host "    $($_.Value)" }
            }
        }
    }
    Write-Host ("{0}  {1:N1} MB  SHA-256 {2}" -f $exe, ($bytes.Length / 1MB), (Get-FileHash $exe -Algorithm SHA256).Hash)
}
if ($found) { throw "personal paths are still in the program" }
Write-Host "No personal paths found."
