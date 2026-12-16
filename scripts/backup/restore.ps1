<#
  TakeOff restore. Run from an unzipped backup (double-click RESTORE.bat).

  Rebuilds the whole TakeOff dev setup on a new PC: installs tools, unpacks
  both repos, puts back the updater key, app data and Claude's notes, then
  walks you through the logins that can't be automated.

  Safe to run twice: every step skips what's already done.

  -DestRoot     where the repos go (default: $HOME\Desktop, which release.ps1 expects)
  -SkipInstall  don't install tools
  -SkipLogins   don't run the GitHub / Cloudflare / SSL.com steps
  -SkipAppData  don't touch %LOCALAPPDATA%\TakeOff or ~\.tauri or ~\.claude
#>
param(
    [string]$DestRoot = "$HOME\Desktop",
    [switch]$SkipInstall,
    [switch]$SkipLogins,
    [switch]$SkipAppData
)

$ErrorActionPreference = "Stop"
$Backup = $PSScriptRoot
$Manifest = Get-Content (Join-Path $Backup "manifest.json") -Raw | ConvertFrom-Json

function Step($msg) { Write-Host "`n=== $msg" -ForegroundColor Cyan }
function Ok($msg)   { Write-Host "  OK  $msg" -ForegroundColor Green }
function Note($msg) { Write-Host "  ..  $msg" -ForegroundColor Yellow }

# Files from a downloaded zip carry Mark-of-the-Web; clear it so scripts run.
Get-ChildItem $Backup -Recurse -File | Unblock-File

function Update-PathFromRegistry {
    $env:Path = [Environment]::GetEnvironmentVariable("Path", "Machine") + ";" +
                [Environment]::GetEnvironmentVariable("Path", "User") + ";" +
                "$HOME\.cargo\bin"
}

function Test-VcTools {
    $vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
    if (-not (Test-Path $vswhere)) { return $false }
    $found = & $vswhere -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    return [bool]$found
}

function Install-WingetPackage($id, $extra) {
    $wgArgs = @("install", "--id", $id, "-e", "--silent",
                "--accept-package-agreements", "--accept-source-agreements") + $extra
    & winget @wgArgs
    # 0 = installed; -1978335189 = already installed / no upgrade available
    if ($LASTEXITCODE -ne 0 -and $LASTEXITCODE -ne -1978335189) {
        throw "winget install $id failed (exit $LASTEXITCODE)"
    }
}

# ---------------------------------------------------------------- tools
if (-not $SkipInstall) {
    Step "Installing tools (Windows may ask for permission a few times)"
    if (-not (Get-Command winget -ErrorAction SilentlyContinue)) {
        throw "winget is missing. Install 'App Installer' from the Microsoft Store, then run this again."
    }
    $tools = @(
        @{ Cmd = "git";    Id = "Git.Git" },
        @{ Cmd = "gh";     Id = "GitHub.cli" },
        @{ Cmd = "node";   Id = "OpenJS.NodeJS.LTS" },
        @{ Cmd = "rustup"; Id = "Rustlang.Rustup" }
    )
    foreach ($t in $tools) {
        if (Get-Command $t.Cmd -ErrorAction SilentlyContinue) { Ok "$($t.Cmd) already installed"; continue }
        Note "installing $($t.Id)"
        Install-WingetPackage $t.Id @()
        Update-PathFromRegistry
    }
    if (Test-VcTools) { Ok "C++ build tools already installed" }
    else {
        Note "installing Visual Studio C++ build tools (large, takes a while)"
        Install-WingetPackage "Microsoft.VisualStudio.2022.BuildTools" @(
            "--override", "--wait --passive --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended")
    }
    Update-PathFromRegistry
    & rustup default stable-msvc
    if ($LASTEXITCODE -ne 0) { throw "rustup default stable-msvc failed" }
    Ok "Rust toolchain ready"
}
Update-PathFromRegistry

# ---------------------------------------------------------------- repos
Step "Unpacking repos into $DestRoot"
New-Item -ItemType Directory -Force $DestRoot | Out-Null
foreach ($r in $Manifest.repos) {
    $dest = Join-Path $DestRoot $r.name
    $bundle = Join-Path $Backup "repos\$($r.name).bundle"
    if (Test-Path (Join-Path $dest ".git")) {
        Note "$dest already exists - leaving it alone"
    } else {
        & git clone --quiet $bundle $dest
        if ($LASTEXITCODE -ne 0) { throw "git clone of $($r.name) failed" }
        Push-Location $dest
        try {
            # Make a local branch for every branch in the bundle, so nothing that
            # was only on the old PC is lost when origin moves to GitHub.
            $remoteBranches = & git for-each-ref --format="%(refname:strip=3)" refs/remotes/origin
            foreach ($b in $remoteBranches) {
                if ($b -eq "HEAD") { continue }
                & git show-ref --verify --quiet "refs/heads/$b"
                if ($LASTEXITCODE -ne 0) { & git branch --quiet $b "origin/$b" }
            }
            & git checkout --quiet $r.branch
            & git remote set-url origin $r.remote
        } finally { Pop-Location }
        Ok "$($r.name) on branch $($r.branch)"
    }
    # Untracked / git-ignored files (icon sources, notes, unsaved assets).
    $extras = Join-Path $Backup "repo-extras\$($r.name)"
    if (Test-Path $extras) {
        # File by file: many extras sit inside tracked folders (assets\, scripts\)
        # that the clone already created. Never overwrite what's there.
        $root = (Resolve-Path $extras).Path
        Get-ChildItem $extras -Recurse -File -Force | ForEach-Object {
            $target = Join-Path $dest $_.FullName.Substring($root.Length + 1)
            if (-not (Test-Path $target)) {
                New-Item -ItemType Directory -Force (Split-Path $target -Parent) | Out-Null
                Copy-Item $_.FullName $target
            }
        }
        Ok "$($r.name) extra files restored"
    }
}

$App = Join-Path $DestRoot "AppLauncher"
Step "Installing npm packages"
Push-Location $App
try { & npm install --no-fund --no-audit; if ($LASTEXITCODE -ne 0) { throw "npm install failed" } }
finally { Pop-Location }
Ok "npm install done"

# ---------------------------------------------------------------- data
if (-not $SkipAppData) {
    Step "Restoring updater key, app data and Claude notes"

    $tauri = Join-Path $HOME ".tauri"
    New-Item -ItemType Directory -Force $tauri | Out-Null
    foreach ($f in Get-ChildItem (Join-Path $Backup "secrets") -File) {
        $target = Join-Path $tauri $f.Name
        if (Test-Path $target) { Note "$target exists - kept" } else { Copy-Item $f.FullName $target }
    }
    Ok "updater key in $tauri"

    $appData = Join-Path $env:LOCALAPPDATA "TakeOff"
    if (Get-Process -Name "TakeOff" -ErrorAction SilentlyContinue) {
        Note "TakeOff is running - skipped app data. Quit it from the tray and run this again."
    } else {
        New-Item -ItemType Directory -Force $appData | Out-Null
        $cfg = Join-Path $appData "config.json"
        if (Test-Path $cfg) { Copy-Item $cfg "$cfg.before-restore" -Force }
        Copy-Item (Join-Path $Backup "app-data\*") $appData -Recurse -Force
        Ok "app data in $appData"
    }

    # Claude Code keys its per-project memory by the project path with every
    # non-alphanumeric character turned into '-'.
    foreach ($r in $Manifest.repos) {
        $src = Join-Path $Backup "claude-memory\$($r.name)"
        if (-not (Test-Path $src)) { continue }
        $key = (Join-Path $DestRoot $r.name) -replace '[^A-Za-z0-9]', '-'
        $mem = Join-Path $HOME ".claude\projects\$key\memory"
        New-Item -ItemType Directory -Force $mem | Out-Null
        Copy-Item (Join-Path $src "*") $mem -Recurse -Force
        Ok "Claude notes for $($r.name)"
    }
}

# ---------------------------------------------------------------- logins
if (-not $SkipLogins) {
    Step "GitHub login"
    & gh auth status *> $null
    if ($LASTEXITCODE -ne 0) { & gh auth login --web --git-protocol https }
    & gh auth setup-git
    foreach ($r in $Manifest.repos) {
        Push-Location (Join-Path $DestRoot $r.name)
        try { & git fetch --quiet origin } finally { Pop-Location }
    }
    Ok "GitHub connected"

    Step "Cloudflare login (for deploying the Worker)"
    Push-Location (Join-Path $App "cloudflare-worker")
    try {
        & npx --yes wrangler whoami *> $null
        if ($LASTEXITCODE -ne 0) { & npx --yes wrangler login }
    } finally { Pop-Location }
    Ok "Cloudflare connected"

    Step "SSL.com code signing"
    if (-not (Test-Path "C:\CodeSignTool\CodeSignTool.bat")) {
        Note "CodeSignTool isn't installed. Opening SSL.com's download page."
        Note "Download the Windows zip and extract its CONTENTS into C:\CodeSignTool"
        Start-Process "https://www.ssl.com/guide/esigner-codesigntool-command-guide/"
        Read-Host "  Press Enter once C:\CodeSignTool\CodeSignTool.bat exists"
    }
    $release = Join-Path $App "scripts\release.ps1"
    if (-not (Test-Path (Join-Path $HOME ".takeoff\signing.cred"))) {
        Note "Enter your SSL.com username, password and TOTP secret (from your password manager)"
        & powershell -NoProfile -ExecutionPolicy Bypass -File $release -SaveCredentials
    }
    & powershell -NoProfile -ExecutionPolicy Bypass -File $release -VerifySigningSetup
}

Step "Done"
Write-Host "  TakeOff is set up at $App"
Write-Host "  Try it:  cd `"$App`"; npm run tauri dev"
Write-Host "  First Rust build takes several minutes."
