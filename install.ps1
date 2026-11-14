# Install `ra` and the herdr-app mods on Windows. Safe to run again.
#
#   .\install.ps1                              build from this checkout (needs cargo)
#   $env:RA_RELEASE_URL = "<url>"; .\install.ps1   download <url>/ra-windows-x86_64.exe instead
#
# RA_BIN_DIR: where ra.exe goes (default %USERPROFILE%\.local\bin).
# HERDR_APP_HOME: herdr-app's folder (default %USERPROFILE%\.config\herdr-app).
$ErrorActionPreference = "Stop"
$here = Split-Path -Parent $MyInvocation.MyCommand.Path
$bin = if ($env:RA_BIN_DIR) { $env:RA_BIN_DIR } else { Join-Path $env:USERPROFILE ".local\bin" }
New-Item -ItemType Directory -Force -Path $bin | Out-Null
$ra = Join-Path $bin "ra.exe"

if ($env:RA_RELEASE_URL) {
    $arch = if ($env:PROCESSOR_ARCHITECTURE -eq "ARM64") { "aarch64" } else { "x86_64" }
    $url = "$($env:RA_RELEASE_URL)/ra-windows-$arch.exe"
    Write-Host "downloading $url"
    Invoke-WebRequest -Uri $url -OutFile "$ra.new"
    Move-Item -Force "$ra.new" $ra
} elseif (Get-Command cargo -ErrorAction SilentlyContinue) {
    Push-Location $here
    try { cargo build --release -p ra; if ($LASTEXITCODE -ne 0) { throw "cargo build failed" } } finally { Pop-Location }
    # A copy: the agents' MCP settings name this path, and it must outlive `cargo clean`.
    Copy-Item -Force (Join-Path $here "target\release\ra.exe") $ra
} else {
    Write-Error "cargo not found. Install Rust (https://rustup.rs), or set RA_RELEASE_URL to a folder of built binaries."
}
Write-Host "ra -> $ra ($(& $ra --version))"
if (-not (($env:PATH -split ";") -contains $bin)) {
    Write-Host "note: $bin is not on PATH; add it so agents and herdr-app find ra"
}
if (-not (Get-Command hc -ErrorAction SilentlyContinue)) {
    Write-Host "note: hc (herdr-core) is not installed; ra offers to install it on first run, or:"
    Write-Host '  powershell -c "irm https://releases.herdr.dev/core/install.ps1 | iex"'
}

$app = if ($env:HERDR_APP_HOME) { $env:HERDR_APP_HOME } else { Join-Path $env:USERPROFILE ".config\herdr-app" }
if (Test-Path (Join-Path $app "mods")) {
    foreach ($mod in "remote-agent", "ra-new-menu") {
        $to = Join-Path $app "mods\$mod"
        New-Item -ItemType Directory -Force -Path $to | Out-Null
        Copy-Item -Force (Join-Path $here "mod\$mod\main.js"), (Join-Path $here "mod\$mod\mod.json") $to
        Write-Host "mod -> $to"
        if (Get-Command herdr-app -ErrorAction SilentlyContinue) { herdr-app check $to }
    }
} else {
    Write-Host "herdr-app not found at $app; skipped the mods"
}
