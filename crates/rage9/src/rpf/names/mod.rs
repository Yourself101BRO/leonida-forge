//! RPF9 entry names. An archive stores hashes of entry paths, not the paths.
//! [`match_candidates`] finds the rows that candidate paths from outside the
//! archive address, following the engine's resolver. [`Resolver`] applies a
//! local [`StringTable`] to rows and reports unresolved, resolved and
//! ambiguous results with their table source. [`Builtin`] holds the LUT files the
//! application carries.
//!
//! The engine's extension and type class tables are executable data and are
//! not included. Only `rpf`, type 0 and its 64-bit class are built in; the
//! caller supplies anything else through [`Types`].
//!
//! Hashes and resolver rules follow the research documentation for
//! executable build e95020b2.

use std::collections::HashMap;
use std::io::{self, BufRead};

use super::metadata::{Entry, Error, Metadata};

pub mod builtin;
pub(crate) mod builtin_artifact;
pub mod builtin_format;
pub mod context;
pub mod extract;
pub mod harvest;
pub mod index;
mod keys;
pub(crate) mod lines;
pub mod lut;
pub mod reference;
pub mod resolve;
pub mod suffix;
pub mod table;
pub mod uses;
mod verify;

#[cfg(test)]
mod streaming_tests;

pub use builtin::Builtin;
pub use context::{ContextKind, NameContext};
pub use extract::{
    Extracted, HashCandidate, Kind as ExtractKind, Limits as ExtractLimits, Origin, Scanner,
    detect, extract, hash_literal,
};
pub use harvest::{
    Limits, Variant, VariantKind, candidate_variants, extract_identifiers, extract_strings,
    extract_strings_with_status, hash_variant, path_like,
};
pub use index::{HashIndex, Occurrence};
pub use keys::{Class, Key, fold, hash64, joaat};
pub use lut::{Lut, LutEntry, LutError, LutString, is_lut};
pub use resolve::{
    CandidateOutcome, CandidateResult, CandidateSource, ContextualEntry, Name, Namespace,
    Resolution, ResolutionSet, Resolver, RowNames,
};
pub use table::{IndexedTable, StringTable, TableEntry};
pub use uses::Use;

/// The three text formats accepted as an external name file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameFileKind {
    /// A versioned LUT with hash and text records.
    Lut,
    /// A metadata schema name file.
    Catalog,
    /// A local `.names.txt` table.
    Table,
}

/// Detects the name-file format from its first declaration.
///
/// Blank and comment lines before the declaration are skipped. The caller
/// passes a reader opened for detection and opens the file again for parsing,
/// so detection never consumes the stream a parser needs.
pub fn name_file_kind<R: BufRead>(reader: R) -> io::Result<NameFileKind> {
    let mut lines = lines::LineReader::new(reader);
    let mut buffer = Vec::new();
    while lines.read_line(&mut buffer)?.is_some() {
        let line = buffer.as_slice();
        let text = String::from_utf8_lossy(line);
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if crate::schema::catalog::is_catalog(line) {
            return Ok(NameFileKind::Catalog);
        }
        if is_lut(line) {
            return Ok(NameFileKind::Lut);
        }
        if trimmed.starts_with('#') {
            continue;
        }
        return Ok(NameFileKind::Table);
    }
    Ok(NameFileKind::Table)
}

/// The type ID of nested archives, extension `rpf`.
pub const RPF_TYPE: u8 = 0;
/// The type the resolver uses when the extension maps to no type, or the
/// path has no extension.
pub const NO_TYPE: u8 = 0xFF;
/// The observed types whose key class the executable's per-type tables
/// establish as the 32-bit class. The class decides which stored column the
/// engine reads; it does not establish an extension or a readable name.
pub const KEY32_TYPES: [u8; 2] = [11, 14];
/// The limit of a prefix derived from an archive path.
pub const MAX_PREFIX_LEN: usize = 255;
/// The limit of an explicit mount prefix.
pub const MAX_MOUNT_PREFIX_LEN: usize = 253;

/// The components of a relative path that cannot escape an archive. Names
/// are untrusted: absolute paths, `.` and `..`, empty components, drive
/// letters and characters Windows does not allow in a name are refused.
pub fn relative_path(name: &str) -> Option<Vec<&str>> {
    if name.is_empty() || name.starts_with(['/', '\\']) {
        return None;
    }
    let parts: Vec<&str> = name.split(['/', '\\']).collect();
    parts
        .iter()
        .all(|part| safe_component(part))
        .then_some(parts)
}

/// One component of a relative path: non-empty, not `.` or `..`, and free of
/// characters Windows does not allow in a file name.
pub fn safe_component(part: &str) -> bool {
    !part.is_empty()
        && part != "."
        && part != ".."
        && !part.contains([':', '<', '>', '"', '|', '?', '*'])
}

/// The part of a request path the engine compares as a whole, by its folded
/// hash, before it resolves the rest.
///
/// An archive starts with the prefix [`MountPrefix::from_archive_path`]
/// derives. Mounting it replaces that with the mount prefix
/// ([`MountPrefix::mounted`]). Which prefix applies is engine runtime state
/// that the archive does not record, so the caller chooses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MountPrefix {
    pub len: usize,
    pub hash: u64,
}

impl MountPrefix {
    /// Matches every path. Candidates are then relative to the archive.
    pub const EMPTY: Self = Self { len: 0, hash: 0 };

    /// The default prefix the engine derives from an archive's resolved path: up to
    /// and including the last `/` or `\`, or for a `memory:` path up to and
    /// including the next `:`, at most 255 bytes. The archive's file name is
    /// not part of it. `None` for a `memory:` path without a further `:`, whose
    /// handling is not established, and for a path with a NUL byte.
    pub fn from_archive_path(path: &[u8]) -> Option<Self> {
        if path.contains(&0) {
            return None;
        }
        let end = match path.strip_prefix(b"memory:") {
            Some(rest) => b"memory:".len() + rest.iter().position(|&b| b == b':')? + 1,
            None => path
                .iter()
                .rposition(|&b| b == b'/' || b == b'\\')
                .map_or(0, |separator| separator + 1),
        };
        let prefix = &path[..end.min(MAX_PREFIX_LEN)];
        Some(Self {
            len: prefix.len(),
            hash: hash64(prefix),
        })
    }

    /// An explicit mount prefix, which replaces the default when the engine
    /// mounts the archive. `None` unless the prefix is non-empty, ends in `/`
    /// or `\`, has at most 253 bytes and no NUL byte, as the engine's mount
    /// requires.
    pub fn mounted(prefix: &[u8]) -> Option<Self> {
        let valid = matches!(prefix.last(), Some(b'/' | b'\\'))
            && prefix.len() <= MAX_MOUNT_PREFIX_LEN
            && !prefix.contains(&0);
        valid.then(|| Self {
            len: prefix.len(),
            hash: hash64(prefix),
        })
    }

    fn strip<'p>(&self, path: &'p [u8]) -> Option<&'p [u8]> {
        let (head, rest) = path.split_at_checked(self.len)?;
        (hash64(head) == self.hash).then_some(rest)
    }
}

/// Extension to type ID and type ID to class mappings.
#[derive(Debug, Clone)]
pub struct Types {
    extensions: Vec<(Vec<u8>, u8)>,
    classes: [Option<Class>; 256],
    no_type_fallback: bool,
}

impl Default for Types {
    /// `rpf` to type 0, of the 64-bit class, and the observed types whose
    /// class is established as the 32-bit class. Other types keep no class.
    /// An extension with no entry is refused; see
    /// [`Types::set_no_type_fallback`].
    fn default() -> Self {
        let mut classes = [None; 256];
        classes[usize::from(RPF_TYPE)] = Some(Class::Hash64);
        for type_id in KEY32_TYPES {
            classes[usize::from(type_id)] = Some(Class::Key32);
        }
        Self {
            extensions: vec![(b"rpf".to_vec(), RPF_TYPE)],
            classes,
            no_type_fallback: false,
        }
    }
}

impl Types {
    /// Maps `extension`, compared case-sensitively like the engine, to
    /// `type_id`. [`NO_TYPE`] records that the engine maps the extension to no
    /// type.
    pub fn insert_extension(&mut self, extension: &[u8], type_id: u8) {
        match self.extensions.iter_mut().find(|(e, _)| e == extension) {
            Some((_, existing)) => *existing = type_id,
            None => self.extensions.push((extension.to_vec(), type_id)),
        }
    }

    /// Type [`NO_TYPE`] always uses the 32-bit class, as in the resolver.
    pub fn insert_class(&mut self, type_id: u8, class: Class) {
        self.classes[usize::from(type_id)] = Some(class);
    }

    /// Resolves an extension with no entry to [`NO_TYPE`] instead of
    /// refusing it, which is the engine's answer when its own comparison
    /// finds no match (RPF9-F55, RPF9-F144).
    ///
    /// The caller MUST have supplied every extension the engine's fixed
    /// comparison knows. A registered extension that is missing from this
    /// table would otherwise be hashed as untyped. Whether a resource-format
    /// handler claims an extension outside that fixed table is not
    /// established (RPF9-F59), so a fallback match is an inference from the
    /// no-match answer, not an observation of the handler path.
    pub fn set_no_type_fallback(&mut self, enabled: bool) {
        self.no_type_fallback = enabled;
    }

    pub fn no_type_fallback(&self) -> bool {
        self.no_type_fallback
    }

    /// Whether `extension` has a declared mapping.
    pub fn has_extension(&self, extension: &[u8]) -> bool {
        self.extension_type(extension).is_some()
    }

    pub fn extension_type(&self, extension: &[u8]) -> Option<u8> {
        self.extensions
            .iter()
            .find(|(e, _)| e == extension)
            .map(|&(_, type_id)| type_id)
    }

    /// The confirmed extension of `type_id`, without the dot. Only mappings
    /// established by evidence are returned.
    pub fn extension(&self, type_id: u8) -> Option<&[u8]> {
        self.extensions
            .iter()
            .find(|(_, id)| *id == type_id)
            .map(|(extension, _)| extension.as_slice())
    }

    pub fn class(&self, type_id: u8) -> Option<Class> {
        if type_id == NO_TYPE {
            return Some(Class::Key32);
        }
        self.classes[usize::from(type_id)]
    }

    /// The row key and type a candidate addresses.
    pub fn resolve(
        &self,
        prefix: &MountPrefix,
        candidate: &Candidate,
    ) -> Result<Address, Unresolved> {
        match *candidate {
            Candidate::Path(path) => {
                if path.contains(&0) {
                    return Err(Unresolved::Nul);
                }
                let rest = prefix.strip(path).ok_or(Unresolved::OutsidePrefix)?;
                let Some(dot) = rest.iter().rposition(|&b| b == b'.') else {
                    return self.address(rest, NO_TYPE);
                };
                let extension = &rest[dot + 1..];
                match self.extension_type(extension) {
                    Some(NO_TYPE) => self.address(rest, NO_TYPE),
                    Some(type_id) => self.address(&rest[..dot], type_id),
                    None if self.no_type_fallback => self.address(rest, NO_TYPE),
                    None => Err(Unresolved::UnknownExtension(extension.to_vec())),
                }
            }
            Candidate::Stem { stem, type_id } => {
                if stem.contains(&0) {
                    return Err(Unresolved::Nul);
                }
                self.address(stem, type_id)
            }
        }
    }

    fn address(&self, stem: &[u8], type_id: u8) -> Result<Address, Unresolved> {
        let key = match self.class(type_id) {
            Some(Class::Hash64) => Key::Hash64(hash64(stem)),
            Some(Class::Key32) => Key::Key32(joaat(stem)),
            Some(Class::Metadata32) | None => return Err(Unresolved::UnknownClass(type_id)),
        };
        Ok(Address {
            key,
            type_id,
            stem: stem.to_vec(),
        })
    }
}

/// A name to test against the rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Candidate<'a> {
    /// A request path, including the mount prefix if there is one. The engine
    /// splits the rest at its last `.` into stem and extension.
    Path(&'a [u8]),
    /// A stem relative to the mount prefix, without extension.
    Stem { stem: &'a [u8], type_id: u8 },
}

/// What a candidate resolves to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Address {
    pub key: Key,
    pub type_id: u8,
    /// The hashed bytes. For [`NO_TYPE`] that is the whole rest, extension
    /// included.
    pub stem: Vec<u8>,
}

/// Why a candidate addresses no row key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unresolved {
    /// The engine reads paths as C strings.
    Nul,
    OutsidePrefix,
    /// The extension's type is not known. It is not assumed to be
    /// [`NO_TYPE`], because the engine may map it to a type.
    UnknownExtension(Vec<u8>),
    /// The class of the type is not known.
    UnknownClass(u8),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateMatch {
    pub address: Address,
    /// Every row with the candidate's key and type, in row order. Empty if
    /// none has. The engine's linear scan returns the first.
    pub rows: Vec<u32>,
}

/// A row with the candidates that address it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub index: u32,
    pub type_id: u8,
    pub name_hash: Option<u64>,
    pub name_key: Option<u32>,
    /// Indices into the candidate list, in candidate order. Duplicates are
    /// kept.
    pub candidates: Vec<usize>,
    /// Whether candidates with different folded stems address this row, so
    /// that the hashes cannot tell which name is right.
    pub ambiguous: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Matches {
    /// Every row, in row order, matched or not.
    pub rows: Vec<Row>,
    /// One result per candidate, in candidate order.
    pub candidates: Vec<Result<CandidateMatch, Unresolved>>,
}

impl Matches {
    /// The match result of the entry in row `row`.
    pub fn row(&self, row: u32) -> Option<&Row> {
        self.rows.iter().find(|r| r.index == row)
    }
}

/// Matches candidates against the rows of decoded metadata. `prefix` is the
/// effective prefix of the archive. Rows are searched exhaustively, without
/// the engine's sorted lookup.
pub fn match_candidates(
    metadata: &Metadata,
    prefix: &MountPrefix,
    types: &Types,
    candidates: &[Candidate],
) -> Result<Matches, Error> {
    let entries: Vec<Entry> = metadata.entries().collect();
    match_entries(&entries, prefix, types, candidates)
}

/// [`match_candidates`] over entries that were already read. Every entry
/// needs a location record and well-formed name fields.
pub fn match_entries(
    entries: &[Entry],
    prefix: &MountPrefix,
    types: &Types,
    candidates: &[Candidate],
) -> Result<Matches, Error> {
    let mut rows = Vec::with_capacity(entries.len());
    let mut index: HashMap<(Key, u8), Vec<usize>> = HashMap::new();
    for (position, entry) in entries.iter().enumerate() {
        let type_id = match &entry.location {
            Ok(Some(location)) => location.type_id,
            Ok(None) => {
                return Err(Error::Invalid(format!(
                    "row {} has no location record",
                    entry.row
                )));
            }
            Err(reason) => return Err(Error::Invalid(reason.clone())),
        };
        let name_hash = entry.name_hash.clone().map_err(Error::Invalid)?;
        let name_key = entry.name_key.clone().map_err(Error::Invalid)?;
        let keys = [name_hash.map(Key::Hash64), name_key.map(Key::Key32)];
        for key in keys.into_iter().flatten() {
            index.entry((key, type_id)).or_default().push(position);
        }
        rows.push(Row {
            index: entry.row,
            type_id,
            name_hash,
            name_key,
            candidates: Vec::new(),
            ambiguous: false,
        });
    }

    let mut first_stem: Vec<Option<Vec<u8>>> = vec![None; rows.len()];
    let results = candidates
        .iter()
        .enumerate()
        .map(|(number, candidate)| {
            let address = types.resolve(prefix, candidate)?;
            let matched = index
                .get(&(address.key, address.type_id))
                .map(Vec::as_slice)
                .unwrap_or_default();
            let folded: Vec<u8> = address.stem.iter().copied().map(fold).collect();
            for &position in matched {
                let row = &mut rows[position];
                row.candidates.push(number);
                match &first_stem[position] {
                    Some(stem) => row.ambiguous |= *stem != folded,
                    None => first_stem[position] = Some(folded.clone()),
                }
            }
            Ok(CandidateMatch {
                address,
                rows: matched
                    .iter()
                    .map(|&position| rows[position].index)
                    .collect(),
            })
        })
        .collect();
    Ok(Matches {
        rows,
        candidates: results,
    })
}

#[cfg(test)]
mod tests;
