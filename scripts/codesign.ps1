# Code-signing helpers shared by release.ps1 and sign-for-tauri.ps1.
# Dot-source it:  . (Join-Path $PSScriptRoot "codesign.ps1")
# Signing is SSL.com eSigner through CodeSignTool, with the credentials saved
# DPAPI-encrypted at %USERPROFILE%\.takeoff\signing.cred (release.ps1 -SaveCredentials).

if (-not (Get-Command Step -ErrorAction SilentlyContinue)) {
    function Step($msg) { Write-Host "`n==> $msg" -ForegroundColor Cyan }
}

# Locates CodeSignTool.bat. Checks the -CodeSignToolPath parameter, then the
# CODESIGNTOOL_PATH environment variable, then the places the SSL.com zip
# normally gets extracted to. Returns $null if it can't be found, so callers
# decide whether that is fatal.
function Resolve-CodeSignTool($explicitPath) {
    if ($explicitPath -and (Test-Path $explicitPath)) { return $explicitPath }
    if ($env:CODESIGNTOOL_PATH -and (Test-Path $env:CODESIGNTOOL_PATH)) { return $env:CODESIGNTOOL_PATH }
    $candidates = @(
        "C:\CodeSignTool\CodeSignTool.bat",
        "$HOME\CodeSignTool\CodeSignTool.bat",
        "$HOME\Desktop\CodeSignTool\CodeSignTool.bat",
        "$HOME\Downloads\CodeSignTool\CodeSignTool.bat"
    )
    foreach ($c in $candidates) { if (Test-Path $c) { return $c } }
    # The zip extracts to a versioned folder name (CodeSignTool-v1.3.2-windows
    # and similar), so glob for it rather than guessing the version.
    foreach ($root in @("C:\", "$HOME", "$HOME\Desktop", "$HOME\Downloads")) {
        if (-not (Test-Path $root)) { continue }
        $hit = Get-ChildItem $root -Filter "CodeSignTool*" -Directory -ErrorAction SilentlyContinue |
               ForEach-Object { Join-Path $_.FullName "CodeSignTool.bat" } |
               Where-Object { Test-Path $_ } |
               Select-Object -First 1
        if ($hit) { return $hit }
    }
    return $null
}

# Reads the four SSL.com credentials from the environment. credential_id is
# optional per SSL.com's docs -- CodeSignTool defaults to the only certificate
# on the account when it is omitted, and Tonic Technologies has just one.
# Runs CodeSignTool with its own folder as the working directory.
# CodeSignTool.bat resolves its bundled JRE, lib and conf folders RELATIVE to
# itself, so invoking it from anywhere else fails with the unhelpful
# "The system cannot find the path specified." before it ever reaches SSL.com.
function Invoke-CodeSignTool($toolPath, [string[]]$arguments) {
    $dir = Split-Path $toolPath -Parent

    # Quote the VALUE half of every -name=value argument.
    #
    # Two separate problems this solves:
    #   1. PowerShell hands arguments to a .bat through cmd.exe, and cmd treats
    #      & | < > ^ as operators. An unquoted password containing any of them
    #      is torn apart before CodeSignTool ever sees it, surfacing as cmd's
    #      "The syntax of the command is incorrect."
    #   2. SSL.com's own documentation calls for exactly this: passwords with
    #      special characters must be passed as -password="...".
    #
    # Building one command line and handing it to cmd /c keeps the quoting
    # intact, rather than letting PowerShell re-quote it on the way through.
    # A literal double-quote inside a quoted argument is escaped as \" — the
    # convention the Windows C runtime uses when splitting a command line, which
    # is what Java's launcher follows. Previously this threw and demanded the
    # password be changed; escaping is friendlier and costs nothing.
    $quoted = $arguments | ForEach-Object {
        if ($_ -match '^(-[A-Za-z_]+)=(.*)$') {
            $argName  = $Matches[1]
            $argValue = $Matches[2] -replace '"', '\"'
            '{0}="{1}"' -f $argName, $argValue
        }
        else { $_ }
    }
    $cmdLine = '"{0}" {1}' -f $toolPath, ($quoted -join ' ')

    # Trust the WINDOWS certificate store, not the bundled JDK's cacerts.
    # CodeSignTool ships Java 11.0.2 (2019), whose cacerts has no SSL.com roots
    # at all. When SSL.com moved login/cs.ssl.com onto "SSL.com TLS RSA Root CA
    # 2022" (Sept 2026), every call failed with "PKIX path building failed".
    # Downloading CodeSignTool again does not help -- the current package is the
    # same 1.3.3 with a byte-identical cacerts. Windows-ROOT is kept current by
    # Windows Update, so this survives SSL.com's future rotations too.
    $prevJto = $env:JAVA_TOOL_OPTIONS
    $env:JAVA_TOOL_OPTIONS = "-Djavax.net.ssl.trustStoreType=Windows-ROOT"
    # Java announces JAVA_TOOL_OPTIONS on stderr, and under the script-wide
    # ErrorActionPreference=Stop, PowerShell 5.1 turns any native stderr line
    # into a terminating error -- even on success. The exit code is what
    # decides success here, so stderr is just output.
    $ErrorActionPreference = "Continue"
    Push-Location $dir
    try {
        # Out-Host, NOT a bare call. A PowerShell function returns everything
        # written to the pipeline, so without this the tool's stdout is returned
        # alongside the exit code as an array -- and `if ($rc -ne 0)` is then
        # true even on success. Out-Host writes straight to the console and
        # contributes nothing to the pipeline, so only $LASTEXITCODE comes back.
        & cmd.exe /c $cmdLine 2>&1 | Out-Host
        return $LASTEXITCODE
    } finally {
        Pop-Location
        $env:JAVA_TOOL_OPTIONS = $prevJto
    }
}

# Sanity-checks that the CodeSignTool folder actually contains the pieces the
# .bat needs. The SSL.com zip contains a versioned top-level folder, and it is
# easy to end up with either a nested copy or a lone .bat with no runtime.
function Test-CodeSignToolLayout($toolPath) {
    $dir = Split-Path $toolPath -Parent
    $hasJre = @(Get-ChildItem $dir -Directory -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -match '^(jdk|jre|java)' }).Count -gt 0
    $hasLib = Test-Path (Join-Path $dir "lib")
    if (-not ($hasJre -or $hasLib)) {
        Write-Warning "$dir contains CodeSignTool.bat but no bundled runtime (no jdk*/jre*/lib folder)."
        Write-Warning "The zip extracts to a versioned folder - move the CONTENTS of e.g. CodeSignTool-v1.3.2-windows into $dir, not just the .bat."
    }
}

# Where saved signing credentials live. Deliberately OUTSIDE the repo so they
# can never be committed, and alongside the Tauri signing key.
$script:CredPath = Join-Path $HOME ".takeoff\signing.cred"

# Turns a SecureString back into plain text. PowerShell 7 has
# ConvertFrom-SecureString -AsPlainText, but Windows PowerShell 5.1 -- what runs
# here by default -- does not, so go through the marshaller.
function ConvertFrom-SecureStringPlain($secure) {
    if (-not $secure) { return $null }
    $ptr = [Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure)
    try   { [Runtime.InteropServices.Marshal]::PtrToStringAuto($ptr) }
    finally { [Runtime.InteropServices.Marshal]::ZeroFreeBSTR($ptr) }
}

# Prompts once and stores the credentials encrypted, so releases stop requiring
# secrets to be re-entered every time.
#
# ConvertFrom-SecureString uses Windows DPAPI: the file can only be decrypted by
# THIS Windows account on THIS machine, so copying it elsewhere yields nothing.
# Meaningfully safer than setx, which would leave the password in the registry
# as plain text.
#
# Read-Host -AsSecureString echoes nothing, so the values never appear on
# screen, in scrollback, or in a screenshot.
function Save-SigningCredentials {
    Step "Saving SSL.com signing credentials"
    Write-Host "Stored encrypted at $script:CredPath (this Windows account only)."
    Write-Host "Password and TOTP secret are not echoed as you type.`n"

    $u   = Read-Host "SSL.com username"
    $p   = Read-Host "SSL.com password" -AsSecureString
    $t   = Read-Host "TOTP secret"      -AsSecureString
    $cid = Read-Host "Credential ID (optional - press Enter to skip)"

    $dir = Split-Path $script:CredPath -Parent
    if (-not (Test-Path $dir)) { New-Item -ItemType Directory -Path $dir -Force | Out-Null }

    [pscustomobject]@{
        Username     = $u
        Password     = ($p | ConvertFrom-SecureString)
        TotpSecret   = ($t | ConvertFrom-SecureString)
        CredentialId = $cid
    } | Export-Clixml -Path $script:CredPath

    Write-Host "`nSaved. Future releases pick these up automatically." -ForegroundColor Green
}

# Environment first (useful for CI or a one-off override), then the saved file.
# credential_id stays optional: CodeSignTool defaults to the only certificate on
# the account, and Tonic Technologies has just one.
function Get-SigningCredentials {
    $c = @{
        Username     = $env:SSL_COM_USERNAME
        Password     = $env:SSL_COM_PASSWORD
        CredentialId = $env:SSL_COM_CREDENTIAL_ID
        TotpSecret   = $env:SSL_COM_TOTP_SECRET
        Source       = "environment"
    }

    if ((-not $c.Username -or -not $c.Password -or -not $c.TotpSecret) -and (Test-Path $script:CredPath)) {
        try {
            $saved = Import-Clixml -Path $script:CredPath
            if (-not $c.Username)   { $c.Username   = $saved.Username }
            if (-not $c.Password)   { $c.Password   = ConvertFrom-SecureStringPlain ($saved.Password   | ConvertTo-SecureString) }
            if (-not $c.TotpSecret) { $c.TotpSecret = ConvertFrom-SecureStringPlain ($saved.TotpSecret | ConvertTo-SecureString) }
            if (-not $c.CredentialId -and $saved.CredentialId) { $c.CredentialId = $saved.CredentialId }
            $c.Source = "saved credentials"
        } catch {
            Write-Warning "Could not read $script:CredPath - $($_.Exception.Message)"
            Write-Warning "Re-run with -SaveCredentials to recreate it."
        }
    }

    $missing = @()
    if (-not $c.Username)   { $missing += "SSL_COM_USERNAME" }
    if (-not $c.Password)   { $missing += "SSL_COM_PASSWORD" }
    if (-not $c.TotpSecret) { $missing += "SSL_COM_TOTP_SECRET" }
    $c.Missing = $missing
    return $c
}

# Authenticode-signs one file in place (timestamped by eSigner) and throws
# unless Windows then reports the signature Valid. CodeSignTool writes the
# signed file into a directory rather than editing in place, and without
# -output_dir_path it prompts before overwriting, which would hang an
# unattended release - so sign into a temp dir and copy back.
function Invoke-AuthenticodeSign($file, $cst, $cred) {
    $signedDir = Join-Path $env:TEMP ("takeoff-signed-" + [guid]::NewGuid().ToString("N").Substring(0, 8))
    if (Test-Path $signedDir) { Remove-Item $signedDir -Recurse -Force }
    New-Item -ItemType Directory -Path $signedDir | Out-Null

    # -credential_id is only required when the account holds more than one code
    # signing certificate; omitted, CodeSignTool uses the single one.
    $cstArgs = @("sign")
    if ($cred.CredentialId) { $cstArgs += "-credential_id=$($cred.CredentialId)" }
    $cstArgs += @(
        "-username=$($cred.Username)",
        "-password=$($cred.Password)",
        "-totp_secret=$($cred.TotpSecret)",
        "-program_name=TakeOff",          # shown in the MSI's install dialog / UAC
        "-input_file_path=$file",
        "-output_dir_path=$signedDir"
    )

    $rc = Invoke-CodeSignTool $cst $cstArgs
    if ($rc -ne 0) {
        Remove-Item $signedDir -Recurse -Force -ErrorAction SilentlyContinue
        throw "CodeSignTool failed on $file (exit $rc). 'invalid otp' usually means SSL_COM_TOTP_SECRET doesn't match the enrolled certificate. Also confirm the certificate is enrolled for eSigner."
    }
    $signed = Join-Path $signedDir (Split-Path $file -Leaf)
    if (-not (Test-Path $signed)) {
        Remove-Item $signedDir -Recurse -Force -ErrorAction SilentlyContinue
        throw "CodeSignTool reported success but produced no file at $signed."
    }
    Copy-Item $signed $file -Force
    Remove-Item $signedDir -Recurse -Force

    # CodeSignTool has been known to exit 0 having done nothing, and an
    # unsigned release is worse than a failed one.
    $sig = Get-AuthenticodeSignature $file
    if ($sig.Status -ne "Valid") {
        throw "Authenticode verification failed on ${file}: $($sig.Status) - $($sig.StatusMessage)"
    }
    if (-not $sig.TimeStamperCertificate) {
        throw "$file is signed but NOT timestamped - it would stop verifying when the certificate expires."
    }
    Write-Host "Authenticode OK: $(Split-Path $file -Leaf) - $($sig.SignerCertificate.Subject)"
}

