<#
  Adds the Linux files to a release that release.ps1 has already published:
  takes them from GitHub's "Build Linux" run, signs them for the updater, uploads
  them to the release and adds Linux to latest.json.

  They come from GitHub and not from WSL on purpose: a program built on a newer
  Linux won't start on an older one, and that build uses Ubuntu 22.04, which covers
  Linux Mint 21 and later.

    powershell -ExecutionPolicy Bypass -File scripts\release-linux.ps1
    ... -DryRun -Files <folder>    sign files from a folder; print the feed; publish nothing
#>
param([string]$Files, [switch]$DryRun)
$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)
$repo = 'Doogals/AppLauncher'
$key = "$env:USERPROFILE\.tauri\applauncher.key"
$version = (Get-Content src-tauri\tauri.conf.json -Raw | ConvertFrom-Json).version

$feed = Get-Content latest.json -Raw | ConvertFrom-Json
if ($feed.version -ne $version) { throw "latest.json is at $($feed.version), not $version. Run release.ps1 first." }

$work = Join-Path $env:TEMP "takeoff-linux-$version"
if (Test-Path $work) { Remove-Item -Recurse -Force $work }
New-Item -ItemType Directory $work | Out-Null

if ($Files) { Copy-Item "$Files\*" $work -Recurse }
else {
  # Only a build of exactly the released code will do.
  $commit = git rev-list -n 1 "v$version"
  if (-not $commit) { throw "There is no v$version tag here. Run: git fetch --tags" }
  $run = gh run list --repo $repo --workflow build-linux.yml --commit $commit --status success --limit 1 --json databaseId | ConvertFrom-Json
  if (-not $run) { throw "No finished Linux build of v$version yet. See https://github.com/$repo/actions" }
  gh run download $run[0].databaseId --repo $repo --dir $work
  if ($LASTEXITCODE -ne 0) { throw 'Could not download the Linux build.' }
}

$upload = @()
foreach ($kind in @(@('appimage', '*.AppImage'), @('deb', '*.deb'))) {
  $found = @(Get-ChildItem $work -Recurse -Filter $kind[1])
  if ($found.Count -ne 1) { throw "Expected one $($kind[1]) but found $($found.Count)." }
  if ($found[0].Name -notlike "*_${version}_*") { throw "$($found[0].Name) is not version $version." }
  $file = $found[0].FullName
  npx tauri signer sign --private-key-path $key --password '""' $file | Out-Null
  if (-not (Test-Path "$file.sig")) { throw "Signing $($found[0].Name) failed." }
  $entry = [pscustomobject]@{
    signature = (Get-Content "$file.sig" -Raw).Trim()
    url       = "https://github.com/$repo/releases/download/v$version/$($found[0].Name)"
  }
  $feed.platforms | Add-Member -Force "linux-x86_64-$($kind[0])" $entry
  $upload += $file
}

$json = $feed | ConvertTo-Json -Depth 5
if ($DryRun) { $json; Write-Host "`nDry run: nothing was published."; exit }

# Files first: the feed must never point at something that isn't there yet.
gh release upload "v$version" $upload --repo $repo --clobber
if ($LASTEXITCODE -ne 0) { throw 'Upload failed. latest.json was not changed.' }
[IO.File]::WriteAllText("$PWD\latest.json", $json)
git add latest.json
git commit -m "Add Linux to latest.json for v$version" -- latest.json
git push origin HEAD:master
if ($LASTEXITCODE -ne 0) { throw 'Push failed: Linux users will not see the update until latest.json is pushed.' }
Write-Host "Linux v$version is live."
