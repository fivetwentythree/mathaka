# One-command installer for Mathaka (Windows PowerShell)
# Usage:
#   irm https://raw.githubusercontent.com/fivetwentythree/mathaka/main/install.ps1 | iex

$ErrorActionPreference = "Stop"
$InstallDir = if ($env:MATHAKA_INSTALL_DIR) { $env:MATHAKA_INSTALL_DIR } else { Join-Path $HOME ".local\bin" }
$Repo = if ($env:MATHAKA_REPO) { $env:MATHAKA_REPO } else { "fivetwentythree/mathaka" }
New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
$BinPath = Join-Path $InstallDir "mathaka.exe"
$Installed = $false

if ($Repo) {
    $Url = "https://github.com/$Repo/releases/latest/download/mathaka-x86_64-pc-windows-msvc.zip"
    $Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("mathaka-install-" + [guid]::NewGuid().ToString("N"))
    New-Item -ItemType Directory -Force -Path $Tmp | Out-Null
    try {
        Write-Host "Downloading $Url..."
        $Zip = Join-Path $Tmp "mathaka.zip"
        Invoke-WebRequest -Uri $Url -OutFile $Zip
        Expand-Archive -Path $Zip -DestinationPath $Tmp -Force
        Copy-Item (Join-Path $Tmp "mathaka.exe") $BinPath -Force
        $Installed = $true
    } catch {
        Write-Host "Prebuilt release unavailable; falling back to local Cargo build..."
    } finally {
        Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
    }
}

if (-not $Installed) {
    if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
        throw "cargo not found. Install Rust from https://rustup.rs and re-run."
    }
    $Manifest = Join-Path $PSScriptRoot "Cargo.toml"
    Write-Host "Building mathaka in release mode..."
    cargo build --release --manifest-path $Manifest
    Copy-Item (Join-Path $PSScriptRoot "target\release\mathaka.exe") $BinPath -Force
}

$UserPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not ($UserPath -split ";" | Where-Object { $_ -eq $InstallDir })) {
    [Environment]::SetEnvironmentVariable("Path", "$InstallDir;$UserPath", "User")
    $env:Path = "$InstallDir;$env:Path"
    Write-Host "Added $InstallDir to your user PATH."
}

Write-Host "Installed mathaka to $BinPath"
if ($env:MATHAKA_NO_SETUP -ne "1") {
    & $BinPath setup
}
