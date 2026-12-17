# Leonida Forge

**Open-source GTA VI research and modding toolkit.**

Leonida Forge is a community-driven project dedicated to researching GTA VI's file formats and scripting systems, and building tools to explore, analyze, and eventually modify them.

The project aims to provide a native desktop application and CLI featuring archive exploration, script decompilation, native function research, asset conversion, and future Blender integration.

Our goal is to make GTA VI modding more accessible through open research, shared knowledge, and reliable tooling.

## Documentation

- [docs/formats/capability.md](docs/formats/capability.md): what the application does with each format.
- [docs/formats/rpf9-entry-classification.md](docs/formats/rpf9-entry-classification.md): how an entry is classified and dispatched.
- [docs/formats/rpf9-authentication.md](docs/formats/rpf9-authentication.md): the metadata authentication chain.
- [docs/formats/odrp.md](docs/formats/odrp.md), [pmap.md](docs/formats/pmap.md) and [rbf0.md](docs/formats/rbf0.md): metadata decoders.
- [docs/animation.md](docs/animation.md), [docs/skinning.md](docs/skinning.md) and the `docs/metadata-*.md` notes: implementation detail.

GTA VI format research and its evidence live in the research repository. This repository documents the software, not the game.

## Building

The desktop application builds on Windows 11 x64 only. The CLI also builds on
Linux x64; the Beta workflow checks, tests and packages both platforms and
publishes them in one pre-release, with `lforge` and its checksum.

Requirements for the desktop application:

- [rustup](https://rustup.rs). `rust-toolchain.toml` pins the toolchain, and rustup installs it on first use.
- Visual Studio Build Tools with the "Desktop development with C++" workload and a Windows SDK. GPUI needs the SDK's resource compiler.
- A GPU with Direct3D 12 support for the 3D viewport.

The first build fetches GPUI from the Zed repository, which takes a few minutes.

```sh
cargo run -p lforge-desktop    # desktop application
cargo run -p lforge-cli -- info --json
cargo test --workspace
```

The CLI alone has no Windows-only dependency:

```sh
cargo build --release -p lforge-cli
```

### Video decoding

Playing BK2 movies needs a decoder library that is built separately from this
repository and is not committed. Without it the crate compiles a backend that
reports the decoder as unavailable and the desktop shows the structural view of
a movie instead of the player.

The pinned upstream checkout is the `third-party/bink2-src` submodule, so the
revision a build uses is the one the superproject records.

```powershell
# Once per clone: fetch the pinned upstream source.
git submodule update --init third-party/bink2-src

# First Windows build: the bink2 crate builds the library into
# third-party\bink2-win64 (ignored by git) and links it.
cargo build -p lforge-desktop

# The release scripts find the staged build by themselves.
scripts\build-windows-x64.ps1
```

`.cargo/config.toml` points `LFORGE_BINK2_ROOT` at the staged directory for every
cargo invocation, and the crate copies the shared libraries beside the
executables it produces, so `cargo build`, `cargo run` and `cargo test` need no
exported variables. `LFORGE_BINK2_AUTOBUILD=0` turns the on-demand build off, and
a clone without the submodule still builds the metadata-only backend.
`scripts\build-bink2-win64.ps1` rebuilds the library explicitly. The build script
records the exact configuration, and the package ships the shared libraries
beside the executables together with the licence notice. The libraries are
GPL-3.0-or-later, the same licence as this repository, because the Bink decoders
they contain state that licence in their own source headers; the notice names the
commit and the script that rebuilds them.

The same licence requires the corresponding source wherever the libraries are
distributed. A package therefore references the unmodified upstream revision at
the pinned commit, plus `scripts/build-bink2-win64.ps1` at the application
revision the package was built from, which records the configuration and the two
corrections to the generated `ffbuild/config.mak`. The notices in the package and
the Beta release notes carry those references;
`scripts/bundle-bink2-source.sh` is an offline contingency tool that archives a
checkout at the pinned commit together with that build script and the
configuration it applies. A checkout is refused unless its HEAD is the pinned
commit and its tree is clean.

## Built-in name table

RPF9 archives store hashes, not names. The built-in name table is generated
from the sharded sources under `crates/rage9/data/` and ships as one file,
`builtin.lutbin.zst`, beside the executables. No executable embeds it: a
runtime reads the file from its own directory. Without it the built-in table
is empty; an unusable file is refused whole with a warning and leaves the same
empty table. Either way the application still runs and any LUT file you put
beside the executable is read and merged.

For a development build, stage the file beside the executable:

```sh
cargo run --release -p lforge-rage9 --bin lforge-lutbin -- stage target/debug
```

The release scripts run the same step beside the release executables.
`lforge-lutbin` is a development tool and is not packaged. It has three
subcommands:

- `stage --output <dir>` encodes the checked-in shards and writes
  `builtin.lutbin.zst` into `<dir>`.
- `check <artifact>` decodes an artifact, regenerates it from the shards and
  fails if the bytes differ, so a stale file cannot be packaged.
- `shard --input <lut> --output <dir>` splits one canonical version 8 table
  into the sixteen shards `0.lut` to `f.lut` of the directory named by the
  table's namespace. Each shard holds the records whose canonical key starts
with its hexadecimal digit, in ascending key order, under the table header.

A shard tree is one directory per algorithm under `crates/rage9/data/`
(`murmur3-x64-128`, `joaat`, `joaat-case-sensitive`), each with exactly
sixteen `.lut` files. The build fails on a missing, extra, misplaced or invalid
shard, and the built-in tests prove that joining the shard records reproduces
the canonical tables.

## Testing

`cargo test --workspace` is the regular suite and what CI runs. It needs no game
installation: every fixture is synthetic, built in memory or in a temporary
directory.

The CLI tests that inspect and extract archives run the real `lforge` binary.
The tests run without a name table beside the binary, so a name command
decodes the table only when the test stages one with
`lforge-lutbin stage`. A command that resolves no name never reads the table.
Keep new
cases on the smallest component that can prove the behaviour: argument parsing,
selector validation and serialisation have unit tests in the crate; a subprocess
test is for dispatch, exit codes, output and end-to-end wiring.

An optional faster runner is [cargo-nextest](https://nexte.st). The `perf`
profile writes one JUnit record per test so the slowest tests can be read from
`target/nextest/perf/`:

```sh
cargo install cargo-nextest --locked
cargo nextest run --workspace --profile perf
```

`--slow-timeout 500ms` reports every test above the per-test budget without
changing the suite. Doctests are not run by nextest; run `cargo test --doc`
separately after a change to documentation examples.

Actual-game validation is separate from the regular suite. Those tests carry
`#[ignore]` and name the environment variables they need, for example:

```sh
$env:LF_TEST_ARCHIVE = 'X:\path\to\common.rpf'
$env:LF_TEST_EXECUTABLE = 'X:\path\to\game.exe'
$env:LF_TEST_LUT_ARTIFACT = 'X:\path\to\builtin.lutbin.zst'
cargo test -p lforge-core --test resolver_real_archive -- --ignored
```

They must not be changed to run by default: they depend on a local installation,
and a missing file would turn into a failure rather than a skip. The GPU
integration tests in `crates/renderer` and `crates/animation` need a working
adapter; `cargo test --workspace` runs them when one exists.

The desktop executable is `leonida-forge.exe` and the CLI is `lforge.exe`.
The desktop app stores its settings in `%APPDATA%\Leonida Forge\settings.json`.
Debug builds have a **Tools > Renderer Demo** window for the 3D renderer.
**Tools > World Viewer** opens the standalone World Viewer executable with the
configured installation. Set `WGPU_BACKEND` (for example `vulkan`) to run it on
a backend other than Direct3D 12.
Set `RUST_LOG=warn` to see log output from debug builds. Release builds have no console.

## World viewer

The World Viewer is a standalone executable, `leonida-forge-world-viewer.exe`
(package `lforge-world-viewer`). It loads native world data, renders it in a
GPUI window, and supports free-flight navigation. It reads the installation
paths from `%APPDATA%\Leonida Forge\settings.json` unless `--game-root` and
`--executable` are given on the command line. The desktop app launches the same
executable from **Tools > World Viewer**; it does not embed a viewer.

```sh
cargo run -p lforge-world-viewer --bin leonida-forge-world-viewer -- \
  --game-root "$GTA6_ROOT" \
  --executable "$GTA6_ROOT/game.exe"
```

The default area covers the café placement scope near `1890,1160,4.8`. The
standalone viewer also accepts area overrides, which are useful for checking a
different native scope without editing the sidebar fields:

```sh
cargo run -p lforge-world-viewer --bin leonida-forge-world-viewer -- \
  --game-root "$GTA6_ROOT" \
  --executable "$GTA6_ROOT/game.exe" \
  --placement-scope "levels/americas/map/environment/island_01/lo_lowlands/lo_spl/lo_spl_metadata.rpf" \
  --terrain-scope "" \
  --center "-1631.57,3979.15,37.97" \
  --placement-radius 200 \
  --terrain-radius 1
```

Relative scopes are expanded under `<game-root>/levels.rpf!`; a value that
already contains `!` is used as written. An empty terrain scope disables the
terrain probe. `--textures` starts in textured mode; the sidebar toggles it
later. `--placement-radius` and `--terrain-radius` must both be positive even
when terrain is disabled.

A metadata archive holds the maps of one cell or cell group, so an area that
crosses such a boundary needs the neighbouring archives. Both scope fields and
both flags take a comma-separated list: each placement scope becomes one
placement probe at the placement radius, each terrain scope one HD-terrain
probe at the terrain radius, and a placement a second scope offers again is
contributed once.

```sh
cargo run -p lforge-world-viewer --bin leonida-forge-world-viewer -- \
  --game-root "$GTA6_ROOT" \
  --executable "$GTA6_ROOT/game.exe" \
  --placement-scope "levels/americas/map/environment/island_01/city/sb1/sb1_metadata.rpf" \
  --terrain-scope "levels/americas/map/terrain/n01_e01_n04_e04/n01_e01_n04_e04_metadata.rpf,levels/americas/map/terrain/n01_e05_n04_e08/n01_e05_n04_e08_metadata.rpf" \
  --center "2040,1160,4.8" \
  --placement-radius 200 \
  --terrain-radius 200
```

Placement maps are composed by their native content-set name. A map that stores
a non-zero content-set name is conditional content: it belongs to one named
variant such as a clean or damaged bridge, and the variant a running game has
active is not recorded in the installation. The viewer loads the streamed base
by default, omits the conditional maps, and reports how many conditional maps
and sets it left out; the status line also states how many conditional entities
in the requested radius were excluded.
`--content all` composes every decoded map instead, which is a diagnostic union
of all variants rather than a game state. `--content-set <hash>` (repeatable)
adds the maps of one named set to the streamed base; a second set can be
compared by loading it separately. `--map-budget <n>` raises the decoded-map
cap. The default of 6,144 covers the largest single city scope of the sampled
installation; the detail line reports how many maps of a scope were decoded, and
says so when the budget stopped short of the rest. A load also has an aggregate
decoded-byte budget of 1 GiB: a dense area that exceeds it fails with the
resource that crossed it rather than dropping geometry silently, so a smaller
radius is the way to inspect the same place. The same typed input is available
on the CLI:

```sh
lforge debug world probe "$GTA6_ROOT/levels.rpf!levels/americas/map/environment/island_01/city/sb1/sb1_metadata.rpf" \
  --at 1655,1341,5 --radius 30 --exe "$GTA6_ROOT/game.exe" \
  --content-set 0x1F4A8613
```

The sidebar also selects sets by hand for the loaded area. Its **Content sets**
section groups the area's decoded maps by the set name they carry and offers
**Include set** or **Exclude set** on each. A set that several maps carry is one
control, because the stored name is all those maps share; the row states how
many maps and entities it covers and names them. **Base preview** clears the
selection and **All content** composes every decoded map. Sets are independent:
nothing in the data makes two of them exclusive. The pending selection is shown
under the buttons, is kept across **Retry**, and applies on the next **Load
Area**, which evaluates it before any asset work. A hash is shown when no name
table resolves the map, and a label two maps share gains the map's archive and
row identity. The section lists only the sets the loaded area presents, so it is
a manual inspection of that area and not a browser for every set in the
installation.

The entity-set arrays some interior maps declare are parsed but not composed:
a set holds `CEntityDef` records the map stores outside its `entities` array,
every member resolves to a placement, and the activation and add-or-replace
rules are not established. No sampled map stores a default entity set, so the
viewer never hides or adds members; the probe reports each set's member and
resolution counts instead. Map-parent and light-map hashes are resolved against
the decoded map names and reported as resolved or unresolved references; no
parent transform is applied because the stored placements are already absolute.

The viewer loads on a background executor. **Load Area** requests the edited
fields, **Cancel** stops the active load, and **Retry** re-reads the installation
settings. WASD moves, Q/E moves down/up, right-drag looks, Shift is faster, and
the wheel changes speed. **Go** moves the camera to the typed `X,Y,Z`
coordinate. The camera starts near the requested centre and the status bar
reports the selected, placed, skipped, terrain and conditional-content counts.

In textured mode a surface samples its diffuse texture. A material whose shader
binds no diffuse samples that shader's dirt diffuse texture instead. The magenta
checker remains only for materials that bind no colour texture at all, and for
a material whose colour texture is declared but could not be resolved.

`lforge-world-runtime` assembles a scene from the installed game when it is
called. It reads the resolver's bounded placements, opens the assets from the
archive tree, decodes their geometry and textures, and applies each placement
transform. It keeps no index, cache file or derived database between runs.
Requests carry a per-asset byte cap, an aggregate decoded-byte cap shared with
external texture payloads, and expanded-scene limits; cache hits add no bytes.

```sh
cargo run -p lforge-world-runtime --example world_png -- \
  --game-root "$GTA6_ROOT" \
  --archive "$GTA6_ROOT/levels.rpf!levels/americas/map/environment/island_01/city/sb1/sb1_metadata.rpf" \
  --at 1890,1160,4.8 --radius 12 --textures --out world.png

cargo run -p lforge-desktop --example world_viewer -- \
  --game-root "$GTA6_ROOT" \
  --archive "$GTA6_ROOT/levels.rpf!levels/americas/map/environment/island_01/city/sb1/sb1_metadata.rpf" \
  --at 1890,1160,4.8 --radius 12 --textures
```

The desktop example loads the scene on a background executor and renders
offscreen; left-drag orbits, middle-drag pans, and the wheel zooms.

## Binary Inspector

Double-click a file the explorer cannot otherwise open, or right-click any file and choose **Open in Binary Inspector**.
Files inside archives are extracted to a temporary file first, up to 512 MB.

The format recogniser and parsers live in `lforge-core`, so the desktop Binary
Inspector and the CLI agree about what a format is. The CLI reaches them through
`lforge archive inspect` for an archive entry and through `lforge debug archive
inspect` for the row-level diagnostics; it has no separate plain-file command.

A format is recognised from the first bytes, never from the extension. The
inspection document reports the recognised format, its parsed structure, the
byte ranges that were read and the ranges that were left uninterpreted. `--sample` bounds how many records and entries are listed, `--blocks` reads every block's storage selector instead of the first few, and `--verify` inflates every zlib block and reports what failed.

Known formats are the RDS5 container, whose header, record array, ETPF chunk extent, block catalogue, block storage classes and per-element descriptors are parsed, and whose first element's byte chain is reconstructed in the Binary Inspector; the RBF0 document, whose header, object tree, name dictionary, field names, attributes and text nodes are parsed from its token stream; the GFx version-42 container, whose header, extent, frame fields and tag walk are parsed while tag bodies stay opaque; PSIN, whose section walk, block and section tables and `CHKS` checksum are parsed and whose `LSCH` and `PMAP` families decode their schema, instance records and observed value forms; EDUP, whose entry framing and opaque trailing blob are parsed; ADAT, whose header, per-stream tables, chunk records and the 2,048-byte packet framing of its `0x0B` streams are walked; KB2j and KB2n, whose header, frame index and per-frame audio record framing are walked; and RPF9, which the archive commands read. A structural parse does not imply a semantic decode: PSIN gives no tag or field a meaning, EDUP compares no key unless a store set is supplied, ADAT names no codec and decodes no audio, and KB2 decodes no frame. RDS5 reconstruction produces bytes, not an image. No payload bytes are printed: RBF0 names and text values are reported as lengths and SHA-256 digests only, and EDUP entry fields are reported as counts. A token stream, tag walk or section walk that breaks its grammar stops the parse and reports the offset where it stopped. A structure that breaks the documented contract is reported and exits with code 1; a file that matches no format is reported as unrecognised and still exits with code 0.

## Text viewer

Double-click a payload whose bytes are text, and it opens read-only with line numbers, syntax colours, find and go to line. The bytes decide: UTF-8, UTF-8 with a byte-order mark, UTF-16 LE or BE, no zero bytes and no control characters at a density text does not have. The extension only names the language of a payload that already passed. A text payload the Explorer cannot name still opens as text. The window shows the payload's canonical resource path, the same one the file views show, which is a verified name or a stored key; the archive's internal row number is never part of it.

Right-click any file and choose **Open as Text** to open it whatever the check says. The viewer then says why the bytes are not text and shows them with the encoding that was chosen. **View** offers UTF-8, UTF-16 LE/BE and the legacy code pages Windows-1252, Windows-1251, ISO-8859-15, Shift_JIS, GBK, Big5 and EUC-KR; changing it reindexes the payload. Sequences a decode cannot read are counted in the status bar instead of being presented as text.

Colours cover XML, HTML, JSON, YAML, INI, TOML, CSV and TSV, Lua and JavaScript, and a comment, template string, long string or YAML block scalar keeps its colour on every line it covers. Columns are terminal cells: a combining mark takes none and a wide character takes two, so the caret, the selection and the match columns agree on text that is not ASCII.

Find folds case over Unicode, not only ASCII: `Σ` matches `σ`, and a fold that changes length still points at the character it came from. **F3** steps through every match, including matches beyond the 50,000 kept in memory: the next chunk is read on demand. A selection copies up to 32 MB and says so when it is larger. A payload with more than 10,000,000 lines, or a line over 64 MiB, is refused with the reason rather than truncated.

## Texture viewer

Double-click a `.ttpf` texture store, or a type-5 RAGE resource row, to open it as a texture. Right-click either and choose **Open as Texture** to open it from the menu.
A store with one texture opens the single-image viewer. A store with several opens the dictionary viewer: a scrollable list with thumbnails and metadata on the left, and the selected texture on the right.
Double-click an entry, or press Enter, to open that texture in its own window.
Both windows share fit-to-window scaling, wheel zoom, drag panning, a transparency checkerboard and a mip selector when more than one level is available.

Decoding lives in `lforge-texture`, outside the UI.
It decodes format 28 as linear RGBA8, formats 71 and 72 as BC1, format 77 as BC3, format 80 as BC4, format 83 as BC5 and formats 98 and 99 as BC7, with row-major 4 x 4 blocks.
Format 54 is decoded as R16_FLOAT as a candidate reading; no simple-2D sample confirms it.
Only simple 2D textures are decoded. A kind that is not 2, or an array of more than one slice, is reported as unsupported.
Block storage classes `0x20` (zlib) and `0x00` (stored) are decoded, and the six BCPack classes `0x04`, `0x0C`, `0x10`, `0x14`, `0x18` and `0x1C` reconstruct their BCn block bytes in stored order. Other values are reported by value and not decoded.
RDS5 levels are stored smallest first and the stream is right-aligned in the descriptor range, so the viewer reads level 0 from the end of that range. The descriptor's mip word is shown, but its relation to a level count is not established.
A type-5 RAGE resource row whose system segment passes the dictionary grammar opens in the same dictionary viewer. The viewer reads the system and graphics split from the row's chunk table and page map. A type-5 row that is not a dictionary, or whose split cannot be established, opens in the Binary Inspector instead. A native dictionary record with no stored name is shown with a synthesized `Texture N` label; the label is not a recovered name.
Native dictionary records carry one stored level in the sampled assets. A non-zero `+0x40` stores that level as a 4 KiB tile grid; the viewer reorders it before decoding. Only level 0 is exposed; the raw mip word is shown without turning allocation padding into another level.

## RPF9 archives

The explorer opens RPF9 and ZIP archives like folders. Double-click one to browse it.
Archives are recognised by their contents, so the file extension does not matter.
Archives stored in other archives open the same way, up to 8 levels deep.
The explorer decompresses each one to a temporary file, up to 512 MB each and 2 GB per chain.
To see the raw archive bytes, right-click it and choose **Open in Binary Inspector**.

When the RPF9 table of contents is stored without encryption, Leonida Forge reads its entries directly.
In retail game archives the engine processes the table before reading it.
For those archives Leonida Forge authenticates the table against a compatible local game executable that you select, and then lists the archive's own entries.
Without such an executable, or when authentication fails, the operation fails with an actionable error and suggests selecting the executable.
No entry is inferred from payload data, and no scan fallback is used.

## Saving a file

Right-click a file and choose **Save As…**, or use the same action in a viewer or in the search window.
The dialog suggests the entry's label and opens in the directory used last.
The payload streams from the archive to a temporary file beside the destination and is renamed into place only when every byte is written and the length matches.
A failed or cancelled export leaves the destination untouched and removes the temporary file.
The status bar shows the written bytes against the entry size, and **Cancel** stops the run.
A destination inside the game installation is refused, with links resolved first.
The dialog confirms an existing destination, and a file that appears between the dialog and the start is never overwritten.
A result card is shown only when the export took at least a second or wrote at least 64 MiB.

## Media view

Double-click a Bink2 video (`.bk2`) or an ADAT audio entry to open its media view.
For KB2 a build with a decoder opens the video player instead; a build without
one shows this view, which reports the variant, frame count, dimensions, frame
rate, duration, audio track count and track sample rates.
For ADAT it reports the variant, the stream, packet and data-block counts, the sample rates, the codec bytes and the packet-framing check.
Fields whose meaning is not established stay hexadecimal and carry `(meaning unknown)`.

An ADAT bank plays: its `0x0B` streams are Opus, and the window lists every stream with its codec, sample rate, channel count and duration.
Select a stream and choose **Play**; nothing starts on its own.
The transport has play and pause, stop, previous and next stream, a timeline that seeks on click and drag, elapsed and total time, and volume and mute.
The selected stream's channel count and duration come from the Opus packet headers, not from the descriptor's declared value, whose unit is not established.
Decoding runs on a worker thread that owns the payload and the output device, and it pushes interleaved samples into a bounded queue; closing the window stops the worker, joins it and releases the device.
The output rate is the one the device reports. When a stream's rate differs from it, the worker resamples, and the header shows the device next to the stream's rate.
Playback uses only the packets the container holds: no sample is synthesised and no stream bank is decoded ahead of the queue.
**Export WAV…** decodes the selected stream from its first packet and writes it at the stream's own rate as signed 16-bit PCM, whatever the device is doing; the chosen destination appears only once the last frame has been written.

Video playback is described below under **Video player**, and a build without a
decoder keeps the structural view: the view says so, and no frame is decoded.
**Open in Binary Inspector** shows the same payload as bytes, and **Save As…** writes it out.
The payload is read on a background thread, bounded to 1 GiB; a larger entry keeps the Binary Inspector path and the view says so. Closing the window cancels the read.

## Video player

A BK2 entry opens in a video window when the build carries a decoder.
The window shows the picture at its own aspect ratio and keeps the transport in
one row: play and pause, restart, a timeline that seeks on click and drag,
elapsed and total time, and one button per audio track.
The status line names the picture size, frame count, frame rate, track count,
the entry size, the audio device, and any late frames or decode errors.

Decoding, audio output and pacing run on one worker that owns the session and
the device; the window only sends commands and renders the newest frame.
A seek restarts the decoder at the closest frame that decodes on its own and
discards the frames needed to rebuild the reference state.
The presentation clock follows the audio device while it consumes samples and
the monotonic clock otherwise; video that cannot keep up is counted as late and
never back-pressures audio.
Playback needs no temporary file and no export step; the payload is read once,
bounded to 400 MiB, and closing the window stops the worker, joins it and
releases the device.

Frames are converted from limited range BT.601 to full range RGBA because the
payloads store that matrix, and an alpha-carrying payload keeps its alpha plane.
**Save As…** and **Open in Binary Inspector** are available from the explorer
for the same entry.

## Search

**Tools > Search…** opens the search window, which runs the same engine as `lforge archive search`, so a query returns the same rows for the same scope in both.
The scope is the current archive or the whole installation, and queries match a name, a hash prefix or a type label.
Nested archives are searched with the same spool limits as the browser.
Root archives are independent, so the engine reads several at once: `--workers` sets how many for `lforge archive search`, and `0` picks a bounded default from the core count.
A parallel run lists its rows root by root, in the same order and with the same counts as a single-threaded one.
The status line counts archives opened and matches while the run goes, names the archive in hand, and says when a match limit, a scan limit or a cancellation ended the run.
Rows arrive at each root boundary, so a query with few matches lists them before the run ends.
**Cancel** stops the run and keeps the rows already found.
Right-click a result to open it, reveal it in the explorer, open it in the Binary Inspector or save it.

## Local executable

Authenticated native listing needs a game executable that matches the archive, for example the game's main `.exe` from your own installation.
Choose **File > Select Game Executable…** and pick the file. **File > Clear Executable** removes the selection.
Only the path is stored, in the settings file above.
Leonida Forge opens the executable read-only, never copies or modifies it, and stores no keys, key state or IVs.
Nothing is downloaded, and no key service is used.
The recognizer checks the executable's structure and fails explicitly when it finds no compatible state, so a changed or unrelated executable simply does not authenticate.
If the file is moved, replaced or unreadable, Leonida Forge reports that and asks you to select it again.
Each time an archive is opened, the executable is checked against the file that was selected.

Inside an archive, entries are listed from the table of contents. A verified relative
name is shown as folders; every other row is listed in `Unnamed Entries` with its
stored key as the label. The archive's row index is diagnostic metadata and is not
a resource identifier.

`--texture N` reconstructs the bytes of one RDS5 element through every block its descriptor names, in the order the descriptor declares, and reports the chain: descriptor fields, virtual range, selected block count, storage classes, stored length, padding, the reconstructed length and whether the chain is complete. The report lists the components separately: descriptor, block selection, storage class, decompression and virtual reconstruction have a supported byte-level path (including the six BCPack classes), while pixel format, element ordering and mip selection are not established. `--output FILE` writes those bytes; `--overwrite` replaces an existing file. The bytes are the element's stored representation, not a decoded image: no pixel format is established, so nothing is interpreted as texels. The unit-size fits in the research are candidate extent relationships, not byte scales, and the application uses none of them.

A RAGE resource is stored as one zlib stream per page, system pages first.
Leonida Forge reads the page counts from the resource's page map and takes the pages from the streams that follow.
A resource file holds its system pages, then its graphics pages.
A resource is complete when every declared page is there and the page sizes fit the pattern seen in GTA VI data.
It is partial when pages are missing, and unverified when its page map fails validation.
These rules come from observed data, not from game code.

```sh
# A processed table of contents needs the executable that authenticates it.
lforge archive --exe "D:/GTA VI/game_scarlett_master.exe" info "D:/GTA VI/common.rpf"
lforge archive --exe "D:/GTA VI/game_scarlett_master.exe" ls "D:/GTA VI/common.rpf" --limit 20 --json
lforge archive --exe "D:/GTA VI/game_scarlett_master.exe" search "D:/GTA VI" --name timecycle --json

# An unencrypted table needs no executable.
lforge archive ls "path/to/plain.rpf" --limit 20
```

`--exe` belongs to the whole `archive` group, so it is written once and every
operation inherits it. The executable is opened read-only, never modified and
never executed; it is loaded once per invocation and shared with every nested
archive. An unencrypted table is decoded without it. A processed table without a
usable executable fails with an actionable error; no entry is inferred.

The access block is always visible and always structured. A JSON document
carries `access.mode` (`native`), `access.access` and `access.authenticated`,
with the authentication report when the table was processed. Entries have no
recovery provenance: every row comes from the table of contents.

Entries are named by canonical paths. `archive ls` and `archive search` print
paths such as `common.rpf!vehicles/adder.yft`, and every other command accepts them:

```sh
lforge archive info    "common.rpf!packs/a.rpf!leaf.ztd" --exe game.exe --json
lforge archive inspect "common.rpf!packs/a.rpf!leaf.ztd" --exe game.exe
lforge archive extract "common.rpf!packs/a.rpf" --exe game.exe --output out
```

The archive's row index stays a diagnostic field.
Where no verified name exists, the label is the stored key. `archive ls
--recursive`, `archive inspect --recursive` and `archive extract --recursive`
enter archives stored in the selection, reading each one's own table of
contents. All three take the same `--depth` (default 8); a recursive inspection
also takes `--limit`, default 100 entries, because it decodes rather than lists;
`--limit 0` inspects every selected entry.

A canonical path names exactly one entry. A label two entries share gets a
deterministic `~N` occurrence marker, including when the labels differ only in
case, because resolution compares case insensitively; a name that itself holds
`!` or `~` is escaped by doubling it. The root file name is escaped the same way,
so a path this build printed always splits back into the same components. An
ambiguous component is refused with the candidates rather than resolved to the
first match.

An entry whose storage this build cannot decode fails explicitly. Nothing is
substituted from the data area, and no alternate byte range is guessed.

`archive extract` writes a single entry, a folder subtree or a whole archive into
`--output`, decoded where the storage is supported. Names from archive metadata
are untrusted: a component never becomes absolute, never contains `..`, never
leaves the destination through a symbolic link, and a collision gets a
deterministic `~N` suffix. A failed decode leaves no partial file. `--raw` writes
the stored representation and is reported as such. An output inside the
directory that holds the supplied executable is refused. An archive entered by
`--recursive` becomes the directory of its entries rather than a file beside
them, because a file and a directory cannot share a canonical name; an archive
that cannot be entered is written as its own bytes and reported as a note.

Exit codes are shared by every command:

| Code | Meaning |
|---|---|
| 0 | success |
| 1 | the operation failed |
| 2 | invalid usage |
| 3 | partial completion: some entries were written and some failed |
| 4 | a requested entry could not be resolved in the selected archive |
| 5 | the content is recognised but not supported |

Diagnostics that expose implementation detail are under `debug`, and they say so:

```sh
lforge debug archive resource data.rpf 0x2010 --drawable --json --exe game.exe
lforge debug archive inspect  data.rpf --row 42 --json --exe game.exe
lforge debug archive inspect  outer.rpf --exe game.exe --enter row:12 --row 4 --json
lforge debug archive probe    data.rpf --exe game.exe --json
lforge debug archive registry --json
lforge debug archive verify   data.rpf --exe game.exe --encoding 4
lforge debug archive census   data.rpf --exe game.exe --recursive
```

The table of contents is the only source of entries. `archive info`, `archive ls`
and `archive inspect` are the archive operations; `debug` adds resource-page,
parser and authentication diagnostics on rows the table of contents declares.
`debug archive resource` reads the selected row's decoded payload and reports
its page map, page sizes and chunk offsets, with `--drawable` or `--dictionary`
for the corresponding payload analysis.

`debug archive inspect` keeps the `--enter` selector chain and the per-row
selection, because a diagnostic may need to address a row before any name or
canonical path exists. It reads archive entries, not arbitrary files: a file
given without `--row` or `--zip` is refused, so the generic binary inspection the
old CLI offered is gone. `--metadata-output` writes a decoded `PSIN`/`LSCH`,
`PSIN`/`PMAP`, `RBF0` or `0DRP` document, and `--texture N --output FILE`
reconstructs one RDS5 element's stored bytes. The public `archive inspect`
reports the same formats for an entry named by a canonical path, and owns the
documented `--raw`, `--sample`, `--blocks` and `--verify` options.

The `validated` readability state is structural: it is decided from the table of
contents and the chunk table without inflating a stream. `archive inspect
--verify` checks a row's streams, `debug archive verify` decodes and hashes every
row of one chunk encoding, and `archive extract` produces the bytes.

RPF9 stores a hash of each entry's path, not the path. A name table can add
candidate names, but a name is display data: it never changes a row's key, a
payload offset, an authentication result or an extraction destination. The
built-in name table is `builtin.lutbin.zst` beside the executable; it is
always applied when it is present and valid. A LUT file with a canonical name
(`murmur3-x64-128.lut`, `joaat.lut`, `joaat-case-sensitive.lut`) beside the
executable is merged over it. `--name-file` is repeatable and accepts a
`.names.txt` table or a Leonida
Forge LUT; without it, `<archive>.names.txt` next to the archive is used when
present. The `.names.txt` format is UTF-8, one entry per line: a candidate path,
or `hash64:HASH<TAB>NAME` and `key32:HASH<TAB>NAME` for a declared key. Candidate
paths are verified by hashing them with the type's class.

The name-hash research tools live under `debug names`:

```sh
lforge debug names index   "GAME_DIRECTORY" --exe game.exe --json
lforge debug names harvest "GAME_DIRECTORY" --exe game.exe --sources payloads,executable --output results.jsonl --json
lforge debug names export  results.jsonl --format lut --output resolved.lut --json
lforge debug names audit   --research path/to/research/names --json
```

A hash match is a candidate, not proof of the original developer filename; 32-bit
matches are weaker. The built-in name table holds the verified mappings
published in the research repository; stage a newer table or copy a LUT file
beside the executable to refresh it.

## RPF9 archive census

`debug archive census` counts what every reachable entry is, instead of listing it:

```sh
lforge debug archive census data.rpf --exe game.exe --recursive
lforge debug archive census "GAME_DIRECTORY" --exe game.exe --recursive --output census.jsonl
lforge debug archive census data.rpf --exe game.exe --recursive --entries
```

Each entry is classified from its metadata and at most 64 decoded bytes, plus a full parse of a document up to 4 MiB when the head looks like XML. The classification keeps three properties apart: the entry's numeric type, the payload's format, and what the application can do with the bytes. A type never decides a format, and an extension is applied only when the classification establishes it: the archive's own name, `rpf` for an RPF9 payload, `xml` for a validated document. Everything else is unresolved with a reason.

The document uses schema `leonida-forge.rpf9-census/1`. JSONL writes a header record, one record per combination of type, identification, storage, transform, payload state, confidence, extension and capability, then a summary; `--entries` adds one record per entry. Each combination carries the number of entries, the archives it was seen in and samples with the archive, the selector chain to the row and the first 32 bytes of the decoded head. The summary reports the archives opened, the entries classified, the per-type totals, the combinations and any archive that could not be read.

`--recursive` enters an entry only when its decoded payload is an RPF9 archive. When every chunk of that entry copies its bytes, the nested archive is read at its payload offset; otherwise its payload is decoded into temporary storage first, bounded by `--max-nested-bytes` and `--max-spool-bytes`. `--max-depth`, `--max-archives` and `--max-entries` bound the run, and a run that hits one reports `stopped` rather than claiming to be complete. Classification reads a decoded chunk per entry, so a complete census of a large installation is not cheap; `--max-entries` is the honest way to bound it.

## RPF9 chunk-encoding verification

`debug archive verify` decodes every row of one chunk encoding to its end and hashes the result:

```sh
lforge debug archive verify levels.rpf --exe game.exe --encoding 4 --recursive --output encoding-4.jsonl
lforge debug archive verify levels.rpf --exe game.exe --enter row:1029 --encoding 4 --output nested.jsonl
```

Each record names the archive chain, row, type, extension, stored and logical sizes, layout, read source, chunk count, chunk methods and the stored prefix. The verification block reports whether the chunk table parsed, whether every chunk decoded, whether the logical size matched, the SHA-256 of the complete decoded payload, the payload classification and, on failure, a category and the decoder's message. Its `integrity` field names what was checked: `zlib-adler32` for zlib-only chunks, `zlib-adler32-and-copy` when both kinds occur, `sizes-and-copy` for copy-only chunks, or `sizes` for no chunks. The command streams, so memory stays bounded and no payload is retained. It exits non-zero when any candidate fails, and the summary counts the outcomes by type, error, prefix length and method set.

`--enter row:N` verifies one archive stored inside another without extracting it to a file. `--max-depth`, `--max-archives` and `--max-entries` bound the traversal; `--max-nested-bytes` and `--max-spool-bytes` bound temporary storage. A row behind the payload transform is verified with the executable's algorithm-`0x11` key state, as extraction does.

## Catalog extraction and vehicle previews

Extracting catalog observations, building publication packages and rendering
vehicle previews belong to the `exporter` repository, which owns dataset
selection and publication. Neither is a general archive operation, and neither
is a command of this CLI.

The exporter reads archives through the same `lforge-core` access API the CLI
uses, so native table-of-contents access and canonical paths mean the same thing
in both. `lforge-exporter export` extracts the observations
and writes the package in one pass, reporting the observation counts per category
and entity type in the extraction report
(`leonida-forge.catalog-extraction-report/1`), and
`lforge-exporter vehicle bodies|previews` discovers vehicle bodies and renders
the preview images through `lforge-renderer`.

The package validator uses schema `leonida-forge.package-validation/1`. It covers
ZIP paths, entry count, sizes, compression ratio, declared SHA-256 digests,
duplicate JSON keys, manifest fields, the five catalog schemas, record identity
uniqueness and relationship endpoints. It never writes to the package and never
extracts an entry to a directory. Publishing policy is stricter than the archive
CLI: the exporter refuses a package that claims completeness from an incomplete
source.

## Development workflow

Development is feature-driven, not research-iteration-driven.

1. You define or approve a concrete feature.
2. Inspect the application and the canonical research before writing code.
3. Use established format knowledge when it exists; implement the feature directly.
4. When a research dependency blocks the feature, name the exact missing knowledge and propose a focused research request.
5. Research runs only for an approved dependency, and its result is reviewed independently before integration.
6. Resume the feature with the supported capability, and keep its description accurate.

Research findings are knowledge, not a task list. An open question is not a schedule item. The application describes what it actually does, and a capability that is structural, experimental or partial is labelled that way.

## AI Contributions

**AI-enabled, not AI-driven.**

We welcome the use of AI as a development tool, but contributors are expected to understand, review, and take responsibility for their work.

AI-generated code is not inherently a problem. Unreviewed, untested, or poorly understood code is.

- Understand the code you submit and be able to explain your changes.
- Review and test AI-assisted contributions before submitting them.
- Follow existing conventions instead of introducing unnecessary abstractions, boilerplate, or documentation.
- Keep pull requests focused, maintainable, and backed by actual effort.

Low-effort, AI-generated pull requests submitted without meaningful human review or validation will be rejected.

**AI can assist your work. It should not replace your judgment.**

## Community

Questions, help and development discussion happen in the [Leonida Forge Discord](https://discord.gg/PJgVZCuWGf).

## License

Leonida Forge is licensed under the GNU General Public License v3.0 or later (`GPL-3.0-or-later`). See [LICENSE.md](LICENSE.md).

## Disclaimer

Leonida Forge is an independent, unofficial community project and is not affiliated with or endorsed by Rockstar Games or Take-Two Interactive.

Grand Theft Auto and related trademarks belong to their respective owners.
