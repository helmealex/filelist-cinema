# Packages the LG webOS app and installs it on the TV, then launches it.
# Usage: powershell -ExecutionPolicy Bypass -File tv-app\install.ps1 [-Device tv] [-NoLaunch]
# Needs the webOS CLI (npm install -g @webos-tools/cli) and the TV registered with ares-setup-device
# (Developer Mode app on the TV: Dev Mode Status and Key Server ON).
param([string]$Device = 'tv', [switch]$NoLaunch)
$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot
$appId = (Get-Content (Join-Path $root 'app\appinfo.json') -Raw | ConvertFrom-Json)
$out = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $out | Out-Null

Write-Host '> ares-package'
ares-package (Join-Path $root 'app') -o $out --no-minify
if ($LASTEXITCODE -ne 0) { throw 'ares-package failed' }
$ipk = Join-Path $out ('{0}_{1}_all.ipk' -f $appId.id, $appId.version)

Write-Host "> ares-install on '$Device'"
ares-install -d $Device $ipk
if ($LASTEXITCODE -ne 0) { throw "ares-install failed. Is the TV on, with Developer Mode ON (and not expired)? Check: ares-device -i -d $Device" }

if (-not $NoLaunch) {
  ares-launch -d $Device $appId.id
}
