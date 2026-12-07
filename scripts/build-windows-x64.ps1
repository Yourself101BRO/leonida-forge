# Builds the Windows release executables with the static MSVC CRT. Local
# build paths are remapped so the packaged binaries do not reveal the build
# machine.

[CmdletBinding()]
param(
    # An official build must carry the decoder; a development build may omit it.
    [switch]$RequireDecoder
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $root

$homeDir = $env:USERPROFILE
if (-not $homeDir) {
    throw 'USERPROFILE is not set'
}
$cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $homeDir '.cargo' }
$rustupHome = if ($env:RUSTUP_HOME) { $env:RUSTUP_HOME } else { Join-Path $homeDir '.rustup' }

$flags = @(
    '-C'
    'target-feature=+crt-static'
    "--remap-path-prefix=$root=/leonida-forge"
    "--remap-path-prefix=$cargoHome=/cargo"
    "--remap-path-prefix=$rustupHome=/rustup"
)

# Cargo treats these as separate arguments, so paths with spaces stay intact.
Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
$env:CARGO_ENCODED_RUSTFLAGS = $flags -join [char]0x1F

# The video player needs a decoder library that is built separately. A staged
# build turns it on; without one the release keeps the metadata-only view.
if (-not $env:LFORGE_BINK2_ROOT) {
    $staged = Join-Path $root 'third-party\bink2-win64'
    if (Test-Path -LiteralPath (Join-Path $staged 'lib')) {
        $env:LFORGE_BINK2_ROOT = $staged
    }
}
if ($RequireDecoder -and -not $env:LFORGE_BINK2_ROOT) {
    throw 'no decoder build was found: run scripts/build-bink2-win64.ps1 first'
}

cargo build --release --locked --target x86_64-pc-windows-msvc -p lforge-desktop -p lforge-cli -p lforge-world-viewer
if ($LASTEXITCODE -ne 0) {
    throw 'release build failed'
}
