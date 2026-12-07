# Install `ra` on Windows, then ask about the pi extension and the herdr-app mods. Safe to run again.
#
#   .\install.ps1                              build from this checkout (needs cargo)
#   $env:RA_RELEASE_URL = "<url>"; .\install.ps1   download <url>/ra-windows-x86_64.exe instead
#   .\install.ps1 host [args...]               install `ra` and immediately run `ra host [args...]`
#
# RA_BIN_DIR: where ra.exe goes (default %USERPROFILE%\.local\bin).
# HERDR_APP_HOME: herdr-app's folder (default %USERPROFILE%\.config\herdr-app).
# PI_CODING_AGENT_DIR: pi's folder (default %USERPROFILE%\.pi\agent).
# RA_INSTALL_PI, RA_INSTALL_MODS: yes or no, to answer without a question.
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
if ($args.Length -gt 0 -and $args[0] -eq "host") {
    $rest = if ($args.Length -gt 1) { $args[1..($args.Length - 1)] } else { @() }
    & $ra host @rest
    exit $LASTEXITCODE
}
if (-not (Get-Command hc -ErrorAction SilentlyContinue)) {
    Write-Host "note: hc (herdr-core) is optional; use ``ra host`` / ``ra add`` without SSH, or install hc:"
    Write-Host '  powershell -c "irm https://releases.herdr.dev/core/install.ps1 | iex"'
}

# The answer from the environment, or a question on a terminal.
function Wanted($answer, $variable, $question) {
    if ($answer) {
        if ($answer -match '^(y|yes|1)$') { return $true }
        if ($answer -notmatch '^(n|no|0)$') { Write-Warning "$variable must be yes or no, not '$answer'; skipped" }
        return $false
    }
    $reply = $null
    if (-not [Console]::IsInputRedirected) {
        # -NonInteractive makes Read-Host throw.
        try { $reply = Read-Host "$question [Y/n]" } catch { $reply = $null }
    }
    if ($null -eq $reply) {
        Write-Host "skipped: $question (not a terminal; set `$env:$variable = 'yes' to install)"
        return $false
    }
    return $reply -match '^(|y|yes)$'
}

$piHome = if ($env:PI_CODING_AGENT_DIR) { $env:PI_CODING_AGENT_DIR } else { Join-Path $env:USERPROFILE ".pi\agent" }
if ((Get-Command pi -ErrorAction SilentlyContinue) -or (Test-Path $piHome)) {
    $ext = Join-Path $piHome "extensions\remote-agent"
    if (Wanted $env:RA_INSTALL_PI "RA_INSTALL_PI" "Install the pi extension (/remote) into $ext?") {
        New-Item -ItemType Directory -Force -Path $ext | Out-Null
        foreach ($file in "index.ts", "core.ts", "picker.ts") {
            Copy-Item -Force (Join-Path $here "thirdparty_plugin\pi\remote-agent\$file") $ext
        }
        Write-Host "pi extension -> $ext (restart pi, or /reload)"
    }
} else {
    Write-Host "pi not found; skipped the pi extension"
}

$app = if ($env:HERDR_APP_HOME) { $env:HERDR_APP_HOME } else { Join-Path $env:USERPROFILE ".config\herdr-app" }
if (-not (Test-Path (Join-Path $app "mods"))) {
    Write-Host "herdr-app not found at $app; skipped the mods"
} elseif (Wanted $env:RA_INSTALL_MODS "RA_INSTALL_MODS" "Install the herdr-app mods (remote-agent, ra-new-menu) into $app\mods?") {
    foreach ($mod in "remote-agent", "ra-new-menu") {
        $to = Join-Path $app "mods\$mod"
        New-Item -ItemType Directory -Force -Path $to | Out-Null
        Copy-Item -Force (Join-Path $here "thirdparty_plugin\herdr\mod\$mod\main.js"), (Join-Path $here "thirdparty_plugin\herdr\mod\$mod\mod.json") $to
        Write-Host "mod -> $to"
        if (Get-Command herdr-app -ErrorAction SilentlyContinue) { herdr-app check $to }
    }
    # The old `rc` version: its mod is `remote-claude`. Moved out of mods\, not deleted.
    $old = Join-Path $app "mods\remote-claude"
    if (Test-Path $old) {
        $aside = Join-Path $app "remote-claude.old-$([DateTimeOffset]::Now.ToUnixTimeSeconds())"
        Move-Item $old $aside
        Write-Host "old mod remote-claude -> $aside"
    }
    $keys = Join-Path $app "keys.json"
    if ((Test-Path $keys) -and (Select-String -Quiet -SimpleMatch 'mod.open:remote-claude"' $keys)) {
        Copy-Item -Force $keys "$keys.before-ra"
        # .NET reads and writes UTF-8 without a BOM; Windows PowerShell's cmdlets don't.
        $text = [IO.File]::ReadAllText($keys).Replace('mod.open:remote-claude"', 'mod.open:remote-agent"')
        [IO.File]::WriteAllText($keys, $text)
        Write-Host "keys.json: remote-claude -> remote-agent (was: $keys.before-ra)"
    }
}
