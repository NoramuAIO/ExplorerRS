[CmdletBinding()]
param(
    [switch]$SkipBuild,
    [string]$Version
)

$ErrorActionPreference = "Stop"

$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

if (-not $Version) {
    $cargoToml = Get-Content -Path (Join-Path $RepoRoot "Cargo.toml") -Raw
    if ($cargoToml -match '(?ms)\[workspace\.package\][^\[]*?version\s*=\s*"([^"]+)"') {
        $Version = $Matches[1]
    } else {
        throw "Could not determine [workspace.package] version from Cargo.toml"
    }
}

function Find-MakeNsis {
    $cmd = Get-Command makensis.exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    $candidates = @(
        "C:\Program Files (x86)\NSIS\makensis.exe",
        "C:\Program Files\NSIS\makensis.exe",
        (Join-Path $env:LOCALAPPDATA "tauri\NSIS\makensis.exe"),
        (Join-Path $env:LOCALAPPDATA "tauri\NSIS-3.13\makensis.exe")
    )
    foreach ($path in $candidates) {
        if ($path -and (Test-Path $path)) {
            return $path
        }
    }
    throw "makensis.exe not found. Please install NSIS 3.x and add it to PATH."
}

$MakeNsis = Find-MakeNsis
Write-Host "Using NSIS: $MakeNsis"
Write-Host "Packaging ExplorerRS v$Version"

if (-not $SkipBuild) {
    Get-Process -Name ExplorerRS,explorer-shell-helper -ErrorAction SilentlyContinue | Stop-Process -Force -ErrorAction SilentlyContinue
    cargo build --release --workspace --locked -j 2
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --release failed with exit code $LASTEXITCODE"
    }
}

$ReleaseDir = Join-Path $RepoRoot "target\release"
$MainExe = Join-Path $ReleaseDir "ExplorerRS.exe"
$HelperExe = Join-Path $ReleaseDir "explorer-shell-helper.exe"
$LicenseFile = Join-Path $RepoRoot "LICENSE"
$AssetsDir = Join-Path $RepoRoot "assets"

foreach ($req in @($MainExe, $HelperExe, $LicenseFile, (Join-Path $AssetsDir "logo.ico"))) {
    if (-not (Test-Path $req)) {
        throw "Required build artifact missing: $req"
    }
}

$DistDir = Join-Path $RepoRoot "dist"
if (-not (Test-Path $DistDir)) {
    New-Item -ItemType Directory -Path $DistDir | Out-Null
}

$OutFile = Join-Path $DistDir "ExplorerRS_${Version}_x64-setup.exe"
if (Test-Path $OutFile) {
    Remove-Item -Path $OutFile -Force
}

$NsiScript = Join-Path $RepoRoot "packaging\nsis\installer.nsi"
& $MakeNsis `
    "/INPUTCHARSET" "UTF8" `
    "/DPRODUCT_VERSION=$Version" `
    "/DSOURCE_DIR=$ReleaseDir" `
    "/DASSETS_DIR=$AssetsDir" `
    "/DLICENSE_FILE=$LicenseFile" `
    "/DOUT_FILE=$OutFile" `
    $NsiScript

if ($LASTEXITCODE -ne 0) {
    throw "makensis failed with exit code $LASTEXITCODE"
}

$FileInfo = Get-Item -Path $OutFile
$Hash = (Get-FileHash -Path $OutFile -Algorithm SHA256).Hash
$ShaFile = "$OutFile.sha256"
"$Hash  $($FileInfo.Name)" | Set-Content -Path $ShaFile -Encoding ascii

$SizeMiB = [Math]::Round($FileInfo.Length / 1MB, 2)
Write-Host ""
Write-Host "Installer created successfully:"
Write-Host "  File  : $OutFile ($SizeMiB MiB)"
Write-Host "  SHA256: $Hash"
Write-Host "  Sum   : $ShaFile"
