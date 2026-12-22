# Called by the Tauri bundler (bundle.windows.signCommand, passed by release.ps1
# via --config) for each file it wants signed, with the file path as the only
# argument. Signs applauncher.exe - AFTER Tauri has patched the installer type
# into it - and skips everything else: release.ps1 signs the MSI itself, and
# only the MSI is published. Any failure exits non-zero, which fails the build.
param([Parameter(Mandatory = $true)][string]$File)
$ErrorActionPreference = "Stop"

if ((Split-Path $File -Leaf) -ne "applauncher.exe") {
    Write-Host "sign-for-tauri: skipping $(Split-Path $File -Leaf) (release.ps1 signs the MSI)"
    exit 0
}

try {
    . (Join-Path $PSScriptRoot "codesign.ps1")
    $cst = Resolve-CodeSignTool $env:CODESIGNTOOL_PATH
    if (-not $cst) { throw "CodeSignTool not found (set CODESIGNTOOL_PATH or extract it to C:\CodeSignTool)." }
    $cred = Get-SigningCredentials
    if ($cred.Missing.Count -gt 0) { throw "Missing signing credentials: $($cred.Missing -join ', ')" }
    Write-Host "sign-for-tauri: signing $File"
    Invoke-AuthenticodeSign $File $cst $cred
    exit 0
} catch {
    Write-Host "sign-for-tauri: FAILED - $($_.Exception.Message)" -ForegroundColor Red
    exit 1
}
