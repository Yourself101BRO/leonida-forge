# Leonida Forge internal Beta for Linux x64

This is the command-line interface of the internal Beta for exploring GTA VI
archives. Unpack the tarball and run `./lforge`. Nothing is installed.
Linux x64 is the only Linux target.

The desktop application remains Windows-only; this archive contains the CLI.

## Contents

- `lforge`: command-line interface.
- `builtin.lutbin.zst`: the built-in name table. Keep it beside `lforge`.
- `LICENSE.md`: GNU General Public License v3.0 or later.
- `THIRD-PARTY-NOTICES.md`: bundled components and their licenses.

The package contains no game files, no research data and no installer. Every
archive command reads its input; the CLI never writes to an archive. Only the
commands with an `--output` argument write a file, and only to the path given.

The name table is a separate file, not part of the executable. `lforge` reads
it from its own directory. Without it the CLI still runs, but the built-in
table is empty, so a name resolves only from a local table you supply. A file
that is not a valid name table is refused whole with a warning, and the table
is empty as well. A LUT file with the same base name beside `lforge`
(`murmur3-x64-128.lut`, `joaat.lut`, `joaat-case-sensitive.lut`) is read too and
merged after the built-in records.

## Start

```sh
./lforge --help
./lforge info --json
./lforge archive info game.rpf
./lforge archive ls game.rpf
./lforge archive --exe game.exe ls game.rpf --json
./lforge archive --exe game.exe ls game.rpf --json
```

The CLI validates publication packages for the website importer:

```sh
./lforge-exporter validate catalog-export.zip --json
```

## RPF9 support

RPF9 archives are recognised by their contents, so the extension does not
matter. Archives stored inside other archives are read as well.

Native RPF9 reading is available when the archive's table of contents is stored
without encryption. Leonida Forge then reads native entries with stored bytes,
raw DEFLATE, chunked payloads and companion-file payloads.

Encrypted table-of-contents metadata needs a compatible local executable,
passed with `--exe`. The executable and the archive are read only; the
executable is not copied, and no key state is stored. The metadata signature is
checked before entries are listed or exported. A processed table without a
usable executable fails with an actionable error.
