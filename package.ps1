# Builds Raven and packages a release zip with ffmpeg, optionally publishing it
# as a GitHub release.
#
#   .\package.ps1             Build and make target\package\Raven-v<version>.zip
#   .\package.ps1 -Publish    ...then create GitHub release v<version> with the zip,
#                             and put it on the clip host (R2 releases/) so
#                             Raven's updater offers it to everyone with a key
#   .\package.ps1 -Publish -Beta
#                             ...as a GitHub pre-release instead, left off the
#                             clip host: the updater offers it to no one, and
#                             testers download the zip from the release page
#
# The version comes from Cargo.toml: bump it there before each new release.
# ffmpeg.exe is taken from bin\ (not in git; see README).
param([switch]$Publish, [switch]$Beta, [string]$Notes = '')
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot

$version = (Select-String -Path Cargo.toml -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1).Matches[0].Groups[1].Value
$tag = "v$version"
$name = "Raven-$tag"
$ffmpeg = Join-Path $PSScriptRoot 'bin\ffmpeg.exe'
if (-not (Test-Path $ffmpeg)) { throw "bin\ffmpeg.exe is missing. Download an ffmpeg build into bin\ first (see README)." }

$worker = Join-Path $PSScriptRoot 'upload-worker'
$bucket = 'raven-clips'
if (-not $env:npm_config_cache -and (Test-Path 'D:\')) { $env:npm_config_cache = 'D:\.npm-cache' }
# The clip host's own settings live in upload-worker\wrangler.local.jsonc (git ignores it).
$config = if (Test-Path (Join-Path $worker 'wrangler.local.jsonc')) { @('-c', 'wrangler.local.jsonc') } else { @() }

# Runs Wrangler from upload-worker\ and returns its output; throws if it fails.
function Invoke-Wrangler {
    $ErrorActionPreference = 'Continue' # wrangler/npm write notices to stderr
    Push-Location $worker
    try { $out = & npx.cmd wrangler @args @config 2>&1 | ForEach-Object { "$_" } } finally { Pop-Location }
    if ($LASTEXITCODE -ne 0) { $out | Out-String | Write-Host; throw "wrangler $($args[0..2] -join ' ') failed" }
    $out
}

if ($Publish) {
    # Check before the slow build, so a mistake fails fast.
    if (-not (Test-Path (Join-Path $worker 'node_modules'))) { throw 'Run npm install in upload-worker\ first (Wrangler puts the release on the clip host).' }
    $ErrorActionPreference = 'Continue'
    Push-Location $worker
    $who = (& npx.cmd wrangler whoami 2>&1 | ForEach-Object { "$_" }) -join "`n"
    Pop-Location
    $ErrorActionPreference = 'Stop'
    if ($who -notmatch 'You are logged in') { throw 'Wrangler isn''t signed in to Cloudflare. Run: cd upload-worker; npx wrangler login' }
    $ErrorActionPreference = 'Continue'
    gh release view $tag 2>$null | Out-Null
    $exists = $LASTEXITCODE -eq 0
    $dirty = git status --porcelain
    git fetch -q origin 2>$null
    $unpushed = git log --oneline '@{u}..HEAD' 2>$null
    # A deleted release leaves its tag behind; reusing it would publish old code.
    $tagCommit = ((git ls-remote --tags origin "refs/tags/$tag" 2>$null) -split '\s+')[0]
    $head = git rev-parse HEAD
    $ErrorActionPreference = 'Stop'
    if ($exists) { throw "Release $tag already exists. Bump the version in Cargo.toml first." }
    if ($tagCommit -and $tagCommit -ne $head) {
        throw "Tag $tag is left over from an earlier release and points to older code ($($tagCommit.Substring(0,7))). " +
            "Bump the version in Cargo.toml, or delete the old tag: git push origin :refs/tags/$tag; git tag -d $tag"
    }
    if ($dirty) { throw "There are uncommitted changes. Commit (and push) them first so the release matches the code." }
    if ($unpushed) { throw "There are commits that aren't pushed yet. Run git push first." }
}

# Building replaces target\release\raven.exe, which can't happen while it runs.
$exe = Join-Path $PSScriptRoot 'target\release\raven.exe'
$running = Get-Process raven -ErrorAction SilentlyContinue | Where-Object { $_.Path -eq $exe }
if ($running) {
    Write-Host 'Closing Raven so it can be rebuilt (it starts again at the end)...'
    $running | Stop-Process -Force
    Start-Sleep -Milliseconds 500
}

Write-Host "Building Raven $version..."
# Windows PowerShell 5.1 turns cargo's warnings (on stderr) into errors under 'Stop'.
$ErrorActionPreference = 'Continue'
& (Join-Path $PSScriptRoot 'build.ps1') -Release 2>&1 | ForEach-Object { "$_" }
$built = $LASTEXITCODE -eq 0
$ErrorActionPreference = 'Stop'
if (-not $built) { throw 'The build failed.' }

$out = Join-Path $PSScriptRoot 'target\package'
$stage = Join-Path $out $name
$zip = Join-Path $out "$name.zip"
if (Test-Path $stage) { Remove-Item -Recurse -Force $stage }
if (Test-Path $zip) { Remove-Item -Force $zip }
New-Item -ItemType Directory -Force "$stage\bin", "$stage\licenses" | Out-Null

Copy-Item $exe $stage
Copy-Item $ffmpeg "$stage\bin"
Copy-Item licenses\GPL-3.0.txt "$stage\licenses"

# Fill the ffmpeg notice in with this build's exact version and configuration.
$ErrorActionPreference = 'Continue'
$info = (& $ffmpeg -hide_banner -version 2>&1 | ForEach-Object { "$_" })
$ErrorActionPreference = 'Stop'
$ffVersion = ($info[0] -replace '^ffmpeg version (\S+).*$', '$1')
# Point to the exact source: a commit for git builds ("2026-12-03-git-979c397ce7-..."),
# the release tarball otherwise ("9.1-essentials_build-...").
if ($ffVersion -match '-git-([0-9a-f]{7,40})') {
    $hash = $Matches[1]
    $source = "https://github.com/FFmpeg/FFmpeg/tree/$hash`r`n" +
        "                       (snapshot: https://github.com/FFmpeg/FFmpeg/archive/$hash.tar.gz)"
} elseif ($ffVersion -match '^n?(\d+(\.\d+)*)') {
    $release = $Matches[1]
    $source = "https://ffmpeg.org/download.html#releases`r`n" +
        "                       (release ${release}: https://ffmpeg.org/releases/ffmpeg-$release.tar.xz)"
} else {
    throw "Can't tell which FFmpeg source this build ($ffVersion) comes from; update package.ps1."
}
$notice = Get-Content licenses\FFMPEG-NOTICE.txt -Raw
$notice = $notice.Replace('{FFMPEG_VERSION}', $ffVersion)
$notice = $notice.Replace('{FFMPEG_SOURCE}', $source)
$notice = $notice.Replace('{FFMPEG_CONFIGURATION}', ($info -join "`r`n"))
Set-Content -Encoding UTF8 "$stage\licenses\FFMPEG-NOTICE.txt" $notice

@"
Raven $version
==============

1. Unzip this folder anywhere you like (for example Documents\Raven).
   Keep raven.exe and the bin folder together.
2. Run raven.exe. It lives in the system tray; clips go to Videos\Raven.
3. Default hotkeys: F8 clips screen 1, F9 clips screen 2. Change them in
   Settings > Recording > Screens & hotkeys.
4. To share clips as links, enter the upload server and your upload key in
   Settings > Advanced > Uploads (ask whoever runs the server for them).

To remove Raven: Settings > App > Uninstall Raven...

ffmpeg (bin\ffmpeg.exe) is licensed under the GPL; see the licenses folder.
"@ | Set-Content -Encoding UTF8 "$stage\README.txt"

Write-Host 'Zipping...'
Compress-Archive -Path "$stage\*" -DestinationPath $zip -CompressionLevel Optimal
$mb = [math]::Round((Get-Item $zip).Length / 1MB, 1)
Write-Host "Made $zip ($mb MB)"

if ($running) {
    # Start it through WMI rather than Start-Process, so it isn't a child of
    # whatever ran this script. Run from an app's terminal (such as the Claude
    # app, which is a packaged app), a child would live inside that app and be
    # closed along with it.
    $null = Invoke-CimMethod -ClassName Win32_Process -MethodName Create -Arguments @{
        CommandLine      = "`"$exe`" --minimized"
        CurrentDirectory = $PSScriptRoot
    }
}

if ($Publish) {
    if (-not $Notes) { $Notes = "Raven $version. Download $name.zip, unzip it and run raven.exe (see README.txt inside)." }
    # Through a file: Windows PowerShell mangles quotes inside arguments to gh.
    $notesFile = Join-Path $out 'notes.md'
    [IO.File]::WriteAllText($notesFile, $Notes, (New-Object Text.UTF8Encoding $false))

    if ($Beta) {
        # GitHub's "latest release" (what the updater asks for) skips
        # pre-releases, and the clip host isn't touched.
        Write-Host "Creating GitHub pre-release $tag..."
        gh release create $tag $zip --title "Raven $version (beta)" --notes-file $notesFile --prerelease
        if ($LASTEXITCODE -ne 0) { throw 'Creating the GitHub pre-release failed.' }
        Write-Host "Raven $version is up as a beta. Raven doesn't offer it as an update; download it from the release page."
        return
    }

    # The zip goes up first; latest.json (what Raven's updater reads) only
    # changes once the GitHub release exists, so a failure leaves nothing half done.
    Write-Host 'Uploading the zip to the clip host...'
    $ErrorActionPreference = 'Continue'
    Push-Location $worker
    $old = (& npx.cmd wrangler r2 object get "$bucket/releases/latest.json" --remote --pipe @config 2>$null) -join ''
    Pop-Location
    $ErrorActionPreference = 'Stop'
    $oldFile = $null
    if ($old -match '^\s*\{') { $oldFile = ($old | ConvertFrom-Json).file }
    Invoke-Wrangler r2 object put "$bucket/releases/$name.zip" --file $zip --remote --content-type application/zip | Out-Null

    Write-Host "Creating GitHub release $tag..."
    gh release create $tag $zip --title "Raven $version" --notes-file $notesFile
    if ($LASTEXITCODE -ne 0) { throw 'Creating the GitHub release failed.' }

    $manifest = Join-Path $out 'latest.json'
    $json = [ordered]@{
        version   = $version
        file      = "$name.zip"
        size      = (Get-Item $zip).Length
        sha256    = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
        notes     = $Notes
        published = (Get-Date).ToUniversalTime().ToString('yyyy-MM-ddTHH:mm:ssZ')
    } | ConvertTo-Json
    # UTF-8 without a BOM (the Worker's JSON parser rejects one).
    [IO.File]::WriteAllText($manifest, $json, (New-Object Text.UTF8Encoding $false))
    Invoke-Wrangler r2 object put "$bucket/releases/latest.json" --file $manifest --remote --content-type application/json | Out-Null
    # Keep only the newest zip on the clip host (GitHub keeps every release).
    if ($oldFile -and $oldFile -ne "$name.zip") {
        Invoke-Wrangler r2 object delete "$bucket/releases/$oldFile" --remote | Out-Null
    }
    Write-Host "Raven $version is published; Raven offers it to everyone with an upload key."
}
