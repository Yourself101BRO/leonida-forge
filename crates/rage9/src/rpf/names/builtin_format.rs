//! The generated built-in name table.
//!
//! The three canonical tables are tracked as text shards under `data/`. The
//! build script joins and validates them with the same parser the runtime uses
//! for local LUTs, writes this format as one byte sequence and wraps it in the
//! distribution container (see [`super::builtin_artifact`]). The runtime reads
//! the decoded payload instead of parsing the text on first use. The shards
//! stay the source of truth: the build fails when they do not reproduce the
//! merged table exactly.
//!
//! This module is compiled into the application and into `build.rs`, so the
//! writer and the reader cannot disagree about the layout.
//!
//! # Layout
//!
//! All integers are little endian. A file is:
//!
//! ```text
//! header        64 bytes
//! sources       source_count * 48 bytes
//! records       record_count * 24 bytes
//! pool          pool_len bytes of concatenated UTF-8 names
//! ```
//!
//! The header keeps two reserved 32-bit fields. They MUST be zero.
//!
//! At the end of a build the payload hash is written. The reader always checks
//! it; structural bounds are checked as well.
//!
//! # Sources
//!
//! One source is one LUT file. Its record range is contiguous and every source
//! in a file follows the previous one, so the records tile the record array.
//! Within a source the records are, in order, the parsed filename entries, the
//! parsed string entries and the keys with no text. That is exactly the order
//! [`super::table::StringTable::merge_lut`] adds them, so walking the records
//! in order rebuilds the merged table. Keys with no text are not part of the
//! merged table but are kept so `debug names audit` can report the table the
//! application carries.
//!
//! A record the merge would not have added is marked [`OMITTED`] and kept for
//! the audit only. The canonical tables contain no such record; the mark makes
//! the artifact exact even if a future input does.
//!
//! # Records
//!
//! ```text
//! +0  key value       u64
//! +8  name offset     u32   relative to the pool, 0 for a key with no text
//! +12 name length     u16   0 for a key with no text
//! +14 key class       u8    Class::code
//! +15 uses            u8    Use::bits
//! +16 flags           u8
//! +17 context kind    u8    0 none, 1 structure, 2 enumeration
//! +18 context owner   u32   0 when the kind is 0
//! +22 reserved        2 bytes, 0
//! ```
//!
//! A version 1 record is 20 bytes: it ends after the flags and has three
//! reserved bytes, so it can carry neither a context nor a role on a key with
//! no text. Version 2 adds both. The reader accepts either version and applies
//! the stricter version 1 rules to a version 1 artifact.

use std::collections::HashMap;
use std::fmt;

use super::context::{ContextKind, NameContext};
use super::keys::{Class, Key};
use super::lut::{Lut, LutEntry, LutString, Unresolved};
use super::table::{StringTable, TableEntry};
use super::uses::Use;

pub(crate) const MAGIC: [u8; 8] = *b"LFLUTBIN";
/// The artifact version. Changing the layout requires a new version.
pub(crate) const VERSION: u16 = 2;
/// The version whose records carry neither a context nor a role on a key with
/// no text. It stays readable and keeps its stricter rules.
const VERSION_V1: u16 = 1;
/// The largest number of LUT files one artifact may hold.
pub(crate) const MAX_SOURCES: usize = 8;

pub(crate) const HEADER_LEN: usize = 64;
const SOURCE_LEN: usize = 48;
const RECORD_LEN_V1: usize = 20;
const RECORD_LEN: usize = 24;

const CONTEXT_NONE: u8 = 0;
const CONTEXT_STRUCTURE: u8 = 1;
const CONTEXT_ENUMERATION: u8 = 2;

const VERIFIED: u8 = 1 << 0;
const UNNAMED: u8 = 1 << 1;
const STRING: u8 = 1 << 2;
const OMITTED: u8 = 1 << 3;
const KNOWN_FLAGS: u8 = VERIFIED | UNNAMED | STRING | OMITTED;

/// Why an artifact could not be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FormatError(pub String);

impl fmt::Display for FormatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for FormatError {}

fn bad(message: impl Into<String>) -> FormatError {
    FormatError(message.into())
}

/// What one source of the artifact says about itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SourceInfo {
    pub file_index: usize,
    pub class: Class,
    pub stems: bool,
    /// Records in the file, named or not.
    pub entries: usize,
    /// Records whose text reproduces the key.
    pub verified: usize,
    /// Records the merge kept.
    pub added: usize,
    pub duplicates: usize,
}

/// The table and source facts the artifact holds.
pub(crate) struct Decoded {
    pub table: StringTable,
    pub sources: Vec<SourceInfo>,
}

#[derive(Debug, Clone, Copy)]
struct SourceRecord {
    file_index: usize,
    class: Class,
    stems: bool,
    entries_start: u32,
    entries_len: u32,
    strings_start: u32,
    strings_len: u32,
    unnamed_start: u32,
    unnamed_len: u32,
    duplicates: u32,
    added: u32,
    verified: u32,
}

/// One record before it is written.
struct Record<'a> {
    key: Key,
    name: Option<&'a str>,
    uses: Use,
    context: Option<NameContext>,
    verified: bool,
    string: bool,
    omitted: bool,
}

/// Checks that the merged table holds every record the sources intended to
/// add. A duplicate is deliberately not added and is not a loss; any count that
/// disagrees with the records is.
fn verify_merge(merged: usize, expected: usize) -> Result<(), String> {
    if merged != expected {
        return Err(format!(
            "the merged table holds {merged} entries, but {expected} records were kept; the built-in LUT would not reproduce the canonical sources"
        ));
    }
    Ok(())
}

/// Writes the merged view of `sources` to one artifact.
///
/// `sources` is one `(class, parsed LUT)` per file, in the order the runtime
/// reports them. The generator checks that the artifact reproduces the table
/// `StringTable::merge_lut` builds, and panics if it does not: a silent
/// difference between the canonical LUTs and what the application carries
/// would be worse than a failed build.
#[allow(dead_code)] // the writer is compiled into build.rs, not the application
pub(crate) fn encode(sources: &[(Class, &Lut)]) -> Vec<u8> {
    assert!(
        sources.len() <= MAX_SOURCES,
        "more than {MAX_SOURCES} built-in LUTs"
    );
    let mut records: Vec<Record<'_>> = Vec::new();
    let mut source_records = Vec::with_capacity(sources.len());
    let mut merged = StringTable::default();
    for (file_index, (class, lut)) in sources.iter().enumerate() {
        assert_eq!(
            *class,
            lut.namespace(),
            "a built-in LUT declares another namespace than its file"
        );
        let entries_start = u32::try_from(records.len()).expect("record count fits a u32");
        let mut verified = 0;
        let mut added = 0;
        for entry in lut.entries() {
            let kept = merged.add(TableEntry {
                name: entry.name.clone().into(),
                uses: entry.uses,
                declared: Some(entry.hash),
                context: entry.context,
            });
            verified += usize::from(entry.verified);
            added += usize::from(kept);
            records.push(Record {
                key: entry.hash,
                name: Some(&entry.name),
                uses: entry.uses,
                context: entry.context,
                verified: entry.verified,
                string: false,
                omitted: !kept,
            });
        }
        let entries_len =
            u32::try_from(records.len()).expect("record count fits a u32") - entries_start;
        let strings_start = u32::try_from(records.len()).expect("record count fits a u32");
        for string in lut.strings() {
            let kept = merged.add(TableEntry {
                name: string.text.clone().into(),
                uses: string.uses,
                declared: Some(string.hash),
                context: string.context,
            });
            verified += usize::from(string.verified);
            added += usize::from(kept);
            records.push(Record {
                key: string.hash,
                name: Some(&string.text),
                uses: string.uses,
                context: string.context,
                verified: string.verified,
                string: true,
                omitted: !kept,
            });
        }
        let strings_len =
            u32::try_from(records.len()).expect("record count fits a u32") - strings_start;
        let unnamed_start = u32::try_from(records.len()).expect("record count fits a u32");
        for record in lut.unresolved() {
            records.push(Record {
                key: record.hash,
                name: None,
                uses: record.uses,
                context: record.context,
                verified: false,
                string: false,
                omitted: false,
            });
        }
        let unnamed_len =
            u32::try_from(records.len()).expect("record count fits a u32") - unnamed_start;
        source_records.push(SourceRecord {
            file_index,
            class: *class,
            stems: lut.is_stems(),
            entries_start,
            entries_len,
            strings_start,
            strings_len,
            unnamed_start,
            unnamed_len,
            duplicates: u32::try_from(lut.duplicates()).expect("duplicate count fits a u32"),
            added: u32::try_from(added).expect("entry count fits a u32"),
            verified: u32::try_from(verified).expect("entry count fits a u32"),
        });
    }

    let expected = records
        .iter()
        .filter(|record| record.name.is_some() && !record.omitted)
        .count();
    verify_merge(merged.entries().len(), expected).unwrap_or_else(|err| panic!("{err}"));

    // Assign one offset per distinct text, in first-use order, so the artifact
    // is deterministic and repeated names are stored once.
    let mut pool: Vec<u8> = Vec::new();
    let mut offsets: HashMap<&str, u32> = HashMap::new();
    let mut positions: Vec<u32> = Vec::with_capacity(records.len());
    for record in &records {
        let offset = match record.name {
            Some(name) => match offsets.get(name) {
                Some(offset) => *offset,
                None => {
                    let offset = u32::try_from(pool.len()).expect("the pool fits a u32");
                    pool.extend_from_slice(name.as_bytes());
                    offsets.insert(name, offset);
                    offset
                }
            },
            None => 0,
        };
        positions.push(offset);
    }

    let source_bytes = sources.len() * SOURCE_LEN;
    let record_bytes = records.len() * RECORD_LEN;
    let sources_offset = HEADER_LEN;
    let records_offset = sources_offset + source_bytes;
    let pool_offset = records_offset + record_bytes;
    let file_len = pool_offset + pool.len();

    let mut bytes = vec![0u8; file_len];
    bytes[0..8].copy_from_slice(&MAGIC);
    put_u16(&mut bytes, 8, VERSION);
    put_u16(&mut bytes, 10, 0);
    put_u16(
        &mut bytes,
        12,
        u16::try_from(sources.len()).expect("source count fits a u16"),
    );
    put_u16(&mut bytes, 14, 0);
    put_u32(
        &mut bytes,
        16,
        u32::try_from(records.len()).expect("record count fits a u32"),
    );
    put_u32(&mut bytes, 20, 0);
    put_u32(
        &mut bytes,
        24,
        u32::try_from(pool.len()).expect("the pool fits a u32"),
    );
    put_u32(
        &mut bytes,
        28,
        u32::try_from(sources_offset).expect("the file fits a u32"),
    );
    put_u32(
        &mut bytes,
        32,
        u32::try_from(records_offset).expect("the file fits a u32"),
    );
    put_u32(
        &mut bytes,
        36,
        u32::try_from(pool_offset).expect("the file fits a u32"),
    );
    put_u32(
        &mut bytes,
        40,
        u32::try_from(pool_offset).expect("the file fits a u32"),
    );
    put_u32(
        &mut bytes,
        44,
        u32::try_from(file_len).expect("the file fits a u32"),
    );

    for (index, source) in source_records.iter().enumerate() {
        let at = sources_offset + index * SOURCE_LEN;
        bytes[at] = u8::try_from(source.file_index).expect("a source index fits a byte");
        bytes[at + 1] = source.class.code();
        bytes[at + 2] = u8::from(source.stems);
        put_u32(&mut bytes, at + 4, source.entries_start);
        put_u32(&mut bytes, at + 8, source.entries_len);
        put_u32(&mut bytes, at + 12, source.strings_start);
        put_u32(&mut bytes, at + 16, source.strings_len);
        put_u32(&mut bytes, at + 20, source.unnamed_start);
        put_u32(&mut bytes, at + 24, source.unnamed_len);
        put_u32(&mut bytes, at + 36, source.duplicates);
        put_u32(&mut bytes, at + 40, source.added);
        put_u32(&mut bytes, at + 44, source.verified);
    }

    for (index, record) in records.iter().enumerate() {
        let at = records_offset + index * RECORD_LEN;
        put_u64(&mut bytes, at, record.key.value());
        let (offset, length) = match record.name {
            Some(name) => (
                positions[index],
                u16::try_from(name.len()).expect("a name fits a u16"),
            ),
            None => (0, 0),
        };
        put_u32(&mut bytes, at + 8, offset);
        put_u16(&mut bytes, at + 12, length);
        bytes[at + 14] = record.key.class().code();
        bytes[at + 15] = record.uses.bits();
        let mut flags = 0;
        if record.verified {
            flags |= VERIFIED;
        }
        if record.name.is_none() {
            flags |= UNNAMED;
        }
        if record.string {
            flags |= STRING;
        }
        if record.omitted {
            flags |= OMITTED;
        }
        bytes[at + 16] = flags;
        let (kind, owner) = match record.context {
            None => (CONTEXT_NONE, 0),
            Some(context) => (
                match context.kind() {
                    ContextKind::Structure => CONTEXT_STRUCTURE,
                    ContextKind::Enumeration => CONTEXT_ENUMERATION,
                },
                context.owner(),
            ),
        };
        bytes[at + 17] = kind;
        put_u32(&mut bytes, at + 18, owner);
    }

    bytes[pool_offset..].copy_from_slice(&pool);

    let hash = hash_bytes(&bytes[HEADER_LEN..]);
    put_u64(&mut bytes, 48, hash);
    bytes
}

/// Checks the whole artifact without keeping anything from it: the header, the
/// sections, every record and the name pool. A caller that has to own the
/// bytes for a borrowed decode validates them first, so a damaged artifact is
/// refused before anything is allocated for it.
pub(crate) fn validate(data: &[u8]) -> Result<(), FormatError> {
    View::parse(data)?.pool().map(|_| ())
}

/// Reads the merged table out of `data`.
pub(crate) fn decode_table(data: &'static [u8]) -> Result<Decoded, FormatError> {
    let view = View::parse(data)?;
    let pool = view.pool()?;
    let mut entries = Vec::with_capacity(view.table_len());
    for number in 0..view.record_count {
        let record = view.record(number)?;
        if record.flags & (UNNAMED | OMITTED) != 0 {
            continue;
        }
        let name = view.name(&record, pool)?;
        entries.push(TableEntry {
            name: std::borrow::Cow::Borrowed(name),
            uses: record.uses,
            declared: Some(record.key),
            context: record.context,
        });
    }
    debug_assert_eq!(
        entries.len(),
        view.table_len(),
        "the artifact table length is derived from its sources"
    );
    let sources = view
        .sources
        .iter()
        .map(|source| SourceInfo {
            file_index: source.file_index,
            class: source.class,
            stems: source.stems,
            entries: (source.entries_len + source.strings_len + source.unnamed_len) as usize,
            verified: source.verified as usize,
            added: source.added as usize,
            duplicates: source.duplicates as usize,
        })
        .collect();
    Ok(Decoded {
        table: StringTable::from_records(entries),
        sources,
    })
}

/// Rebuilds one parsed LUT, for the `debug names audit` command.
pub(crate) fn decode_source(data: &[u8], file_index: usize) -> Result<Lut, FormatError> {
    let view = View::parse(data)?;
    let pool = view.pool()?;
    let source = view
        .sources
        .iter()
        .find(|source| source.file_index == file_index)
        .ok_or_else(|| bad(format!("the artifact holds no source {file_index}")))?;
    let mut entries = Vec::with_capacity(source.entries_len as usize);
    for number in source.entries_start..source.entries_start + source.entries_len {
        let record = view.record(number)?;
        entries.push(LutEntry {
            hash: record.key,
            name: view.name(&record, pool)?.to_string(),
            uses: record.uses,
            context: record.context,
            verified: record.flags & VERIFIED != 0,
        });
    }
    let mut strings = Vec::with_capacity(source.strings_len as usize);
    for number in source.strings_start..source.strings_start + source.strings_len {
        let record = view.record(number)?;
        strings.push(LutString {
            hash: record.key,
            text: view.name(&record, pool)?.to_string(),
            uses: record.uses,
            context: record.context,
            verified: record.flags & VERIFIED != 0,
        });
    }
    let mut unresolved = Vec::with_capacity(source.unnamed_len as usize);
    for number in source.unnamed_start..source.unnamed_start + source.unnamed_len {
        let record = view.record(number)?;
        unresolved.push(Unresolved {
            hash: record.key,
            uses: record.uses,
            context: record.context,
        });
    }
    Ok(Lut::from_parts(
        source.class,
        entries,
        strings,
        unresolved,
        source.stems,
        source.duplicates as usize,
    ))
}

/// One record as the reader sees it.
struct RecordView {
    key: Key,
    offset: u32,
    length: u16,
    uses: Use,
    context: Option<NameContext>,
    flags: u8,
}

struct View<'a> {
    data: &'a [u8],
    sources: Vec<SourceRecord>,
    record_count: u32,
    record_len: usize,
    records_offset: usize,
    pool_offset: usize,
    pool_len: usize,
}

impl<'a> View<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, FormatError> {
        if data.len() < HEADER_LEN {
            return Err(bad("the artifact is shorter than its header"));
        }
        if data[0..8] != MAGIC {
            return Err(bad("the artifact magic is not LFLUTBIN"));
        }
        let version = get_u16(data, 8);
        let record_len = match version {
            VERSION => RECORD_LEN,
            VERSION_V1 => RECORD_LEN_V1,
            other => {
                return Err(bad(format!(
                    "artifact version {other} is not {VERSION_V1} or {VERSION}"
                )));
            }
        };
        if get_u16(data, 10) != 0 || get_u16(data, 14) != 0 {
            return Err(bad("the header flags or reserved word are not zero"));
        }
        let source_count = get_u16(data, 12) as usize;
        if source_count > MAX_SOURCES {
            return Err(bad(format!(
                "the artifact declares {source_count} sources, more than {MAX_SOURCES}"
            )));
        }
        let record_count = get_u32(data, 16);
        let reserved_evidence = get_u32(data, 20);
        let pool_len = get_u32(data, 24) as usize;
        let sources_offset = get_u32(data, 28) as usize;
        let records_offset = get_u32(data, 32) as usize;
        let reserved_offset = get_u32(data, 36) as usize;
        let pool_offset = get_u32(data, 40) as usize;
        let file_len = get_u32(data, 44) as usize;
        if reserved_evidence != 0 {
            return Err(bad("the reserved evidence count is not zero"));
        }
        if file_len != data.len() {
            return Err(bad(format!(
                "the artifact states {file_len} bytes but is {} bytes",
                data.len()
            )));
        }
        if payload_hash(data) != Some(hash_bytes(&data[HEADER_LEN..])) {
            return Err(bad("the payload digest does not match the header"));
        }
        let expected_sources = HEADER_LEN;
        let expected_records = expected_sources
            .checked_add(source_count * SOURCE_LEN)
            .ok_or_else(|| bad("the source section overflows"))?;
        let expected_pool = expected_records
            .checked_add(record_count as usize * record_len)
            .ok_or_else(|| bad("the record section overflows"))?;
        if sources_offset != expected_sources
            || records_offset != expected_records
            || reserved_offset != expected_pool
            || pool_offset != expected_pool
            || pool_offset
                .checked_add(pool_len)
                .is_none_or(|end| end != file_len)
        {
            return Err(bad("the artifact sections are not contiguous"));
        }

        let mut sources = Vec::with_capacity(source_count);
        let mut expected = 0u32;
        for index in 0..source_count {
            let at = sources_offset + index * SOURCE_LEN;
            let file_index = data[at] as usize;
            let class = Class::from_code(data[at + 1])
                .ok_or_else(|| bad(format!("source {index} has an unknown namespace")))?;
            let stems = match data[at + 2] {
                0 => false,
                1 => true,
                other => {
                    return Err(bad(format!(
                        "source {index} has an unknown stems flag {other}"
                    )));
                }
            };
            let source = SourceRecord {
                file_index,
                class,
                stems,
                entries_start: get_u32(data, at + 4),
                entries_len: get_u32(data, at + 8),
                strings_start: get_u32(data, at + 12),
                strings_len: get_u32(data, at + 16),
                unnamed_start: get_u32(data, at + 20),
                unnamed_len: get_u32(data, at + 24),
                duplicates: get_u32(data, at + 36),
                added: get_u32(data, at + 40),
                verified: get_u32(data, at + 44),
            };
            if get_u32(data, at + 28) != 0 || get_u32(data, at + 32) != 0 {
                return Err(bad(format!("source {index} has a reserved evidence range")));
            }
            if file_index >= MAX_SOURCES {
                return Err(bad(format!("source {index} names file {file_index}")));
            }
            if source.entries_start != expected
                || source.strings_start != source.entries_start + source.entries_len
                || source.unnamed_start != source.strings_start + source.strings_len
            {
                return Err(bad(format!("source {index} records are not contiguous")));
            }
            expected = source.unnamed_start + source.unnamed_len;
            if expected > record_count {
                return Err(bad(format!("source {index} runs past the records")));
            }
            if source.added > source.entries_len + source.strings_len {
                return Err(bad(format!(
                    "source {index} claims more entries than it holds"
                )));
            }
            sources.push(source);
        }
        if expected != record_count {
            return Err(bad("the source records do not cover the record array"));
        }

        let view = Self {
            data,
            sources,
            record_count,
            record_len,
            records_offset,
            pool_offset,
            pool_len,
        };
        view.validate_records()?;
        Ok(view)
    }

    fn validate_records(&self) -> Result<(), FormatError> {
        for number in 0..self.record_count {
            let record = self.record(number)?;
            if record.flags & !KNOWN_FLAGS != 0 {
                return Err(bad(format!("record {number} has unknown flags")));
            }
            if record.flags & (UNNAMED | OMITTED) == (UNNAMED | OMITTED) {
                return Err(bad(format!("record {number} is unnamed and omitted")));
            }
            if record.flags & UNNAMED != 0 {
                if record.length != 0 || record.offset != 0 {
                    return Err(bad(format!(
                        "unnamed record {number} carries a name or a use"
                    )));
                }
                if self.record_len == RECORD_LEN_V1 && !record.uses.is_unknown() {
                    return Err(bad(format!(
                        "unnamed record {number} carries a name or a use"
                    )));
                }
                continue;
            }
            if record.length == 0 {
                return Err(bad(format!("named record {number} has no text")));
            }
            let start = record.offset as usize;
            let end = start
                .checked_add(record.length as usize)
                .ok_or_else(|| bad(format!("record {number} name range overflows")))?;
            if end > self.pool_len {
                return Err(bad(format!("record {number} name is outside the pool")));
            }
        }
        Ok(())
    }

    fn record(&self, number: u32) -> Result<RecordView, FormatError> {
        if number >= self.record_count {
            return Err(bad(format!("record {number} is past the record array")));
        }
        let at = self.records_offset + number as usize * self.record_len;
        let key = read_key(&self.data[at..at + 8], self.data[at + 14], "record key")?;
        let uses = Use::from_bits(self.data[at + 15])
            .ok_or_else(|| bad(format!("record {number} has unknown uses")))?;
        let context = if self.record_len == RECORD_LEN_V1 {
            None
        } else {
            let kind = match self.data[at + 17] {
                CONTEXT_NONE => None,
                CONTEXT_STRUCTURE => Some(ContextKind::Structure),
                CONTEXT_ENUMERATION => Some(ContextKind::Enumeration),
                other => {
                    return Err(bad(format!(
                        "record {number} has an unknown context kind {other}"
                    )));
                }
            };
            let owner = get_u32(self.data, at + 18);
            match kind {
                None if owner != 0 => {
                    return Err(bad(format!(
                        "record {number} has an owner without a context kind"
                    )));
                }
                None => None,
                Some(ContextKind::Structure) => Some(NameContext::structure(owner)),
                Some(ContextKind::Enumeration) => Some(NameContext::enumeration(owner)),
            }
        };
        Ok(RecordView {
            key,
            offset: get_u32(self.data, at + 8),
            length: get_u16(self.data, at + 12),
            uses,
            context,
            flags: self.data[at + 16],
        })
    }

    fn pool(&self) -> Result<&'a str, FormatError> {
        let bytes = &self.data[self.pool_offset..self.pool_offset + self.pool_len];
        std::str::from_utf8(bytes).map_err(|_| bad("the name pool is not UTF-8"))
    }

    fn name<'p>(&self, record: &RecordView, pool: &'p str) -> Result<&'p str, FormatError> {
        let start = record.offset as usize;
        let end = start + record.length as usize;
        pool.get(start..end)
            .ok_or_else(|| bad("a record name does not fall on a character boundary"))
    }

    /// The number of records the merged table holds.
    fn table_len(&self) -> usize {
        self.sources
            .iter()
            .map(|source| source.added as usize)
            .sum()
    }
}

fn read_key(bytes: &[u8], class: u8, what: &str) -> Result<Key, FormatError> {
    let class =
        Class::from_code(class).ok_or_else(|| bad(format!("{what} has an unknown class")))?;
    let mut value = [0u8; 8];
    value.copy_from_slice(bytes);
    Ok(class.key(u64::from_le_bytes(value)))
}

/// FNV-1a over the payload. Used to pin the generated artifact in tests and to
/// catch a truncated or edited build output in debug builds.
pub(crate) fn hash_bytes(bytes: &[u8]) -> u64 {
    let mut hash = 0xCBF2_9CE4_8422_2325u64;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01B3);
    }
    hash
}

/// The payload hash stored in `data`, when the header is large enough.
pub(crate) fn payload_hash(data: &[u8]) -> Option<u64> {
    (data.len() >= HEADER_LEN).then(|| get_u64(data, 48))
}

fn get_u16(data: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([data[at], data[at + 1]])
}

fn get_u32(data: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]])
}

fn get_u64(data: &[u8], at: usize) -> u64 {
    let mut value = [0u8; 8];
    value.copy_from_slice(&data[at..at + 8]);
    u64::from_le_bytes(value)
}

#[allow(dead_code)] // writer only
fn put_u16(data: &mut [u8], at: usize, value: u16) {
    data[at..at + 2].copy_from_slice(&value.to_le_bytes());
}

#[allow(dead_code)] // writer only
fn put_u32(data: &mut [u8], at: usize, value: u32) {
    data[at..at + 4].copy_from_slice(&value.to_le_bytes());
}

#[allow(dead_code)] // writer only
fn put_u64(data: &mut [u8], at: usize, value: u64) {
    data[at..at + 8].copy_from_slice(&value.to_le_bytes());
}

#[cfg(test)]
#[path = "builtin_format/tests.rs"]
mod tests;
