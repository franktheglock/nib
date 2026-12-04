# Install nib: irm https://nib.click/install.ps1 | iex
# Puts nib.exe in %LOCALAPPDATA%\nib\bin and adds that folder to your user PATH.
# Override the folder with $env:NIB_INSTALL_DIR; pin a version with $env:NIB_VERSION = "v0.1.0".
$ErrorActionPreference = "Stop"
$repo = "franktheglock/nib"
$dir = if ($env:NIB_INSTALL_DIR) { $env:NIB_INSTALL_DIR } else { Join-Path $env:LOCALAPPDATA "nib\bin" }

$arch = $env:PROCESSOR_ARCHITECTURE
if ($env:PROCESSOR_ARCHITEW6432) { $arch = $env:PROCESSOR_ARCHITEW6432 }
$target = switch ($arch) {
    "AMD64" { "x86_64-pc-windows-msvc" }
    "ARM64" { "aarch64-pc-windows-msvc" }
    default { throw "nib: no Windows build for $arch" }
}

$url = if ($env:NIB_VERSION) {
    "https://github.com/$repo/releases/download/$($env:NIB_VERSION)/nib-$target.zip"
} else {
    "https://github.com/$repo/releases/latest/download/nib-$target.zip"
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) ("nib-" + [guid]::NewGuid())
New-Item -ItemType Directory -Force $tmp | Out-Null
try {
    Write-Host "Downloading nib for $target..."
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $url -OutFile (Join-Path $tmp "nib.zip") -UseBasicParsing
    Expand-Archive -Path (Join-Path $tmp "nib.zip") -DestinationPath $tmp -Force
    New-Item -ItemType Directory -Force $dir | Out-Null
    Move-Item -Force (Join-Path $tmp "nib.exe") (Join-Path $dir "nib.exe")
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
Write-Host "Installed nib to $dir\nib.exe"

$userPath = [Environment]::GetEnvironmentVariable("Path", "User")
if (-not (($userPath -split ";") -contains $dir)) {
    $newPath = if ($userPath) { "$userPath;$dir" } else { $dir }
    [Environment]::SetEnvironmentVariable("Path", $newPath, "User")
    Write-Host "Added $dir to your PATH. Open a new terminal, then run 'nib'."
} else {
    Write-Host "Run 'nib' in a project folder to start."
}
if (-not (Get-Command git -ErrorAction SilentlyContinue)) {
    Write-Host "nib runs commands with Git Bash. Install Git for Windows: https://git-scm.com/download/win"
}
