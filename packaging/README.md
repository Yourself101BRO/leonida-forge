# Leonida Forge internal Beta for Windows x64

This is an internal Beta for exploring GTA VI archives. Unpack the ZIP and run
an executable. Nothing is installed. Windows 11 x64 is the only supported
target.

## Contents

- `leonida-forge.exe`: desktop explorer.
- `leonida-forge-world-viewer.exe`: standalone World Viewer, opened from the
  desktop **Tools > World Viewer** menu.
- `lforge.exe`: command-line interface.
- `avcodec-63.dll`, `avfilter-12.dll`, `avutil-61.dll`: Bink video and audio
  decoder libraries the desktop app uses for BK2 playback. Their source is
  unmodified upstream Librempeg; see **Corresponding source**.
- `builtin.lutbin.zst`: the built-in name table. Keep it beside the executables.
- `LICENSE.md`: GNU General Public License v3.0 or later.
- `THIRD-PARTY-NOTICES.md`: bundled components and their licenses.

The package contains no game files, no research data and no installer. The
desktop app writes settings under `%APPDATA%\Leonida Forge`. It opens game
files read-only.

The name table is a separate file, not part of the executables. Each
executable reads it from its own directory. Without it the applications still
run, but the built-in table is empty, so a name resolves only from a local
table you supply. A file that is not a valid name table is refused whole with
a warning, and the table is empty as well. A LUT file with the same base name
beside the executables (`murmur3-x64-128.lut`, `joaat.lut`,
`joaat-case-sensitive.lut`) is read too and merged after the built-in records.

## Start

Double-click `leonida-forge.exe`. The explorer opens the last folder you used,
or the configured GTA VI folder. Use **File > Set GTA VI Folder** or **File >
Open Folder** to choose one.

The World Viewer is a separate executable beside the desktop app. Set the GTA VI
folder and executable first, then choose **Tools > World Viewer**. The desktop
app reports a missing viewer, a missing installation, or a failed launch in a
message card; it does not embed the viewer.

For the CLI:

```sh
lforge --help
lforge info
lforge archive info game.rpf
lforge archive ls game.rpf
lforge archive --exe game.exe ls game.rpf --json
lforge archive --exe game.exe info game.rpf --json
```

## RPF9 support

The explorer opens RPF9 and ZIP archives like folders. Archives are recognised
by their contents, so the extension does not matter. Archives stored inside
other archives open as well, up to eight levels deep.

Native RPF9 reading is available when the archive's table of contents is stored
without encryption. Leonida Forge then reads native entries with stored bytes,
raw DEFLATE, chunked payloads and companion-file payloads.

Encrypted table-of-contents metadata needs a compatible local executable. In the
explorer, choose **File > Select Game Executable…** and pick the game's main
`.exe`. **File > Clear Executable** removes the selection. Only the path is
stored. The executable and the archive are read only; the executable is not
copied, and no key state is stored. The metadata signature is checked before
native entries are listed or exported. A processed table without a usable
executable fails with an actionable error. Payload bytes are not covered by the
metadata signature.

The CLI takes the same executable with `--exe`.

## BK2 playback

The desktop app plays the game's BK2 movies (KB2n and KB2j) with their Bink
sound. Double-click a movie in the explorer or use the search to find one. The
window has play, pause, stop, restart and a seek bar; a movie with more than
one sound track offers a track selector, and it has mute, volume and
fullscreen controls. Space plays or pauses, and Escape leaves fullscreen.
Seeking lands on an exact sample, and the picture is scaled to the window. The
movie is read into a temporary file, so playback never writes to the
installation.

## Features

- Browse folders, ZIP archives and RPF9 archives as one tree, including
  folders reconstructed from verified RPF9 relative paths, or switch a native
  archive to one flat list of all its rows.
- Filter the current listing by visible label, stored name hash or key, and
  type.
- List an RPF9 archive's own entries after authenticating its table of contents
  against a local game executable.
- Inspect any file as bytes in the Binary Inspector.
- Export an entry from its context menu or from **File > Save Selection As**.
- Extract one entry, a folder subtree or every entry of an archive from the
  CLI with `lforge archive extract`.
- Index native hashes, harvest candidate names from readable payloads and the
  local executable, and export validated LUT files with `lforge debug names`.
- List, search and extract entries of authenticated native rows with
  `lforge archive ls`, `search` and `extract`, and audit the LUTs with
  `lforge debug names audit`.
- Play BK2 movies with their sound in a window of their own, without leaving
  the explorer.

## Known limitations

- Encrypted RPF9 table-of-contents metadata needs a compatible local
  executable. Without one, the archive cannot be listed.
- Native entries are labelled by a verified unambiguous name when the built-in
  name table, a LUT file beside the executables, or a local `<archive>.names.txt`
  table supplies one, otherwise by the stored key in
  canonical hexadecimal form. A verified relative path is shown as folders; rows
  without one are grouped last in `Unnamed Entries`. Row numbers remain the entry
  paths. Only `rpf` to type 0 is a confirmed extension. Types 11, 14 and 255
  use the 32-bit key class; types 11 and 14 still have no confirmed extension.
  Many rows remain unresolved, and a hash match is a candidate, not proof of the
  original developer filename.
- Payload transforms and compression modes beyond the supported list are
  refused rather than guessed.
- All file access is read-only.
- One export runs at a time. The save dialog takes the slot before it opens,
  so a second request is refused until the first finishes or is cancelled.
- Files read from an archive are capped at 512 MB. The 3D viewport needs a
  Direct3D 12 capable GPU; the explorer and export do not.
- 4K movies can drop frames or hold the picture on a machine whose decoder
  cannot keep up. The sound and media time keep running, so the movie still
  ends on time.

## Export safety

Export writes to a temporary file in the destination folder and moves it into
place only after the whole payload decodes. A failed or cancelled export leaves
no partial final file. An existing file is replaced only after you confirm it
in the save dialog. A successful export does not prove the bytes are an
authentic original file.

## Verification

This Beta requires no Visual C++ Redistributable. The packaged executables use
the static MSVC runtime. `lforge.exe` and the World Viewer import only Windows
system DLLs. The desktop app also imports `avcodec-63.dll` and `avutil-61.dll`
from the package, and `avfilter-12.dll` ships beside them.

## Corresponding source

The decoder libraries are built, unmodified, from Librempeg at commit
`347a3c467ecb806f2e15b60599fb19229ccec69f`, which Leonida Forge records as the
`third-party/bink2-src` submodule:

- https://github.com/librempeg/librempeg/tree/347a3c467ecb806f2e15b60599fb19229ccec69f
- https://github.com/librempeg/librempeg/archive/347a3c467ecb806f2e15b60599fb19229ccec69f.tar.gz

That revision has no nested submodules, so the archive is the whole of its
source.
`scripts/build-bink2-win64.ps1` in the Leonida Forge repository, at the revision
this package was built from, records the configure options, the tools it needs
and the two corrections this revision requires to the generated
`ffbuild/config.mak`. The script modifies no source file.

GPLv3 section 6(d) covers this access. Whoever distributes this package remains
responsible for keeping that source available for as long as the licence
requires; if it stops being available at those locations, another one must be
provided.

## License and disclaimer

Leonida Forge is free software under the GNU General Public License v3.0 or
later. See `LICENSE.md`. `THIRD-PARTY-NOTICES.md` names every bundled component
and its licence. The Bink decoder libraries `avcodec-63.dll`, `avfilter-12.dll`
and `avutil-61.dll` are built from Librempeg and are distributed under
GPL-3.0-or-later; **Corresponding source** names where that source is published
and the script that rebuilds them.

Leonida Forge is an independent, unofficial community project. It is not
affiliated with or endorsed by Rockstar Games or Take-Two Interactive. Grand
Theft Auto and related trademarks belong to their respective owners.
