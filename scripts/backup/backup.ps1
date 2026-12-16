<#
  TakeOff backup. One command, one zip:

    powershell -ExecutionPolicy Bypass -File scripts\backup\backup.ps1

  Writes TakeOff-Backup-<date>.zip to the Desktop (or -OutDir). Unzip it on any
  PC and double-click RESTORE.bat. See RESTORE.md for what is and isn't inside.

  The zip contains the Tauri updater private key: keep it somewhere private.
#>
param(
    [string]$OutDir = "$HOME\Desktop",
    [string[]]$RepoPaths = @("$HOME\Desktop\AppLauncher", "$HOME\Desktop\tonic-tech-site")
)

$ErrorActionPreference = "Stop"
$Kit = $PSScriptRoot
$Stamp = Get-Date -Format "yyyy-MM-dd"
$Stage = Join-Path ([IO.Path]::GetTempPath()) "TakeOff-Backup-$Stamp"
$Zip = Join-Path $OutDir "TakeOff-Backup-$Stamp.zip"

# Build products and caches: rebuilt by npm/cargo, never worth backing up.
$SkipExtras = '^(node_modules|dist|src-tauri/target|src-tauri/gen|cloudflare-worker/\.wrangler)(/|$)|/node_modules(/|$)'

function Step($msg) { Write-Host "=== $msg" -ForegroundColor Cyan }

if (Test-Path $Stage) { Remove-Item $Stage -Recurse -Force }
foreach ($d in "repos", "repo-extras", "secrets", "app-data", "claude-memory") {
    New-Item -ItemType Directory -Force (Join-Path $Stage $d) | Out-Null
}

$repos = @()
foreach ($path in $RepoPaths) {
    $name = Split-Path $path -Leaf
    Step "Bundling $name"
    Push-Location $path
    try {
        $bundle = Join-Path $Stage "repos\$name.bundle"
        & git bundle create --quiet $bundle --all
        if ($LASTEXITCODE -ne 0) { throw "git bundle failed for $name" }
        & git bundle verify --quiet $bundle
        if ($LASTEXITCODE -ne 0) { throw "bundle for $name did not verify" }

        $branch = (& git rev-parse --abbrev-ref HEAD).Trim()
        $remote = (& git remote get-url origin).Trim()
        $dirty  = & git status --porcelain --untracked-files=no
        if ($dirty) {
            Write-Warning "$name has uncommitted changes to tracked files - they are NOT in the bundle. Commit first if you want them."
        }
        $repos += [pscustomobject]@{ name = $name; branch = $branch; remote = $remote }

        # Untracked and git-ignored files, collapsed to top-level dirs.
        $extrasDir = Join-Path $Stage "repo-extras\$name"
        $others = & git ls-files --others --directory
        foreach ($rel in $others) {
            $rel = $rel.TrimEnd('/')
            if ($rel -match $SkipExtras) { continue }
            $dest = Join-Path $extrasDir $rel
            New-Item -ItemType Directory -Force (Split-Path $dest -Parent) | Out-Null
            Copy-Item (Join-Path $path $rel) $dest -Recurse -Force
        }
    } finally { Pop-Location }

    $key = $path -replace '[^A-Za-z0-9]', '-'
    $mem = Join-Path $HOME ".claude\projects\$key\memory"
    if (Test-Path $mem) {
        Copy-Item $mem (Join-Path $Stage "claude-memory\$name") -Recurse
    }
}

Step "Copying updater key and app data"
Copy-Item (Join-Path $HOME ".tauri\applauncher.key*") (Join-Path $Stage "secrets")
$appData = Join-Path $env:LOCALAPPDATA "TakeOff"
if (Test-Path $appData) { Copy-Item (Join-Path $appData "*") (Join-Path $Stage "app-data") -Recurse }

[pscustomobject]@{
    created  = (Get-Date).ToString("s")
    computer = $env:COMPUTERNAME
    repos    = $repos
} | ConvertTo-Json -Depth 4 | Set-Content (Join-Path $Stage "manifest.json") -Encoding UTF8

Copy-Item (Join-Path $Kit "restore.ps1"), (Join-Path $Kit "RESTORE.bat"), (Join-Path $Kit "RESTORE.md") $Stage

Step "Zipping"
if (Test-Path $Zip) { Remove-Item $Zip -Force }
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $Zip
Remove-Item $Stage -Recurse -Force

$mb = [math]::Round((Get-Item $Zip).Length / 1MB, 1)
Write-Host "`nBackup written: $Zip ($mb MB)" -ForegroundColor Green
Write-Host "It contains the updater private key - store it somewhere private."
