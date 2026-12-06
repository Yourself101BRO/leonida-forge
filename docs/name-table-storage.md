# Built-in name table storage

The resolver carries three LUT files: `murmur3-x64-128.lut` (hash64),
`joaat.lut` (key32) and `joaat-case-sensitive.lut` (metadata32). Their text is
the source of truth. The application does not parse that text at startup. A
build script parses it once, writes a versioned binary artifact to `OUT_DIR`,
and the runtime reads the artifact.

## Loading

A command that never resolves a name never builds the index. `Builtin::shared()` is a `OnceLock`; `info` does not
call it. `apps/cli/tests/names.rs` pins both behaviors with the
`LF_TRACE_BUILTIN_LUT` trace line, which is compiled into debug builds only.

## Format

All integers are little endian. The artifact is:

```text
header        64 bytes
sources       source_count * 48 bytes
records       record_count * 20 bytes
pool          pool_len bytes of concatenated UTF-8 names
```

Header fields: magic `LFLUTBIN`, format version, source count, record count,
pool length, the section offsets, total file length and an FNV-1a payload hash.
Two 32-bit fields are reserved and MUST be zero; the reserved section offset
MUST equal the pool offset. Version 1 is the only version.
A layout change MUST bump the version.

A source is one LUT file. Its record range is contiguous and sources follow one
another, so the records tile the array. Within a source the records are the
parsed filename entries, the parsed string entries and the keys with no text.
That is the order `StringTable::merge_lut` adds them, so walking the records
rebuilds the merged table.

A record is:

```text
+0  key value       u64
+8  name offset     u32   relative to the pool, 0 for a key with no text
+12 name length     u16
+14 key class       u8    Class::code
+15 uses            u8    Use::bits
+16 flags           u8    verified, unnamed, string, omitted
+17 reserved        3 bytes, 0
```

A key with no text is kept for `debug names audit`; it is not part of the
merged table. A record the merge would not have kept is marked `omitted` and is
also audit-only. The embedded files contain no such record.

The reader validates every bound before reading: magic, version, section
contiguity, source ranges, record ranges, name ranges, UTF-8, class codes, use
bits, reserved fields and the declared file length. It never reinterprets an
untrusted pointer. The payload hash is checked in debug builds and by tests.

## Text input

The build generator and every runtime text reader consume records through a
buffered `BufRead` stream. There is no input byte ceiling, line ceiling or
entry-count ceiling in `StringTable`, `Catalog` or `Lut`. A record may cross a
buffer boundary, a final record need not have a newline, and a read error is
reported as an error rather than EOF. The local table still counts malformed or
non-UTF-8 records as skipped; the LUT and schema catalog return their
format-specific errors.

The parser keeps only the entries, keys and texts the table retains. It does not
keep a second complete copy of the source. `StringTable::parse`,
`Catalog::parse` and `Lut::parse` remain convenience forms for in-memory input
and delegate to the same readers. `NameIndex` keeps its `u32` text offsets and
lengths; a component that cannot be represented is rejected explicitly rather
than wrapped.

## Native contexts

Version 7 LUT records may carry a fourth field, `structure:0x12345678` or
`enumeration:0x87654321`. The value is eight uppercase hexadecimal digits
(lowercase is accepted and written back uppercase). An absent fourth field is
the global scope; an unresolved key has no context.

A context is the metadata identifier hash of the owning structure or
enumeration, not a row, path or discovery position. The parser refuses a prefix
it does not know, a short or long value, or a context on a record with no text.
The table keys `(hash, context)` and a lookup with `None` never selects a
scoped record. `NameIndex`, `Catalog` and the archive resolver keep the same
separation; a known context is tried before the global record. The generated
binary artifact remains version 1 and carries no context, because the
production tables are global; a v7 text table loaded locally keeps its contexts.

## Generation and invalidation

`crates/rage9/build.rs` compiles the real parser modules (`keys.rs`, `uses.rs`,
`table.rs`, `verify.rs`, `lut.rs`, `builtin_format.rs` and `schema/hash.rs`) and
reads `crates/rage9/data/*.lut`. It writes `$OUT_DIR/builtin.lutbin`.

- The script emits `cargo:rerun-if-changed` for every source it includes and for
  every LUT file. Changing either regenerates the artifact.
- The encoding is deterministic: fixed file order, first-use string pool
  offsets, no hash-map iteration in the output.
- The generator builds the merged table with `StringTable::add` while it writes
  the records. If the artifact would not reproduce that table, the build fails.
  The permanent test `the_generated_table_matches_the_canonical_luts` repeats the
  comparison and also proves that re-encoding the canonical LUTs reproduces the
  compiled bytes.
- The artifact lives in build output only. It MUST NOT be committed.

A clean build pays the text parse once. An incremental build with unchanged LUTs
and generator sources does not rerun the script, so it pays nothing.

## Ownership and initialization

- `IndexedTable` owns one immutable `StringTable` and its declared-key
  index. The artifact decoder builds the table and `IndexedTable::new` builds
  the index, so an index cannot be paired with a different table.
- `TableEntry::name` is a `Cow<'static, str>`. Embedded names borrow the
  artifact's read-only pool; locally parsed names own their text.
- A table built from the artifact does not keep the position index. Its records
  are already unique and resolution asks a local table for positions, not the
  built-in one. `StringTable::add` and `StringTable::enable_positions` build the
  index if a caller adds a beside-executable LUT.
- `Builtin::load(None)` decodes the artifact. `Builtin::load(dir)` decodes it
  and then merges the LUT files of the same names in `dir`.
  The override path pays for the position index; the normal path does not.
- `Builtin::bundled(file)` rebuilds one parsed `Lut` for `debug names audit`.
  The runtime never rebuilds a whole LUT.

## Packaging

The artifact is part of the executable. Windows and Linux packages remain
self-contained; there is no sidecar, absolute machine path, network dependency
or cache across processes. The byte order is fixed, so the same LUTs and
generator produce the same artifact on every target.

## Tests

- `crates/rage9/src/rpf/names/builtin_format/tests.rs` mutates valid artifacts
  and checks that each structural fault is refused.
- `crates/rage9/src/rpf/names/builtin/tests.rs` compares the decoded table,
  index, source statistics and rebuilt LUT text with the canonical files.
- `crates/core/tests/resolver_real_archive.rs` is opt-in. It is ignored by
  default:

```text
$env:LF_TEST_ARCHIVE = '<game>\common.rpf'
$env:LF_TEST_EXECUTABLE = '<game>\game_scarlett_master.exe'
cargo test -p lforge-core --release --test resolver_real_archive -- --ignored
```

An explicit run without those variables panics with the missing name. An
ordinary run reports the test as ignored.

## Metadata catalog

`NameTables::catalog()` reads one shared index over the loaded table and
materializes a candidate only when a hash is asked for. The index build and its
retained memory are documented in
[`metadata-names.md`](metadata-names.md#catalog-storage).
