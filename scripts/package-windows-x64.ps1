# Builds the Windows x64 Beta archive from already built release binaries.
# The release build itself sets RUSTFLAGS="-C target-feature=+crt-static".

[CmdletBinding()]
param(
    [string]$BinDir,
    [string]$OutputDir,
    [string]$Version,
    # A development package may omit the decoder; an official one may not.
    [switch]$AllowMissingDecoder
)

$ErrorActionPreference = 'Stop'
$root = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '..')).Path
Set-Location -LiteralPath $root

if (-not $BinDir) {
    $BinDir = Join-Path $root 'target\x86_64-pc-windows-msvc\release'
}
if (-not $OutputDir) {
    $OutputDir = Join-Path $root 'dist'
}
$BinDir = (Resolve-Path -LiteralPath $BinDir).Path

$metadata = cargo metadata --locked --format-version 1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) {
    throw 'cargo metadata failed'
}
if (-not $Version) {
    $Version = ($metadata.packages |
        Where-Object { $_.name -eq 'lforge-desktop' } |
        Select-Object -First 1).version
}

$desktop = Join-Path $BinDir 'leonida-forge.exe'
$cli = Join-Path $BinDir 'lforge.exe'
$viewer = Join-Path $BinDir 'leonida-forge-world-viewer.exe'
$artifact = Join-Path $BinDir 'builtin.lutbin.zst'
$stager = Join-Path $BinDir 'lforge-lutbin.exe'

if (-not (Test-Path -LiteralPath $artifact -PathType Leaf)) {
    throw "missing built-in name table artifact: $artifact; run scripts/build-windows-x64.ps1, or lforge-lutbin stage --output $BinDir"
}
if (-not (Test-Path -LiteralPath $stager -PathType Leaf)) {
    throw "missing staging tool: $stager; build it with cargo build --release --locked --target x86_64-pc-windows-msvc -p lforge-rage9 --bin lforge-lutbin"
}
& $stager check $artifact
if ($LASTEXITCODE -ne 0) {
    throw "the built-in name table artifact is not valid for the checked-out tables: $artifact"
}

# The pinned decoder source the package notices name. An official package ships
# only libraries a build recorded from this commit. Corresponding source is
# provided by reference: the unmodified upstream revision, plus the build script
# at the application revision this package was built from.
$decoderSourceCommit = '347a3c467ecb806f2e15b60599fb19229ccec69f'
$decoderUpstream = 'https://github.com/librempeg/librempeg'
$decoderLibraries = @('avcodec-63.dll', 'avfilter-12.dll', 'avutil-61.dll')


. (Join-Path $PSScriptRoot 'pe-image.ps1')


function Get-ThirdPartyNotices {
    param($Components)
    $lines = @(
        '# Third-party components'
        ''
        'Leonida Forge is licensed under GPL-3.0-or-later. It includes the'
        'third-party components below in its Windows x64 release build. Each'
        'entry records the license declared by the package metadata; the full'
        'text is in that package''s source.'
        ''
    )
    foreach ($package in $Components) {
        $license = if ($package.license) {
            $package.license
        } elseif ($package.license_file) {
            "see $($package.license_file)"
        } else {
            'license not declared'
        }
        $repository = if ($package.repository) {
            $package.repository
        } elseif ($package.source -match '^git\+(.+?)(\?|#|$)') {
            $Matches[1]
        } else {
            ''
        }
        $line = "- ``$($package.name) $($package.version)``, $license"
        if ($repository) {
            $line += ", $repository"
        }
        $lines += $line
    }
    ($lines -join "`n") + "`n"
}

$desktopPe = Get-PeImage $desktop
$cliPe = Get-PeImage $cli
$viewerPe = Get-PeImage $viewer

$privatePaths = @($env:USERPROFILE, $root) | Where-Object { $_ }
foreach ($image in @($desktopPe, $cliPe, $viewerPe)) {
    if ($image.Machine -ne 0x8664) {
        throw "$($image.Path) is not an x64 executable"
    }
    $crtImports = $image.Imports | Where-Object {
        $_ -match '^(VCRUNTIME|MSVCP|api-ms-win-crt-)'
    }
    if ($crtImports) {
        throw "$($image.Path) still imports the dynamic CRT: $($crtImports -join ', ')"
    }
    $text = [Text.Encoding]::ASCII.GetString([IO.File]::ReadAllBytes($image.Path))
    foreach ($prefix in $privatePaths) {
        if ($text.IndexOf($prefix, [StringComparison]::OrdinalIgnoreCase) -ge 0) {
            throw "$($image.Path) embeds the local path $prefix"
        }
    }
}
if ($desktopPe.Subsystem -ne 2) {
    throw 'leonida-forge.exe does not use the Windows GUI subsystem'
}
if ($cliPe.Subsystem -ne 3) {
    throw 'lforge.exe does not use the Windows console subsystem'
}
if ($viewerPe.Subsystem -ne 2) {
    throw 'leonida-forge-world-viewer.exe does not use the Windows GUI subsystem'
}

# The name table is a separate file; an executable must not carry its bytes.
$container = [IO.File]::ReadAllBytes($artifact)
if ($container.Length -lt 72) {
    throw "$artifact is too small to be a built-in name table"
}
$marker = [Text.Encoding]::GetEncoding(28591).GetString($container, 40, 32)
foreach ($image in @($desktop, $cli, $viewer)) {
    $body = [Text.Encoding]::GetEncoding(28591).GetString([IO.File]::ReadAllBytes($image))
    if ($body.IndexOf($marker, [StringComparison]::Ordinal) -ge 0) {
        throw "$image embeds the built-in name table artifact"
    }
}

$help = & $cli --help 2>&1
if ($LASTEXITCODE -ne 0) {
    throw 'lforge.exe --help failed'
}
if (($help -join "`n") -notmatch 'Usage: lforge') {
    throw 'lforge.exe --help printed no usage text'
}
$info = (& $cli info --json) -join "`n" | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) {
    throw 'lforge.exe info --json failed'
}
if ($info.version -ne $Version -or $info.arch -ne 'x86_64') {
    throw "lforge.exe reports unexpected build information: $info"
}

$name = "leonida-forge-$Version-windows-x64"
$stage = Join-Path $OutputDir $name
if (Test-Path -LiteralPath $stage) {
    Remove-Item -LiteralPath $stage -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item -LiteralPath $desktop, $cli, $viewer, $artifact, (Join-Path $root 'LICENSE.md') -Destination $stage
Copy-Item -LiteralPath (Join-Path $root 'packaging\README.md') -Destination (Join-Path $stage 'README.md')

# The decoder libraries ship beside the executables when a staged build exists.
$decoderRoot = if ($env:LFORGE_BINK2_ROOT) {
    $env:LFORGE_BINK2_ROOT
} else {
    Join-Path $root 'third-party\bink2-win64'
}
$decoderBin = Join-Path $decoderRoot 'bin'
$decoderDlls = @()
if (Test-Path -LiteralPath $decoderBin) {
    $decoderDlls = @(Get-ChildItem -LiteralPath $decoderBin -Filter *.dll)
    if ($decoderDlls.Count -gt 0) {
        Copy-Item -Path (Join-Path $decoderBin '*.dll') -Destination $stage
    }
}
if ($decoderDlls.Count -eq 0 -and -not $AllowMissingDecoder) {
    throw 'the decoder libraries are missing: build them with scripts/build-bink2-win64.ps1, or pass -AllowMissingDecoder for a development package'
}

# The decoder is loaded from the application directory, so what ships is exactly
# the staged libraries, of the right architecture and with known imports. An
# official package also ships only libraries whose manifest records the pinned
# source and their exact bytes; a development package may omit both.
if ($decoderDlls.Count -gt 0) {
    if (-not $AllowMissingDecoder) {
        $shipped = @($decoderDlls | ForEach-Object { $_.Name } | Sort-Object)
        $expected = @($decoderLibraries | Sort-Object)
        if (($shipped -join ',') -ne ($expected -join ',')) {
            throw "the decoder libraries are $($shipped -join ', '), not $($expected -join ', ')"
        }
        $manifest = Join-Path $decoderRoot 'manifest.txt'
        if (-not (Test-Path -LiteralPath $manifest)) {
            throw "the decoder manifest is missing ($manifest): an official package ships only libraries a build recorded from the pinned source"
        }
        $lines = @(Get-Content -LiteralPath $manifest)
        if ($lines.Count -lt 2 -or $lines[0] -notmatch '^source commit ([0-9a-f]{40})$') {
            throw "$manifest does not start with the source commit it was built from"
        }
        if ($Matches[1] -ne $decoderSourceCommit) {
            throw "the decoder manifest records $($Matches[1]), not the pinned $decoderSourceCommit"
        }
        $recorded = @{}
        foreach ($line in $lines | Select-Object -Skip 1) {
            if ($line -match '^([0-9a-f]{64})  (\S+)$') {
                $recorded[$Matches[2]] = $Matches[1]
            }
        }
        foreach ($dll in $decoderDlls) {
            $actual = (Get-FileHash -LiteralPath $dll.FullName -Algorithm SHA256).Hash.ToLowerInvariant()
            if ($recorded[$dll.Name] -ne $actual) {
                throw "$($dll.Name) does not match the hash the decoder manifest records for it"
            }
        }
    }
    # The API sets in api-ms-win-crt-* are part of Windows 10 and later, so they
    # are named here as system libraries rather than redistributables.
    $allowed = @('KERNEL32.dll', 'bcrypt.dll') + $decoderLibraries
    foreach ($dll in $decoderDlls) {
        $image = Get-PeImage (Join-Path $stage $dll.Name)
        if ($image.Machine -ne 0x8664) {
            throw "$($dll.Name) is not an x64 library"
        }
        $unexpected = @($image.Imports | Where-Object {
            $allowed -notcontains $_ -and $_ -notmatch '^api-ms-win-crt-'
        })
        if ($unexpected) {
            throw "$($dll.Name) imports unexpected libraries: $($unexpected -join ', ')"
        }
    }
    $decoderImports = @($desktopPe.Imports | Where-Object { $_ -match '^av(codec|filter|util)-' })
    if ($decoderImports.Count -eq 0) {
        throw 'leonida-forge.exe does not import the packaged decoder, so the build ran without it'
    }
}
$tree = cargo tree --locked --target x86_64-pc-windows-msvc --edges normal --prefix none -p lforge-desktop -p lforge-cli -p lforge-world-viewer
if ($LASTEXITCODE -ne 0) {
    throw 'cargo tree failed'
}
$componentIds = [System.Collections.Generic.HashSet[string]]::new()
foreach ($line in $tree) {
    if ($line -match '^(\S+) v(\S+?)(?:\s+\(|$)') {
        [void]$componentIds.Add("$($Matches[1]) $($Matches[2])")
    }
}
$byId = @{}
foreach ($package in $metadata.packages) {
    $byId["$($package.name) $($package.version)"] = $package
}
$components = $componentIds |
    Sort-Object |
    ForEach-Object { $byId[$_] } |
    Where-Object { $_.source }
$notices = Get-ThirdPartyNotices $components
# Corresponding source is referenced, not shipped. The reference names the
# unmodified upstream revision and the build script at the exact application
# revision this package was built from, so the revision is read here instead of
# being written into a tracked file that would have to name itself.
$sourceRepository = $null
$applicationRevision = $null
if ($decoderDlls.Count -gt 0) {
    $remote = (& git remote get-url origin 2>$null) -join ''
    if ($remote -match 'github\.com[:/]([^/]+/[^/]+?)(?:\.git)?$') {
        $sourceRepository = $Matches[1]
    }
    $applicationRevision = (& git rev-parse HEAD 2>$null) -join ''
    if ($applicationRevision -notmatch '^[0-9a-f]{40}$') {
        $applicationRevision = $null
    }
    if (-not $AllowMissingDecoder) {
        if (-not $sourceRepository) {
            throw 'origin is not a GitHub repository, so the package cannot name the revision that holds scripts/build-bink2-win64.ps1'
        }
        if (-not $applicationRevision) {
            throw 'git rev-parse HEAD returned no commit, so the package cannot name the revision that holds scripts/build-bink2-win64.ps1'
        }
        if (@(& git status --porcelain).Count -gt 0) {
            throw 'the working tree has uncommitted changes; an official package must be built from the committed revision its source reference names'
        }
    }
}
if ($decoderDlls.Count -gt 0) {
    $versions = ($decoderDlls | ForEach-Object { $_.Name }) -join ', '
    $lines = @(
        '## Bink video and audio decoder'
        ''
        "This package ships $versions, shared libraries built without modification from"
        "Librempeg ($decoderUpstream) at commit"
        "$decoderSourceCommit. The Bink video and Bink audio"
        'decoders in that build state the GNU General Public License version 3 or later'
        'in their own source headers, so the libraries are distributed under'
        'GPL-3.0-or-later and this package as a whole is GPL-3.0-or-later, the licence of'
        'LICENSE.md in this package. Librempeg''s configure banner reports version 2.1 of'
        'the Lesser General Public License for this configuration; the per-file terms are'
        'the ones that govern, and they are recorded here deliberately.'
        ''
        'The complete corresponding source of the libraries is the unmodified upstream'
        'revision, at no charge:'
        ''
        "- $decoderUpstream/tree/$decoderSourceCommit"
        "- $decoderUpstream/archive/$decoderSourceCommit.tar.gz"
        ''
        'That revision has no submodules, so the archive is the whole source. The build'
        'inputs are the Leonida Forge build script:'
        ''
    )
    if ($sourceRepository -and $applicationRevision) {
        $lines += "- https://github.com/$sourceRepository/blob/$applicationRevision/scripts/build-bink2-win64.ps1"
    } else {
        $lines += '- scripts/build-bink2-win64.ps1 at the application revision this development build came from'
    }
    $lines += @(
        ''
        'The script records the configure options, the tools it needs and the two'
        'corrections this revision requires to the generated ffbuild/config.mak. It'
        'modifies no source file.'
        ''
        'The libraries are conveyed under section 6(d) of GPLv3. Whoever distributes this'
        'package remains responsible for that source staying available for as long as the'
        'licence requires; if it stops being available there, another location must be'
        'provided. There is no offer of support or warranty beyond the licence.'
    )
    $notices += "`n" + ($lines -join "`n") + "`n"
}
[IO.File]::WriteAllText(
    (Join-Path $stage 'THIRD-PARTY-NOTICES.md'),
    $notices,
    [Text.UTF8Encoding]::new($false)
)

$zip = Join-Path $OutputDir "$name.zip"
if (Test-Path -LiteralPath $zip) {
    Remove-Item -LiteralPath $zip -Force
}
Compress-Archive -Path $stage -DestinationPath $zip -CompressionLevel Optimal

$hash = (Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash.ToLowerInvariant()
$checksum = "$zip.sha256"
[IO.File]::WriteAllText(
    $checksum,
    "$hash  $name.zip`n",
    [Text.UTF8Encoding]::new($false)
)

Write-Host "Created $zip"
Write-Host "Created $checksum"
Write-Host "SHA-256: $hash"
$artifactHash = (Get-FileHash -LiteralPath $artifact -Algorithm SHA256).Hash.ToLowerInvariant()
Write-Host "Name table: $artifactHash ($($container.Length) bytes)"
