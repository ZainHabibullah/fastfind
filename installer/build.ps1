# Packages a release build into dist\:
#   fastfind-<version>-setup.exe     the setup program (crates\setup) with both programs inside
#   fastfind-<version>-portable.zip  the two programs and the README, no installer
# Builds the programs first if needed.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $root 'target' }
$release = Join-Path $target 'release'

$cargoToml = Get-Content -LiteralPath (Join-Path $root 'Cargo.toml') -Raw
if ($cargoToml -notmatch '(?m)^version\s*=\s*"(\d+\.\d+\.\d+)"') { throw 'No workspace version in Cargo.toml.' }
$version = $Matches[1]

Push-Location $root
try {
    cargo build --release -p fastfind-cli -p fastfind-gui -p fastfind-mcp
    if ($LASTEXITCODE -ne 0) { throw 'Building the programs failed.' }
    # The setup embeds the programs just built.
    $env:FASTFIND_PAYLOAD_DIR = $release
    try {
        cargo build --release -p fastfind-setup
        if ($LASTEXITCODE -ne 0) { throw 'Building the setup program failed.' }
    } finally {
        Remove-Item Env:FASTFIND_PAYLOAD_DIR -ErrorAction SilentlyContinue
    }
} finally {
    Pop-Location
}

$dist = Join-Path $root 'dist'
[void](New-Item -ItemType Directory -Force -Path $dist)
$setup = Join-Path $dist "fastfind-$version-setup.exe"
$zip = Join-Path $dist "fastfind-$version-portable.zip"
foreach ($old in @($setup, $zip)) { if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Force } }

Copy-Item -LiteralPath (Join-Path $release 'fastfind-setup.exe') -Destination $setup
Compress-Archive -Path (Join-Path $release 'fastfind-gui.exe'), (Join-Path $release 'fastfind.exe'),
    (Join-Path $release 'fastfind-mcp.exe'),
    (Join-Path $root 'README.md') -DestinationPath $zip

Get-ChildItem -LiteralPath $setup, $zip | ForEach-Object {
    '{0}  {1:N1} MB  sha256 {2}' -f $_.Name, ($_.Length / 1MB), (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash
}
