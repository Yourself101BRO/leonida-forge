# Reads the imports of a 64-bit PE image without a developer toolchain.
# Shared by the Windows build and package scripts so both judge the same bytes.

function Read-AsciiZ {
    param([byte[]]$Bytes, [int]$Offset)
    $end = $Offset
    while ($end -lt $Bytes.Length -and $Bytes[$end] -ne 0) {
        $end++
    }
    [Text.Encoding]::ASCII.GetString($Bytes, $Offset, $end - $Offset)
}

function Convert-RvaToOffset {
    param(
        [byte[]]$Bytes,
        [int]$SectionTable,
        [int]$SectionCount,
        [uint32]$Rva
    )
    for ($i = 0; $i -lt $SectionCount; $i++) {
        $section = $SectionTable + 40 * $i
        $virtualSize = [BitConverter]::ToUInt32($Bytes, $section + 8)
        $virtualAddress = [BitConverter]::ToUInt32($Bytes, $section + 12)
        $rawSize = [BitConverter]::ToUInt32($Bytes, $section + 16)
        $rawOffset = [BitConverter]::ToUInt32($Bytes, $section + 20)
        $span = [Math]::Max($virtualSize, $rawSize)
        if ($Rva -ge $virtualAddress -and $Rva -lt ($virtualAddress + $span)) {
            return [int]($Rva - $virtualAddress + $rawOffset)
        }
    }
    throw ('RVA 0x{0:X} is not mapped by a section' -f $Rva)
}

function Get-PeImage {
    param([string]$Path)

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "missing executable: $Path"
    }
    $bytes = [IO.File]::ReadAllBytes($Path)
    if ($bytes.Length -lt 0x40) {
        throw "$Path is too small to be a PE image"
    }
    $pe = [BitConverter]::ToInt32($bytes, 0x3C)
    if ($pe -lt 0 -or $pe + 24 -ge $bytes.Length) {
        throw "$Path has no PE header"
    }
    if ($bytes[$pe] -ne 0x50 -or $bytes[$pe + 1] -ne 0x45 -or
        $bytes[$pe + 2] -ne 0 -or $bytes[$pe + 3] -ne 0) {
        throw "$Path is not a PE image"
    }

    $coff = $pe + 4
    $machine = [BitConverter]::ToUInt16($bytes, $coff)
    $sectionCount = [BitConverter]::ToUInt16($bytes, $coff + 2)
    $optionalSize = [BitConverter]::ToUInt16($bytes, $coff + 16)
    $optional = $coff + 20
    $magic = [BitConverter]::ToUInt16($bytes, $optional)
    if ($magic -ne 0x20B) {
        throw "$Path is not a 64-bit PE image"
    }
    $subsystem = [BitConverter]::ToUInt16($bytes, $optional + 68)
    $directoryCount = [BitConverter]::ToUInt32($bytes, $optional + 108)
    $sectionTable = $optional + $optionalSize

    $imports = @()
    if ($directoryCount -gt 1) {
        $importRva = [BitConverter]::ToUInt32($bytes, $optional + 112 + 8)
        if ($importRva -ne 0) {
            $position = Convert-RvaToOffset $bytes $sectionTable $sectionCount $importRva
            while ($position + 20 -le $bytes.Length) {
                $nameRva = [BitConverter]::ToUInt32($bytes, $position + 12)
                $firstThunk = [BitConverter]::ToUInt32($bytes, $position + 16)
                if ($nameRva -eq 0 -and $firstThunk -eq 0) {
                    break
                }
                if ($nameRva -eq 0) {
                    throw "$Path has a malformed import descriptor"
                }
                $nameOffset = Convert-RvaToOffset $bytes $sectionTable $sectionCount $nameRva
                $imports += Read-AsciiZ $bytes $nameOffset
                $position += 20
            }
        }
    }

    [pscustomobject]@{
        Path = $Path
        Machine = $machine
        Subsystem = $subsystem
        Imports = $imports
    }
}

# The decoder libraries the desktop binary must import when the build carries it.
function Get-DecoderImports {
    param($Image)

    @($Image.Imports | Where-Object { $_ -match '^av(codec|filter|util)-' })
}
