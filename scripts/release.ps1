<#
  TakeOff release script.

  Run from anywhere; it figures out the repo paths itself. Builds, signs,
  publishes a GitHub release, updates latest.json (the auto-updater feed),
  syncs the website's download link, and pushes both repos.

  Usage:
    powershell -ExecutionPolicy Bypass -File scripts\release.ps1
    powershell -ExecutionPolicy Bypass -File scripts\release.ps1 -Version 0.6.0

  Requirements (one-time setup, not handled by this script):
    - GitHub CLI installed and authenticated: https://cli.github.com, then `gh auth login`
    - Signing key present at the path below (or pass -KeyPath)
#>

param(
    [string]$Version = "0.6.10",
    [string]$KeyPath = "$HOME\.tauri\applauncher.key",
    [string]$WebsiteRepo = "$HOME\Desktop\tonic-tech-site",
    [string]$GitHubRepo = "Doogals/AppLauncher",
    # SSL.com eSigner CodeSignTool - Authenticode signing so Windows SmartScreen
    # shows "Tonic Technologies LLC" instead of "Unknown Publisher".
    [string]$CodeSignToolPath = "C:\CodeSignTool\CodeSignTool.bat",
    # Ships an UNSIGNED installer. Only for testing - never for a public release.
    [switch]$SkipCodeSigning,
    # Validates the code-signing setup and exits without building or releasing.
    # Surfaces a missing tool or bad credential in seconds instead of after a
    # full build.
    [switch]$VerifySigningSetup,
    # Builds, signs and checks app.msi + app.msi.sig, then stops: no commit,
    # no GitHub release, no latest.json, no push. For testing a release.
    [switch]$NoPublish,
    # Prompts for the SSL.com credentials once and stores them encrypted, so
    # they never have to be re-entered before a release. Run this once.
    [switch]$SaveCredentials
)

$ErrorActionPreference = "Stop"
$RepoRoot = Split-Path -Parent $PSScriptRoot
Set-Location $RepoRoot

function Step($msg) { Write-Host "`n==> $msg" -ForegroundColor Cyan }

# Code-signing helpers (CodeSignTool lookup, saved credentials, signing one
# file) live in codesign.ps1, shared with sign-for-tauri.ps1, which the Tauri
# bundler calls to sign applauncher.exe during the build.
. (Join-Path $PSScriptRoot "codesign.ps1")

# --- 0a. Optional: store credentials, then exit -----------------------------
# Handled before the prerequisite checks so credentials can be set up without
# gh being authenticated yet.
if ($SaveCredentials) {
    Save-SigningCredentials
    exit 0
}

# --- 0. Prerequisites ------------------------------------------------------
Step "Checking prerequisites"

if (-not (Get-Command gh -ErrorAction SilentlyContinue)) {
    throw "GitHub CLI ('gh') not found. Install it from https://cli.github.com, run 'gh auth login', then re-run this script."
}
gh auth status 2>&1 | Out-Null
if ($LASTEXITCODE -ne 0) {
    throw "'gh' is installed but not authenticated. Run 'gh auth login' first."
}
if (-not (Test-Path $KeyPath)) {
    throw "Signing key not found at $KeyPath. Pass -KeyPath if it's somewhere else."
}
Write-Host "OK - gh authenticated, signing key found."

# --- 0b. Optional: verify code-signing setup, then exit ---------------------
if ($VerifySigningSetup) {
    Step "Verifying code-signing setup"

    $cst = Resolve-CodeSignTool $CodeSignToolPath
    if (-not $cst) {
        throw "CodeSignTool not found. Download the Windows build from https://ssl.com/download/codesigntool-for-windows/ and extract it to C:\CodeSignTool, or pass -CodeSignToolPath."
    }
    Write-Host "Found CodeSignTool: $cst"
    Test-CodeSignToolLayout $cst

    $cred = Get-SigningCredentials
    if ($cred.Missing.Count -gt 0) {
        throw "Missing environment variable(s): $($cred.Missing -join ', ')."
    }
    Write-Host "Credentials present for user: $($cred.Username) (from $($cred.Source))"

    # Catches the most common self-inflicted error: pasting the placeholder text
    # from the setup instructions instead of the real value.
    foreach ($f in @("Password","TotpSecret","Username")) {
        if ($cred.$f -match '^your-|placeholder|paste_') {
            throw "SSL_COM_$($f.ToUpper()) still looks like placeholder text ('$($cred.$f)'). Set it to the real value."
        }
    }

    # Round-trips the account credentials against SSL.com and prints the
    # credential ID(s). Confirms username/password without consuming a signature.
    Step "Querying SSL.com for credential IDs"
    $rc = Invoke-CodeSignTool $cst @("get_credential_ids", "-username=$($cred.Username)", "-password=$($cred.Password)")
    if ($rc -ne 0) {
        throw @"
get_credential_ids failed (exit $rc). Read the CodeSignTool output above:
  'The system cannot find the path specified' -> CodeSignTool's own files are
      missing or misplaced. Re-extract the zip so the .bat sits alongside its
      jdk/lib folders.
  'The syntax of the command is incorrect'    -> a credential contains a
      character cmd.exe treats specially. A '%' in the password is the usual
      culprit and cannot be escaped reliably - change the SSL.com password to
      alphanumerics to rule it out.
  'Error: Invalid username or password'       -> the credentials are simply wrong.
"@
    }

    # If a credential ID is configured, confirm it resolves to a real certificate
    # and show its subject and expiry.
    if ($cred.CredentialId) {
        Step "Checking certificate for credential ID $($cred.CredentialId)"
        $rc = Invoke-CodeSignTool $cst @("credential_info", "-credential_id=$($cred.CredentialId)", "-username=$($cred.Username)", "-password=$($cred.Password)")
        if ($rc -ne 0) {
            throw "credential_info failed (exit $rc) - SSL_COM_CREDENTIAL_ID may be wrong."
        }
    } else {
        Write-Host "SSL_COM_CREDENTIAL_ID not set - fine if the account holds exactly one code signing certificate (see the list above)."
    }

    Write-Host "`nSigning setup looks good. Re-run without -VerifySigningSetup to do a real release." -ForegroundColor Green
    Write-Host "Note: the TOTP secret is only exercised during an actual signature, so it is not validated here."
    exit 0
}

# --- 1. Commit whatever's pending in the app repo --------------------------
if ($NoPublish) { Write-Host "`n-NoPublish: not committing; nothing will be released." -ForegroundColor Yellow }
else {
Step "Committing pending changes in AppLauncher"

# Stale .git/index.lock left over from an earlier interrupted git operation
# blocks every git command with a confusing error. Only remove it if no git
# process is actually running right now -- a real in-progress git operation
# would still hold this lock legitimately.
$lockFile = Join-Path $RepoRoot ".git\index.lock"
if (Test-Path $lockFile) {
    if (Get-Process git -ErrorAction SilentlyContinue) {
        throw "A git process is currently running and holding $lockFile. Wait for it to finish, then re-run this script."
    }
    Write-Host "Removing stale .git/index.lock (no git process is running)."
    Remove-Item $lockFile -Force
}

git add -A
git reset -- app.msi app.msi.sig 2>$null | Out-Null   # belt-and-suspenders; .gitignore already excludes these
$pending = git status --porcelain
if ($pending) {
    # Body comes from src\whats-new.json, the same source as the GitHub release
    # notes in step 5. This was a hardcoded list from an old release that went
    # stale exactly the way the release notes once did.
    $commitLines = @("Release v$Version", "")
    $commitNotes = (Get-Content (Join-Path $RepoRoot "src\whats-new.json") -Raw | ConvertFrom-Json).$Version
    if ($commitNotes) {
        foreach ($section in $commitNotes.sections) {
            foreach ($item in $section.items) { $commitLines += "- $item" }
        }
    }
    $commitMsg = $commitLines -join "`n"
    # Writing to a temp file and using -F instead of -m $commitMsg directly --
    # passing a string with embedded "quotes" as a native-command argument
    # confuses PowerShell's own argument parsing (same issue hit below with
    # gh release create --notes), so this sidesteps it entirely.
    $commitMsgFile = Join-Path $env:TEMP "takeoff-commit-msg.txt"
    # UTF-8 without BOM: the notes contain characters like — and →, which
    # Windows PowerShell's Set-Content would write as ANSI bytes git misreads.
    [IO.File]::WriteAllText($commitMsgFile, $commitMsg, (New-Object Text.UTF8Encoding $false))
    git commit -F $commitMsgFile
    Remove-Item $commitMsgFile -Force
    Write-Host "Committed."
} else {
    Write-Host "Nothing to commit, continuing."
}

}

# --- 2. Signing setup ------------------------------------------------------
# Resolved BEFORE building so a missing tool or credential fails in seconds,
# not after a five-minute compile.
#
# Using eSigner (cloud) rather than the YubiKey deliberately: the hardware token
# prompts for a PIV PIN on every signature, which would stop this script dead
# partway through. CodeSignTool derives its own TOTP from the secret, so the
# release stays unattended. Each release uses TWO signatures: the exe and the MSI.
if ($SkipCodeSigning) {
    Write-Warning "SKIPPING Authenticode signing - the app and installer will be unsigned. Do not publish them."
} else {
    Step "Checking code-signing setup"
    $cst = Resolve-CodeSignTool $CodeSignToolPath
    if (-not $cst) {
        throw "CodeSignTool not found. Download the Windows build from https://ssl.com/download/codesigntool-for-windows/ and extract it to C:\CodeSignTool, or pass -CodeSignToolPath. (The Windows package bundles its own Java runtime - nothing else to install.)"
    }
    Write-Host "Using CodeSignTool: $cst"
    Test-CodeSignToolLayout $cst

    $cred = Get-SigningCredentials
    if ($cred.Missing.Count -gt 0) {
        throw "Missing environment variable(s): $($cred.Missing -join ', '). Set them in this shell, or pass -SkipCodeSigning to build an unsigned installer for testing."
    }
    foreach ($f in @("Password","TotpSecret","Username")) {
        if ($cred.$f -match '^your-|placeholder|paste_') {
            throw "SSL_COM_$($f.ToUpper()) still looks like placeholder text ('$($cred.$f)'). Set it to the real value."
        }
    }
}

# --- 3. Build: the exe is signed by Tauri's signCommand hook ---------------
# Smart App Control and SmartScreen check the INSTALLED applauncher.exe, not
# the MSI it came in: signing an MSI does not sign the files inside it. Up to
# 0.6.9 only the MSI was signed, and Windows 11 Smart App Control blocked the
# installed app ("could not verify its publisher").
#
# The exe can't simply be signed after `cargo build`: while bundling, Tauri
# writes the installer type into the exe (the updater reads it), which breaks
# any signature already on it (HashMismatch). Its signCommand hook runs AFTER
# that patch, so the signing is done there. The hook is passed only here, via
# --config, so dev and ordinary builds never try to sign. sign-for-tauri.ps1
# signs applauncher.exe only; the MSI is signed below as before.
$msiDir = Join-Path $RepoRoot "src-tauri\target\release\bundle\msi"
Remove-Item (Join-Path $msiDir "*.msi") -Force -ErrorAction SilentlyContinue   # never pick up a stale MSI
$buildArgs = @("run", "tauri", "build", "--", "--bundles", "msi")
$signConf = $null
if (-not $SkipCodeSigning) {
    $signConf = Join-Path $env:TEMP "takeoff-sign.conf.json"
    $hook = @{ bundle = @{ windows = @{ signCommand = @{
        cmd  = "powershell"
        args = @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", (Join-Path $PSScriptRoot "sign-for-tauri.ps1"), "%1")
    } } } }
    [IO.File]::WriteAllText($signConf, ($hook | ConvertTo-Json -Depth 6), (New-Object Text.UTF8Encoding $false))
    $buildArgs += @("--config", $signConf)
    $env:CODESIGNTOOL_PATH = $cst      # so the hook uses the same tool
}
Step "Building (npm run tauri build, MSI only) - this takes a few minutes"
& npm @buildArgs
$buildRc = $LASTEXITCODE
if ($signConf) { Remove-Item $signConf -Force -ErrorAction SilentlyContinue }
if ($buildRc -ne 0) { throw "Build failed." }
# Don't check target\release\applauncher.exe here: Tauri puts the unpatched,
# unsigned exe back after bundling. What counts is the copy inside the MSI,
# which is checked after the MSI is signed (step 3b).

$msi = Get-ChildItem $msiDir -Filter "*.msi" | Sort-Object LastWriteTime -Descending | Select-Object -First 1
if (-not $msi) { throw "No MSI found in $msiDir" }
Write-Host "Found: $($msi.Name)"

# tauri signer chokes on filenames with spaces - the established workaround
# in this project is copying to a plain "app.msi" at the repo root first.
$signTarget = Join-Path $RepoRoot "app.msi"
Copy-Item $msi.FullName $signTarget -Force

# --- 3b. Authenticode-sign the MSI ------------------------------------------
# ORDER IS CRITICAL: this MUST run BEFORE `tauri signer sign` below.
# Authenticode signing rewrites the MSI's bytes. The Tauri updater signature is
# a hash over those bytes, so signing in the other order would produce an
# updater signature for a file that no longer exists -- every existing install
# would reject the update as corrupt, silently, with no way to push a fix.
if (-not $SkipCodeSigning) {
    Step "Authenticode-signing installer (SSL.com eSigner)"
    Invoke-AuthenticodeSign $signTarget $cst $cred

    # Final check on what customers actually get: unpack the signed MSI and
    # confirm the exe INSIDE it is signed. Catches a bundler that rebuilt or
    # swapped the exe after it was signed.
    Step "Verifying the exe inside the MSI is signed"
    $extract = Join-Path $env:TEMP "takeoff-msi-check"
    Remove-Item $extract -Recurse -Force -ErrorAction SilentlyContinue
    $p = Start-Process msiexec.exe -ArgumentList "/a `"$signTarget`" /qn TARGETDIR=`"$extract`"" -Wait -PassThru
    if ($p.ExitCode -ne 0) { throw "Could not unpack $signTarget for checking (msiexec exit $($p.ExitCode))." }
    $inner = Get-ChildItem $extract -Recurse -Filter "applauncher.exe" | Select-Object -First 1
    if (-not $inner) { throw "applauncher.exe not found inside the MSI." }
    $innerSig = Get-AuthenticodeSignature $inner.FullName
    $unsigned = Get-ChildItem $extract -Recurse -Include *.exe, *.dll | Where-Object { (Get-AuthenticodeSignature $_.FullName).Status -ne "Valid" }
    Remove-Item $extract -Recurse -Force -ErrorAction SilentlyContinue
    if ($innerSig.Status -ne "Valid") { throw "applauncher.exe inside the MSI is $($innerSig.Status) - refusing to release." }
    if ($unsigned) { throw "Unsigned binaries inside the MSI: $(($unsigned | ForEach-Object Name) -join ', ') - refusing to release." }
    Write-Host "OK - applauncher.exe inside the MSI is signed by $($innerSig.SignerCertificate.Subject)"
}

# --- 4. Sign (Tauri updater signature) --------------------------------------
Step "Signing installer"
# -f loads the private key FROM A FILE PATH. -k instead treats its argument
# as the literal key content and tries to base64-decode it directly -- that
# was the bug here, it was choking on the ":" in "C:\Users\..." as invalid
# base64. --no-password isn't a real flag on this CLI version (it suggested
# --password instead) -- passing an explicit empty password is the actual
# way to skip the interactive prompt for a key that has none. Using
# --password= (attached, one token) rather than --password "" (two tokens)
# because Windows PowerShell 5.1 silently drops empty-string arguments when
# calling a native exe, which turned "" into nothing and left --password
# with no value at all.
npx tauri signer sign "--password=" -f $KeyPath $signTarget
if ($LASTEXITCODE -ne 0) { throw "Signing failed." }
$sigFile = "$signTarget.sig"
if (-not (Test-Path $sigFile)) { throw "Expected signature file not found at $sigFile" }
$signature = (Get-Content $sigFile -Raw).Trim()

if ($NoPublish) {
    Step "Done (-NoPublish): $signTarget and $sigFile are built and signed. Nothing was published."
    return
}

# --- 5. GitHub release -------------------------------------------------------
Step "Creating GitHub release v$Version"
$tag = "v$Version"
$finalMsiName = "TakeOff_${Version}_x64_en-US.msi"
$releaseAsset = Join-Path $RepoRoot $finalMsiName
Copy-Item $signTarget $releaseAsset -Force

# Release notes come from src\whats-new.json -- the SAME file the app's What's
# New window reads -- so the two can never disagree.
#
# This used to be a hardcoded here-string, and it went stale without anyone
# noticing: 0.6.3 and 0.6.4 both shipped to GitHub carrying 0.6.2's notes,
# because nothing ever read it back. Hence the hard failure below rather than a
# warning -- a missing entry stops the release instead of silently publishing
# the wrong text again.
$notesJsonPath = Join-Path $RepoRoot "src\whats-new.json"
if (-not (Test-Path $notesJsonPath)) {
    throw "Release notes file not found at $notesJsonPath"
}
$notesJson = Get-Content $notesJsonPath -Raw | ConvertFrom-Json
$notesEntry = $notesJson.$Version
if (-not $notesEntry) {
    throw "No entry for version $Version in src\whats-new.json. Add one (this is also what the app's What's New window shows), then re-run."
}

$notesLines = @()
foreach ($section in $notesEntry.sections) {
    if ($section.heading) { $notesLines += "**$($section.heading)**" }
    foreach ($item in $section.items) { $notesLines += "- $item" }
    $notesLines += ""
}
$notes = ($notesLines -join "`n").TrimEnd()
Write-Host "Release notes loaded from whats-new.json ($($notesEntry.sections.Count) section(s))."

# --notes-file instead of --notes $notes -- same reasoning as the commit
# message above: the embedded "quotes" in the text broke PowerShell's
# argument passing to native commands (this is what actually caused the
# "no matches found for `Command`" error on the previous run).
$notesFile = Join-Path $env:TEMP "takeoff-release-notes.txt"
Set-Content -Path $notesFile -Value $notes -NoNewline
gh release create $tag $releaseAsset --repo $GitHubRepo --title "TakeOff $tag" --notes-file $notesFile
if ($LASTEXITCODE -ne 0) { throw "GitHub release creation failed." }
Remove-Item $releaseAsset, $notesFile -Force

# --- 6. Update latest.json (the auto-updater feed) --------------------------
Step "Updating latest.json"
$pubDate = (Get-Date).ToUniversalTime().ToString("yyyy-MM-ddTHH:mm:ss.000Z")
$downloadUrl = "https://github.com/$GitHubRepo/releases/download/$tag/$finalMsiName"

$latestJsonObj = [ordered]@{
    version   = $Version
    notes     = "TakeOff $tag"
    pub_date  = $pubDate
    platforms = [ordered]@{
        "windows-x86_64" = [ordered]@{
            signature = $signature
            url       = $downloadUrl
        }
    }
}
$latestJsonObj | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $RepoRoot "latest.json") -NoNewline
Write-Host "Download URL: $downloadUrl"

# --- 7. Sync the website's download link and version text to match --------
Step "Syncing website download link and version"
$websiteFile = Join-Path $WebsiteRepo "takeoff.html"
# Every page that links the installer, not just takeoff.html: thanks.html and a
# blog post hardcode it too. Only these files are committed in step 9.
$websiteChanged = @()
if (Test-Path $websiteFile) {
    $urlPattern = 'https://github\.com/[^/]+/[^/]+/releases/download/v[\d.]+/[^"]+\.msi'
    $versionPattern = 'Current version: v[\d.]+'
    $utf8 = New-Object Text.UTF8Encoding $false
    foreach ($page in Get-ChildItem $WebsiteRepo -Filter *.html -Recurse) {
        $old = [IO.File]::ReadAllText($page.FullName, $utf8)
        $new = $old -replace $urlPattern, $downloadUrl -replace $versionPattern, "Current version: $tag"
        if ($new -ne $old) {
            [IO.File]::WriteAllText($page.FullName, $new, $utf8)
            $websiteChanged += $page.FullName
            Write-Host "Updated $($page.FullName)"
        }
    }
} else {
    Write-Warning "Website repo not found at $WebsiteRepo - update its download link and version text manually."
}

# --- 8. Commit + push the app repo ------------------------------------------
Step "Committing and pushing latest.json"
git add latest.json
git commit -m "Update latest.json to $tag"
# Pushing HEAD:master explicitly, NOT just HEAD -- the auto-updater feed
# (tauri.conf.json's updater endpoint) reads latest.json from the master
# branch specifically. Pushing bare "HEAD" pushes to a remote branch with
# the SAME NAME as whatever is currently checked out locally, which silently
# missed master entirely the first time this ran from a feature branch --
# the push "succeeded" against the wrong branch with no error at all.
git push origin HEAD:master
if ($LASTEXITCODE -ne 0) { throw "git push to master failed -- latest.json was committed locally but NOT pushed, so the in-app updater will NOT see this release. Run 'git push origin HEAD:master' yourself in $RepoRoot, then re-run from here." }
# No separate tag push here: `gh release create` above already created the
# tag directly on GitHub. There is no matching local tag (this script never
# runs `git tag`), so `git push origin $tag` would just fail/no-op every time.

# --- 9. Commit + push the website repo --------------------------------------
if ($websiteChanged.Count -gt 0) {
    Step "Committing and pushing website"
    Push-Location $WebsiteRepo
    # Never `git add -A` here: it would publish any stray draft in the folder.
    git add -- $websiteChanged
    git commit -m "Update TakeOff download link to $tag"
    git push
    if ($LASTEXITCODE -ne 0) {
        Pop-Location
        throw "git push (website) failed -- the download-link update was committed locally but NOT pushed, so the live site still shows the old link. Run 'git push' yourself in $WebsiteRepo."
    }
    Pop-Location
}

# --- Cleanup ------------------------------------------------------------------
Remove-Item $signTarget, $sigFile -Force -ErrorAction SilentlyContinue

Step "Done - TakeOff $tag is live"
Write-Host "Release: https://github.com/$GitHubRepo/releases/tag/$tag"
Write-Host "Download: $downloadUrl"
