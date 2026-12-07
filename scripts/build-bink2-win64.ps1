# Builds the Bink decoder library that the desktop player links against.
#
# The library is unmodified upstream source at a pinned commit, built into
# shared libraries with only the three decoders this project needs. The result
# is a prefix that LFORGE_BINK2_ROOT points at: include/ for the headers, lib/
# for MSVC import libraries and bin/ for the DLLs the package ships.
#
# Prerequisites: a POSIX shell (Git for Windows), MinGW-w64 with nasm, GNU make,
# and a Visual Studio installation that provides lib.exe.
#
# The source tree must be the pinned commit named below; pass a checkout or a
# tarball of it. Nothing here downloads code.

[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)][string]$Source,
    [string]$OutputRoot,
    [string]$BashPath = 'C:\Program Files\Git\bin\bash.exe'
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $root

$pinned = '347a3c467ecb806f2e15b60599fb19229ccec69f'
if (-not $OutputRoot) {
    $OutputRoot = Join-Path $root 'third-party\bink2-win64'
}
$OutputRoot = [IO.Path]::GetFullPath($OutputRoot)

$source = (Resolve-Path -LiteralPath $Source).Path
if (Test-Path -LiteralPath (Join-Path $source '.git')) {
    $head = (& git -C $source rev-parse HEAD).Trim()
    if ($LASTEXITCODE -ne 0) { throw 'git rev-parse failed' }
    if ($head -ne $pinned) {
        throw "the source is at $head, not the pinned $pinned"
    }
}

foreach ($tool in 'gcc.exe', 'nasm.exe', 'mingw32-make.exe') {
    if (-not (Get-Command $tool -ErrorAction SilentlyContinue)) {
        throw "missing build tool: $tool (install a MinGW-w64 distribution and put it on PATH)"
    }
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
$unixSource = (& $BashPath -lc "cygpath -u '$source'").Trim()
$unixInstall = (& $BashPath -lc "cygpath -u '$install'").Trim()

# Bink audio and video only. No avformat: the project parses the container
# itself, so the library is a codec. No assembly keeps the build reproducible.
$configure = @(
    "./configure"
    "--prefix=$unixInstall"
    '--target-os=mingw32'
    '--arch=x86_64'
    '--disable-asm'
    '--disable-doc'
    '--disable-network'
    '--disable-autodetect'
    '--disable-programs'
    '--disable-everything'
    '--enable-decoder=bink2'
    '--enable-decoder=binkaudio_dct'
    '--enable-decoder=binkaudio_rdft'
    '--disable-avformat'
    '--disable-swscale'
    '--disable-avdevice'
    '--enable-shared'
    '--disable-static'
    '--extra-ldflags=-static'
) -join ' '

$build = @"
set -e
cd '$unixSource'
$configure
# This revision emits an empty avfilter_FFLIBS and an avcodec FFLIBS that omits
# avutil, so linking the shared libraries fails without these two corrections.
sed -i 's/^avfilter_FFLIBS=.*/avfilter_FFLIBS=avutil/' ffbuild/config.mak
sed -i 's/^avcodec_FFLIBS=.*/avcodec_FFLIBS=avfilter avutil/' ffbuild/config.mak
mingw32-make -j8
"@
& $BashPath -lc $build
if ($LASTEXITCODE -ne 0) { throw 'the library build failed' }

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
Write-Host "Set LFORGE_BINK2_ROOT=$OutputRoot before building the desktop application."
