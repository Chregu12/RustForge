[CmdletBinding()]
param(
    [Parameter(Mandatory, Position=0)]
    [ValidatePattern('^[a-z][a-z0-9_-]*$')]
    [string]$Name,
    [Parameter(Position=1)]
    [ValidateSet('api', 'web')]
    [string]$Template = 'api'
)
$ErrorActionPreference = 'Stop'
if (!(Test-Path -LiteralPath (Join-Path $PSScriptRoot 'crates/rf-tls/Cargo.toml') -PathType Leaf) -or
    !(Test-Path -LiteralPath (Join-Path $PSScriptRoot 'vendor') -PathType Container)) {
    throw 'Run install.ps1 from a complete RustForge checkout.'
}
$manifest = Join-Path $PSScriptRoot 'Cargo.toml'
& cargo run --locked --manifest-path $manifest -p forge-cli --bin forge -- new $Name --template $Template.ToLowerInvariant() --framework-path $PSScriptRoot
if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
