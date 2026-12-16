# Starts a Windows Sandbox check: the .wsb here is a template ({root} = this workspace, Windows Sandbox wants
# absolute folders), written with the real paths into bench-out\sandbox\<name>.wsb and opened.
#   tools\installer-sandbox\start.ps1 lumen|client-update|purge
param([Parameter(Mandatory)][ValidateSet('lumen', 'client-update', 'purge')][string]$Name)
$root = Split-Path -Parent (Split-Path -Parent $PSScriptRoot)
$out = "$root\bench-out\sandbox"
New-Item -ItemType Directory -Force $out | Out-Null
$wsb = "$out\$Name.wsb"
(Get-Content -Raw "$PSScriptRoot\$Name.wsb").Replace('{root}', $root) | Set-Content -NoNewline -Encoding ASCII $wsb
"Windows Sandbox: $wsb"
Invoke-Item $wsb
