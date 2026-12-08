# Manage the upload keys for Raven's clip host.
#
#   .\keys.ps1 add <name>      Make a key for someone (shown once; send it to them)
#   .\keys.ps1 list            Show who has a key
#   .\keys.ps1 remove <name>   Turn off someone's key
#
# Only a SHA-256 hash of each key is stored, so a lost key can't be looked up:
# remove it and add a new one.
param(
    [Parameter(Mandatory, Position = 0)][ValidateSet('add', 'list', 'remove')][string]$Action,
    [Parameter(Position = 1)][string]$Name
)
$ErrorActionPreference = 'Stop'
Set-Location $PSScriptRoot
if (-not $env:npm_config_cache -and (Test-Path 'D:\')) { $env:npm_config_cache = 'D:\.npm-cache' }
# Your own settings (KV id, domain) live in wrangler.local.jsonc, which git ignores.
$config = if (Test-Path 'wrangler.local.jsonc') { @('-c', 'wrangler.local.jsonc') } else { @() }

function Invoke-Wrangler {
    $ErrorActionPreference = 'Continue' # wrangler/npm write notices to stderr
    $out = & npx.cmd wrangler @args @config 2>&1 | ForEach-Object { "$_" }
    if ($LASTEXITCODE -ne 0) { $out | Out-String | Write-Host; throw "wrangler $($args[0..2] -join ' ') failed" }
    $out
}

function Test-SignedIn {
    $ErrorActionPreference = 'Continue'
    $who = (& npx.cmd wrangler whoami 2>&1 | ForEach-Object { "$_" }) -join "`n"
    $who -match 'You are logged in'
}

# Wrangler can't ask to sign in while its output is being captured, so sign in
# here first, in the open, if this PC isn't signed in to Cloudflare yet.
function Confirm-SignedIn {
    if (Test-SignedIn) { return }
    Write-Host "This PC isn't signed in to Cloudflare yet. A browser page will open: click Allow."
    $ErrorActionPreference = 'Continue'
    & npx.cmd wrangler login
    if (-not (Test-SignedIn)) { throw 'Cloudflare sign-in did not finish. Run the command again to retry.' }
}

function Get-Keys {
    $raw = (Invoke-Wrangler kv key list --binding KEYS --remote --prefix 'key:') -join "`n"
    $start = $raw.IndexOf('[')
    if ($start -lt 0) { return @() }
    # Windows PowerShell's ConvertFrom-Json emits a JSON array as ONE object, so
    # filtering it would match (and remove) every key. Emit the keys one by one.
    $parsed = $raw.Substring($start) | ConvertFrom-Json
    foreach ($k in $parsed) { $k }
}

Confirm-SignedIn

switch ($Action) {
    'add' {
        if (-not $Name) { throw 'Give a name: .\keys.ps1 add <name>' }
        if (Get-Keys | Where-Object { $_.metadata.name -eq $Name }) { throw "$Name already has a key. Remove it first to make a new one." }
        $bytes = New-Object byte[] 24
        [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
        $key = 'rvn_' + ([Convert]::ToBase64String($bytes) -replace '\+', '-' -replace '/', '_' -replace '=', '')
        $sha = [Security.Cryptography.SHA256]::Create()
        $hash = -join ($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($key)) | ForEach-Object { $_.ToString('x2') })
        $meta = @{ name = $Name; created = (Get-Date).ToString('yyyy-MM-dd') } | ConvertTo-Json -Compress
        # PowerShell drops bare quotes when calling .cmd files (every mode except Standard); escape them.
        if ($PSNativeCommandArgumentPassing -ne 'Standard') { $meta = $meta -replace '"', '\"' }
        Invoke-Wrangler kv key put --binding KEYS --remote "key:$hash" $Name --metadata $meta | Out-Null
        Write-Host "Upload key for ${Name}:"
        Write-Host ""
        Write-Host "  $key"
        Write-Host ""
        Write-Host "They paste it into Raven: Settings > Uploads > Upload key. It isn't stored anywhere else, so copy it now."
    }
    'list' {
        $keys = Get-Keys
        if (-not $keys) { Write-Host 'No upload keys yet.'; return }
        $keys | ForEach-Object { [pscustomobject]@{ Name = $_.metadata.name; Created = $_.metadata.created } } | Sort-Object Name | Format-Table -AutoSize
    }
    'remove' {
        if (-not $Name) { throw 'Give a name: .\keys.ps1 remove <name>' }
        $match = @(Get-Keys | Where-Object { $_.metadata.name -eq $Name })
        if (-not $match) { throw "No key for $Name." }
        foreach ($k in $match) {
            # Never let one remove touch someone else's key.
            if ($k.name -isnot [string] -or $k.metadata.name -ne $Name) { throw "Refusing to remove: the key list didn't read correctly." }
            Invoke-Wrangler kv key delete --binding KEYS --remote $k.name | Out-Null
        }
        Write-Host "Removed ${Name}'s key. Their clips stay up until they expire."
    }
}


