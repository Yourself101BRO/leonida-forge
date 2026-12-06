//! Local name tables: text supplied by the user that maps stored keys to
//! names.
//!
//! The format is line based and UTF-8. A blank line and a line whose first
//! byte is `#` are ignored. Every other line is one of:
//!
//! - a candidate path, relative to the archive or including the mount prefix;
//! - `hash64:HASH<TAB>NAME` or `key32:HASH<TAB>NAME`, an explicitly declared
//!   stored key and the name claimed for it.
//!
//! A declared key is verified by hashing the normalized name where the
//! algorithm is known. A line that cannot be parsed is skipped and counted,
//! never guessed at.
//!
//! Plain candidate lines are the original `.names.txt` format and keep
//! working unchanged. A line that contains a tab is always a mapping, so a
//! path with a tab cannot be written.

use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor};
use std::path::Path;

use super::context::NameContext;
use super::lines::LineReader;
use super::lut::Lut;
use super::uses::Use;
use super::{Key, fold};

/// The identity of one table entry: its name, declared key and context.
type SeenKey = (String, Option<Key>, Option<NameContext>);

/// One parsed line.
///
/// The name is borrowed when the entry comes from the generated built-in
/// table, whose text lives in the read-only data of the executable, and owned
/// when it is read from a file. Both spellings behave the same.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TableEntry {
    pub name: Cow<'static, str>,
    /// What the name is used for. A table line that states nothing is a name.
    pub uses: Use,
    /// The key the name is claimed for. `None` for a candidate path, which is
    /// hashed instead.
    pub declared: Option<Key>,
    /// The native owner this mapping belongs to. `None` is global.
    pub context: Option<NameContext>,
}

/// A parsed table and what was not accepted.
///
/// `seen` is the position index [`StringTable::position`] and duplicate
/// detection use. A table built from the generated built-in records is already
/// unique, so the index is not retained unless a caller adds an entry.
#[derive(Debug, Clone, Default)]
pub struct StringTable {
    entries: Vec<TableEntry>,
    seen: Option<HashMap<SeenKey, usize>>,
    skipped: usize,
    duplicates: usize,
}

impl PartialEq for StringTable {
    /// The position index is derived from `entries`; two tables with the same
    /// entries are the same table whether or not either kept the index.
    fn eq(&self, other: &Self) -> bool {
        self.entries == other.entries
            && self.skipped == other.skipped
            && self.duplicates == other.duplicates
    }
}

impl Eq for StringTable {}

/// A table together with an index of the entries that declare a key.
///
/// Resolution needs the entries whose declared key can address a row, not the
/// position of every name in a table with millions of them. The index is built
/// once, when the table is handed over, and the table is not reachable mutably
/// afterwards. The index and the table therefore cannot belong to different
/// tables, and no length, pointer or content check has to defend the pairing.
///
/// The lifecycle is explicit: [`IndexedTable::new`] consumes a table and builds
/// its index; [`IndexedTable::into_table`] gives the table back and drops the
/// index. A caller that mutates a table MUST build a new indexed table before
/// resolving against it again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexedTable {
    table: StringTable,
    /// Entry positions that declare a key, sorted by that key.
    order: Vec<u32>,
    /// Entry positions of candidate paths, which declare no key.
    paths: Vec<u32>,
}

impl IndexedTable {
    /// Indexes `table` and owns it from here on.
    pub fn new(table: StringTable) -> Self {
        let mut order: Vec<u32> = Vec::new();
        let mut paths: Vec<u32> = Vec::new();
        for (number, entry) in table.entries.iter().enumerate() {
            let number = u32::try_from(number).expect("a table fits a u32 of entries");
            match entry.declared {
                Some(_) => order.push(number),
                None => paths.push(number),
            }
        }
        order.sort_unstable_by_key(|&number| Self::declared(&table, number));
        Self {
            table,
            order,
            paths,
        }
    }

    /// The indexed table.
    pub fn table(&self) -> &StringTable {
        &self.table
    }

    /// The indices of candidate paths, which have no declared key.
    pub fn paths(&self) -> &[u32] {
        &self.paths
    }

    /// The indices whose entry declares `key`, in table order.
    pub fn matching(&self, key: Key) -> &[u32] {
        let start = self
            .order
            .partition_point(|&number| Self::declared(&self.table, number) < key);
        let end = self
            .order
            .partition_point(|&number| Self::declared(&self.table, number) <= key);
        &self.order[start..end]
    }

    /// Gives the table back. The index is dropped, so a later mutation cannot
    /// leave a stale index behind.
    pub fn into_table(self) -> StringTable {
        self.table
    }

    fn declared(table: &StringTable, number: u32) -> Key {
        table.entries[number as usize]
            .declared
            .expect("the index only holds declared keys")
    }
}

impl StringTable {
    /// Reads the complete table from `path`. The file is only read, never
    /// written.
    pub fn read(path: &Path) -> io::Result<Self> {
        Self::parse_reader(BufReader::new(fs::File::open(path)?))
    }

    /// Parses a complete byte slice. A slice cannot fail to read, so this
    /// convenience form delegates to [`StringTable::parse_reader`].
    pub fn parse(bytes: &[u8]) -> Self {
        Self::parse_reader(Cursor::new(bytes)).expect("reading a byte slice cannot fail")
    }

    /// Parses records from `reader` through EOF.
    ///
    /// A line has no size ceiling. Invalid UTF-8, control-bearing names and
    /// malformed mappings are skipped and counted, matching the local table's
    /// existing format. I/O errors are returned, never treated as EOF.
    pub fn parse_reader<R: BufRead>(reader: R) -> io::Result<Self> {
        let mut table = Self {
            seen: Some(HashMap::new()),
            ..Self::default()
        };
        let mut lines = LineReader::new(reader);
        let mut buffer = Vec::new();
        while lines.read_line(&mut buffer)?.is_some() {
            let line = buffer.as_slice();
            if line.is_empty() || line[0] == b'#' {
                continue;
            }
            let Ok(text) = std::str::from_utf8(line) else {
                table.skipped += 1;
                continue;
            };
            let Some(entry) = parse_entry(text) else {
                table.skipped += 1;
                continue;
            };
            table.add(entry);
        }
        Ok(table)
    }

    /// Builds a table that is already unique, without the position index.
    ///
    /// The generated built-in table uses this: its records are deduplicated
    /// before they are written, so keeping a second copy of every name in a
    /// hash map would only spend memory. [`StringTable::add`] builds the index
    /// if an entry is added later.
    pub(crate) fn from_records(entries: Vec<TableEntry>) -> Self {
        Self {
            entries,
            ..Self::default()
        }
    }

    /// Builds the position index if it is not built yet.
    ///
    /// A table read from a file already has it. A table built from the
    /// generated built-in records does not have it; [`StringTable::add`]
    /// builds it before inserting. A caller that needs [`StringTable::position`]
    /// on such a table MUST call this first.
    pub fn enable_positions(&mut self) {
        if self.seen.is_some() {
            return;
        }
        let mut seen = HashMap::with_capacity(self.entries.len());
        for (index, entry) in self.entries.iter().enumerate() {
            seen.insert(
                (
                    entry.name.as_ref().to_string(),
                    entry.declared,
                    entry.context,
                ),
                index,
            );
        }
        self.seen = Some(seen);
    }

    /// Adds one entry. Returns `false` when the name is already present for the
    /// same key. A repeat states an additional use, which is merged; duplicates
    /// are counted.
    pub fn add(&mut self, entry: TableEntry) -> bool {
        self.enable_positions();
        let key = (
            entry.name.as_ref().to_string(),
            entry.declared,
            entry.context,
        );
        let seen = self.seen.as_ref().expect("positions were built above");
        if let Some(&index) = seen.get(&key) {
            self.entries[index].uses = self.entries[index].uses.union(entry.uses);
            self.duplicates += 1;
            return false;
        }
        self.seen
            .as_mut()
            .expect("positions were built above")
            .insert(key, self.entries.len());
        self.entries.push(entry);
        true
    }

    /// Merges another table in its order and returns how many entries were
    /// added. Statistics are added, not recomputed.
    pub fn merge(&mut self, other: StringTable) -> usize {
        let mut added = 0;
        for entry in other.entries {
            if self.add(entry) {
                added += 1;
            }
        }
        self.skipped += other.skipped;
        self.duplicates += other.duplicates;
        added
    }

    /// Adds every record of a LUT as a declared user mapping.
    ///
    /// A record with no text states a key and no name, so it adds nothing to a
    /// name index and is skipped.
    pub fn merge_lut(&mut self, lut: &Lut) -> usize {
        let mut added = 0;
        for entry in lut.entries() {
            if self.add(TableEntry {
                name: Cow::Owned(entry.name.clone()),
                uses: entry.uses,
                declared: Some(entry.hash),
                context: entry.context,
            }) {
                added += 1;
            }
        }
        for string in lut.strings() {
            if self.add(TableEntry {
                name: Cow::Owned(string.text.clone()),
                uses: string.uses,
                declared: Some(string.hash),
                context: string.context,
            }) {
                added += 1;
            }
        }
        added
    }

    pub fn entries(&self) -> &[TableEntry] {
        &self.entries
    }

    /// The records that declare `key` and serve `use`. A lookup for a stored
    /// string asks for [`Use::TEXT`], an identifier lookup for
    /// [`Use::IDENTIFIER`] and a file-name lookup for [`Use::FILENAME`]. A
    /// record that states no role serves only a lookup that accepts the
    /// documented fallback, which the caller decides.
    pub fn matching_use(&self, key: Key, requested: Use) -> impl Iterator<Item = &TableEntry> {
        self.entries.iter().filter(move |entry| {
            if entry.declared != Some(key) || entry.context.is_some() {
                return false;
            }
            if requested.is_unknown() {
                entry.uses.is_unknown()
            } else {
                entry.uses.includes(requested)
            }
        })
    }

    /// The records for `key`, `use` and an exact native context. This does
    /// not fall back to a global record; the resolver decides when that is
    /// safe.
    pub fn matching_use_in_context(
        &self,
        key: Key,
        requested: Use,
        context: Option<NameContext>,
    ) -> impl Iterator<Item = &TableEntry> {
        self.entries.iter().filter(move |entry| {
            if entry.declared != Some(key) || entry.context != context {
                return false;
            }
            if requested.is_unknown() {
                entry.uses.is_unknown()
            } else {
                entry.uses.includes(requested)
            }
        })
    }

    /// The position of the entry `name` declares for `declared`, when the table
    /// holds it.
    ///
    /// A name and key pair is unique in a table: [`StringTable::add`] merges a
    /// repeat into the entry already present and counts it as a duplicate.
    ///
    /// A table built from the generated built-in records does not keep the
    /// position index, because its records are already unique and nothing asks
    /// a million-entry table for a position. Such a table returns `None` here;
    /// [`StringTable::enable_positions`] builds the index when a caller needs it.
    pub fn position(&self, name: &str, declared: Option<Key>) -> Option<usize> {
        self.seen
            .as_ref()?
            .get(&(name.to_owned(), declared, None))
            .copied()
    }

    /// The position of a mapping in its native context.
    pub fn position_in_context(
        &self,
        name: &str,
        declared: Option<Key>,
        context: Option<NameContext>,
    ) -> Option<usize> {
        self.seen
            .as_ref()?
            .get(&(name.to_owned(), declared, context))
            .copied()
    }

    /// Lines that were not valid entries: malformed, not UTF-8 or controlled
    /// bytes.
    pub fn skipped(&self) -> usize {
        self.skipped
    }

    /// Valid lines dropped because the same entry appeared earlier.
    pub fn duplicates(&self) -> usize {
        self.duplicates
    }

    pub fn candidates(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.declared.is_none())
            .count()
    }

    pub fn mappings(&self) -> usize {
        self.entries.len() - self.candidates()
    }
}

fn parse_entry(line: &str) -> Option<TableEntry> {
    match line.split_once('\t') {
        Some((key, name)) => {
            // A second tab means the line is not a two-field mapping.
            if name.contains('\t') {
                return None;
            }
            Some(TableEntry {
                name: Cow::Owned(checked_name(name)?),
                // A declared line is a name the user asserts for a key.
                uses: Use::FILENAME,
                declared: Some(parse_key(key)?),
                context: None,
            })
        }
        None => Some(TableEntry {
            name: Cow::Owned(checked_name(line)?),
            uses: Use::FILENAME,
            declared: None,
            context: None,
        }),
    }
}

/// `hash64:HEX` or `key32:HEX`, with an optional `0x` prefix.
fn parse_key(text: &str) -> Option<Key> {
    let (namespace, value) = text.split_once(':')?;
    let value = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
        .unwrap_or(value);
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) || value.len() > 16 {
        return None;
    }
    let digits = u64::from_str_radix(value, 16).ok()?;
    match namespace {
        "hash64" => Some(Key::Hash64(digits)),
        "key32" if value.len() <= 8 => Some(Key::Key32(digits as u32)),
        _ => None,
    }
}

/// A name is display data: it must be UTF-8 without control characters or
/// bidi overrides, so it cannot carry terminal escapes, a NUL that the engine
/// would stop at, or text that displays as a different name.
pub(crate) fn checked_name(name: &str) -> Option<String> {
    is_checked_name(name).then(|| name.to_string())
}

/// [`checked_name`] without the copy. A payload scan tests hundreds of millions
/// of runs and keeps almost none of them, so the decision must not allocate.
pub(crate) fn is_checked_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    if bytes.is_ascii() {
        return !bytes.iter().any(|byte| byte.is_ascii_control());
    }
    !name.chars().any(|character| {
        character.is_control()
            || matches!(
                character,
                '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
            )
    })
}

/// The normalized bytes two spellings are compared by.
pub fn normalized(name: &str) -> Vec<u8> {
    name.as_bytes().iter().copied().map(fold).collect()
}

/// The normalization one namespace's hash applies to its input. The metadata
/// identifier hash reads the bytes as written, so it has no fold.
pub fn normalized_for(class: crate::rpf::names::Class, name: &str) -> Vec<u8> {
    if class == crate::rpf::names::Class::Metadata32 {
        name.as_bytes().to_vec()
    } else {
        normalized(name)
    }
}

#[cfg(test)]
#[path = "table/tests.rs"]
mod tests;
