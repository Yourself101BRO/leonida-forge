# Builds the Bink decoder library that the desktop player links against.
#
# The library is unmodified upstream source at a pinned commit, built into
# shared libraries with only the three decoders this project needs. The result
# is a prefix that LFORGE_BINK2_ROOT points at: include/ for the headers, lib/
# for MSVC import libraries and bin/ for the DLLs the package ships.
#
# Prerequisites: a POSIX shell with cygpath (MSYS2), the UCRT64 MinGW-w64 gcc,
# nasm and GNU make on PATH, and a Visual Studio installation that provides
# lib.exe. The build runs in a non-login shell, so the tools must already be on
# PATH; no login profile is sourced.
#
# The source tree must be the pinned commit named below; pass a checkout or a
# tarball of it. Nothing here downloads code.

[CmdletBinding()]
param(
    # The pinned checkout; the submodule at this path by default.
    [string]$Source,
    [string]$OutputRoot,
    [string]$BashPath = 'C:\Program Files\Git\bin\bash.exe'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $root

# The superproject records the revision in its gitlink, so the submodule and the
# build cannot drift apart. The constant covers a detached tree such as the
# corresponding-source package, which carries no superproject.
$pinned = '347a3c467ecb806f2e15b60599fb19229ccec69f'
$recorded = & git -C $root rev-parse --verify --quiet 'HEAD:third-party/bink2-src' 2>$null
if ($LASTEXITCODE -eq 0 -and $recorded) {
    $pinned = $recorded.Trim()
}
if (-not $OutputRoot) {
    $OutputRoot = Join-Path $root 'third-party\bink2-win64'
}
$OutputRoot = [IO.Path]::GetFullPath($OutputRoot)

if (-not $Source) {
    $Source = Join-Path $root 'third-party\bink2-src'
}
if (-not (Test-Path -LiteralPath $Source)) {
    throw "the decoder source is missing at $Source; run git submodule update --init third-party/bink2-src"
}

$source = (Resolve-Path -LiteralPath $Source).Path
if (Test-Path -LiteralPath (Join-Path $source '.git')) {
    $head = (& git -C $source rev-parse HEAD).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'git rev-parse failed' }
    if ($head -ne $pinned) {
        throw "the source is at $head, not the pinned $pinned"
    }
}

foreach ($tool in 'gcc.exe', 'nasm.exe') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "missing build tool: $tool (install a MinGW-w64 distribution and put it on PATH)"
    }
}
if (-not (Get-Command 'mingw32-make.exe' -ErrorAction SilentlyContinue) -and
    -not (Get-Command 'make.exe' -ErrorAction SilentlyContinue)) {
    throw 'missing build tool: make (install the MSYS2 make package and put it on PATH)'
}
if (-not (Test-Path -LiteralPath $BashPath)) {
    throw "missing POSIX shell: $BashPath"
}

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
if (-not (Test-Path -LiteralPath $vswhere)) {
    throw 'vswhere.exe is missing; a Visual Studio installation is required for lib.exe'
}
$vs = (& $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath | Out-String).Trim()
if (-not $vs) { throw 'no Visual Studio installation with the C++ tools was found' }
$libExe = Get-ChildItem -LiteralPath (Join-Path $vs 'VC\Tools\MSVC') -Directory |
    Sort-Object Name |
    Select-Object -Last 1 |
    ForEach-Object { Join-Path $_.FullName 'bin\Hostx64\x64\lib.exe' }
if (-not (Test-Path -LiteralPath $libExe)) { throw "lib.exe is missing: $libExe" }

$install = Join-Path $OutputRoot 'prefix'
New-Item -ItemType Directory -Force -Path $install | Out-Null

# The build runs in a non-login shell that converts both Windows paths itself.
# Nothing reads a login shell's output as data: a fresh MSYS2 prints profile
# text on its first login, and that text would become part of the path.
$build = @'
set -eu
if [ -z "${LFORGE_BINK2_SOURCE:-}" ]; then
    echo 'LFORGE_BINK2_SOURCE is not set' >&2
    exit 1
fi
if [ -z "${LFORGE_BINK2_PREFIX:-}" ]; then
    echo 'LFORGE_BINK2_PREFIX is not set' >&2
    exit 1
fi
if ! command -v cygpath >/dev/null 2>&1; then
    echo 'cygpath is missing: the MSYS2 usr/bin directory must be on PATH' >&2
    exit 1
fi
if command -v mingw32-make >/dev/null 2>&1; then
    make_cmd=mingw32-make
elif command -v make >/dev/null 2>&1; then
    make_cmd=make
else
    echo 'make is missing: the MSYS2 make package must be on PATH' >&2
    exit 1
fi
source_dir=$(cygpath -u "$LFORGE_BINK2_SOURCE")
prefix_dir=$(cygpath -u "$LFORGE_BINK2_PREFIX")
case "$source_dir" in
    /*) ;;
    *) echo "the source path did not convert to a POSIX path: $source_dir" >&2; exit 1 ;;
esac
case "$prefix_dir" in
    /*) ;;
    *) echo "the prefix path did not convert to a POSIX path: $prefix_dir" >&2; exit 1 ;;
esac
if [ ! -d "$source_dir" ]; then
    echo "source directory not found: $source_dir" >&2
    exit 1
fi
cd "$source_dir"
./configure \
    --prefix="$prefix_dir" \
    --target-os=mingw32 \
    --arch=x86_64 \
    --disable-asm \
    --disable-doc \
    --disable-network \
    --disable-autodetect \
    --disable-programs \
    --disable-everything \
    --enable-decoder=bink2 \
    --enable-decoder=binkaudio_dct \
    --enable-decoder=binkaudio_rdft \
    --disable-avformat \
    --disable-swscale \
    --disable-avdevice \
    --enable-shared \
    --disable-static \
    --extra-ldflags=-static
# This revision emits an empty avfilter_FFLIBS and an avcodec FFLIBS that omits
# avutil, so linking the shared libraries fails without these two corrections.
sed -i 's/^avfilter_FFLIBS=.*/avfilter_FFLIBS=avutil/' ffbuild/config.mak
sed -i 's/^avcodec_FFLIBS=.*/avcodec_FFLIBS=avfilter avutil/' ffbuild/config.mak
"$make_cmd" -j8
'@

$env:LFORGE_BINK2_SOURCE = $source
$env:LFORGE_BINK2_PREFIX = $install
# The program is written to a temporary file that bash reads itself. Passing it
# on the command line would expose every quote in it to the caller's argument
# rules, and its line endings to CRLF translation.
$buildFile = Join-Path ([IO.Path]::GetTempPath()) ('lforge-bink2-' + [guid]::NewGuid().ToString('N') + '.sh')
[IO.File]::WriteAllText($buildFile, ($build -replace "`r`n", "`n"), [Text.UTF8Encoding]::new($false))
try {
    & $BashPath ($buildFile -replace '\\', '/')
    if ($LASTEXITCODE -ne 0) { throw 'the library build failed' }
} finally {
    Remove-Item -LiteralPath $buildFile -Force -ErrorAction SilentlyContinue
    Remove-Item Env:LFORGE_BINK2_SOURCE, Env:LFORGE_BINK2_PREFIX -ErrorAction SilentlyContinue
}

$bin = Join-Path $OutputRoot 'bin'
$lib = Join-Path $OutputRoot 'lib'
$include = Join-Path $OutputRoot 'include'
foreach ($path in $bin, $lib, $include) {
    if (Test-Path -LiteralPath $path) { Remove-Item -LiteralPath $path -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $path | Out-Null
}

$libraries = @(
    @{ Name = 'avcodec'; Major = 63; Headers = 'libavcodec' }
    @{ Name = 'avfilter'; Major = 12; Headers = 'libavfilter' }
    @{ Name = 'avutil'; Major = 61; Headers = 'libavutil' }
)
foreach ($library in $libraries) {
    $folder = Join-Path $source ('lib' + $library.Name)
    $dll = Join-Path $folder ('{0}-{1}.dll' -f $library.Name, $library.Major)
    if (-not (Test-Path -LiteralPath $dll)) {
        throw "missing build output: $dll"
    }
    Copy-Item -LiteralPath $dll -Destination $bin
    $definition = Join-Path $folder ('{0}-{1}.def' -f $library.Name, $library.Major)
    Push-Location $folder
    try {
        & $libExe ('/def:' + (Split-Path $definition -Leaf)) /machine:x64 ('/out:' + (Join-Path $lib ($library.Name + '.lib'))) | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "lib.exe failed for $($library.Name)" }
    } finally {
        Pop-Location
    }
    New-Item -ItemType Directory -Force -Path (Join-Path $include $library.Headers) | Out-Null
    Copy-Item -Path (Join-Path $folder '*.h') -Destination (Join-Path $include $library.Headers)
}

$hashes = Get-ChildItem -LiteralPath $bin -Filter *.dll |
    ForEach-Object { '{0}  {1}' -f (Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash.ToLowerInvariant(), $_.Name }
[IO.File]::WriteAllText(
    (Join-Path $OutputRoot 'manifest.txt'),
    ("source commit $pinned`n" + ($hashes -join "`n") + "`n"),
    [Text.UTF8Encoding]::new($false)
)

Write-Host "Staged the decoder in $OutputRoot"
Write-Host "cargo build and cargo run now link it; LFORGE_BINK2_ROOT is set by .cargo/config.toml."
