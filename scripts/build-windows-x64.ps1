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

# Cargo can reuse a stub artifact when the decoder tree or the environment
# changes under the same target directory, so the linked imports are what
# decides whether this build carries the decoder.
. (Join-Path $PSScriptRoot 'pe-image.ps1')
$desktop = Join-Path $root 'target\x86_64-pc-windows-msvc\release\leonida-forge.exe'
$image = Get-PeImage $desktop
$decoderImports = @(Get-DecoderImports $image)
if ($RequireDecoder -and $decoderImports.Count -eq 0) {
    throw "the build produced a decoder-free binary ($desktop): LFORGE_BINK2_ROOT was set, so the artifacts are stale; run cargo clean -p lforge-bink2 and build again"
}
if (-not $RequireDecoder -and $decoderImports.Count -gt 0) {
    Write-Host ("decoder: " + ($decoderImports -join ', '))
}

# The built-in name table is a shared file beside the executables, never part
# of them. The staging tool encodes the checked-in shards into it.
cargo build --release --locked --target x86_64-pc-windows-msvc -p lforge-rage9 --bin lforge-lutbin
if ($LASTEXITCODE -ne 0) {
    throw 'staging tool build failed'
}
$binDir = Join-Path $root 'target\x86_64-pc-windows-msvc\release'
& (Join-Path $binDir 'lforge-lutbin.exe') stage --output $binDir
if ($LASTEXITCODE -ne 0) {
    throw 'the built-in name table could not be staged'
}
