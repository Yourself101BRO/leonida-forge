//! Resolving stored name hashes to candidate names from a local table.
//!
//! A hash is one way: several names can have it and most stored hashes have
//! no name. A candidate is therefore a suggestion with a declared key or a
//! candidate path, and whether it reproduces the hash; it never replaces the
//! stored key.
//!
//! A candidate path is tested the way the engine addresses a row: normalized,
//! split into stem and extension, hashed with the type's class and compared
//! with the row's key and type ID. It is verified by construction.
//!
//! A declared mapping names a stored key directly. It is verified only when
//! the normalized name, or its stem before the last `.`, hashes to the
//! declared key with the declared class. Otherwise it stays an unconfirmed
//! suggestion.

use std::collections::HashMap;

use super::context::NameContext;
use super::table::{IndexedTable, StringTable, TableEntry, normalized};
use super::uses::Use;
use super::verify::verifies;
use super::{Candidate, Class, Key, MountPrefix, Types, Unresolved};
use crate::rpf::metadata::Entry;

/// What a row's stored keys and type say about the hash namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    Hash64,
    Key32,
    /// A document identifier. No archive row stores one, so this describes a
    /// name's namespace and never a row's.
    Metadata32,
    /// Candidates from both classes address the row.
    Mixed,
    /// The type's class is unknown and the row stores both keys or none.
    Unknown,
}

impl Namespace {
    pub fn text(self) -> Option<&'static str> {
        match self {
            Namespace::Hash64 => Some("hash64"),
            Namespace::Key32 => Some("key32"),
            Namespace::Metadata32 => Some("metadata32"),
            Namespace::Mixed => Some("mixed"),
            Namespace::Unknown => None,
        }
    }
}

impl From<Class> for Namespace {
    fn from(class: Class) -> Self {
        match class {
            Class::Hash64 => Namespace::Hash64,
            Class::Key32 => Namespace::Key32,
            Class::Metadata32 => Namespace::Metadata32,
        }
    }
}

/// One name that addresses a row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    pub text: String,
    /// Whether the table entry declared the key instead of supplying a path
    /// that is hashed. Resolution uses this only to prefer a matching path
    /// over a matching declared mapping with the same text.
    pub declared: bool,
    pub algorithm: Class,
    /// The native owner the record names, when it has one.
    pub context: Option<NameContext>,
    /// Whether hashing the normalized name reproduces the stored key.
    pub verified: bool,
}

/// One row and the native owner context its caller knows.
#[derive(Debug, Clone, Copy)]
pub struct ContextualEntry<'a> {
    pub entry: &'a Entry,
    pub context: Option<NameContext>,
}

/// The resolution of one row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Unresolved,
    /// One normalized name, possibly written in several spellings.
    Resolved(Vec<Name>),
    /// Different normalized names share the row's key.
    Ambiguous(Vec<Name>),
}

impl Resolution {
    pub fn names(&self) -> &[Name] {
        match self {
            Resolution::Unresolved => &[],
            Resolution::Resolved(names) | Resolution::Ambiguous(names) => names,
        }
    }

    pub fn is_resolved(&self) -> bool {
        matches!(self, Resolution::Resolved(_))
    }

    pub fn is_ambiguous(&self) -> bool {
        matches!(self, Resolution::Ambiguous(_))
    }

    pub fn is_unresolved(&self) -> bool {
        matches!(self, Resolution::Unresolved)
    }
}

/// A row with its resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowNames {
    pub row: u32,
    /// The type the row declares, which is what an extension comes from.
    pub type_id: Option<u8>,
    pub namespace: Namespace,
    pub resolution: Resolution,
}

impl RowNames {
    /// `text` with the extension this row's type establishes, if any.
    ///
    /// The extension is a fact about the type, not about the text: the engine
    /// hashed the name without it, so the same text names the same resource
    /// whatever it is shown as.
    pub fn named(&self, text: &str) -> String {
        match self.type_id {
            Some(type_id) => super::suffix::with_typed_extension(text, type_id),
            None => text.to_string(),
        }
    }

    /// The name to show for `name`, with the extension its type establishes.
    ///
    /// Only a name the row's key establishes is completed. A candidate that
    /// does not produce the key is untested text, and dressing it as a file
    /// name would claim more than is known.
    pub fn shown(&self, name: &Name) -> String {
        if name.verified {
            self.named(&name.text)
        } else {
            name.text.clone()
        }
    }

    /// The name to show for this row, with the extension its type establishes.
    ///
    /// A registered type settles the extension by itself. The engine's id for
    /// "no extension declared" has no answer, so such a name is shown without
    /// one rather than guessed at.
    pub fn display(&self) -> Option<String> {
        self.resolution.names().first().map(|name| self.shown(name))
    }
}

/// What became of one table entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CandidateOutcome {
    /// The key and type matched these rows, in row order.
    Matched(Vec<u32>),
    /// The key is well defined but no row has it.
    NoRow,
    /// The entry does not address a row at all.
    Unresolved(Unresolved),
}

/// Which table a diagnostic candidate came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateSource {
    /// The archive's local table. Every entry is examined and reported.
    Local,
    /// The immutable built-in table. Only entries that can address a row are
    /// examined and reported.
    Builtin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateResult {
    pub source: CandidateSource,
    /// Index into the entries of the table `source` names.
    pub index: usize,
    pub name: String,
    pub verified: bool,
    pub outcome: CandidateOutcome,
}

/// Every row, and the outcome of every table entry the lookup considered.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ResolutionSet {
    pub rows: Vec<RowNames>,
    /// One result per entry whose use the lookup accepted, in lookup order:
    /// the entries that include the context first, then the entries that state
    /// no use. An entry that serves another context is not a candidate for this
    /// one and has no result.
    pub candidates: Vec<CandidateResult>,
    /// Rows whose name fields did not parse. They are never matched.
    pub unusable_rows: usize,
}

impl ResolutionSet {
    pub fn row(&self, row: u32) -> Option<&RowNames> {
        self.rows.iter().find(|names| names.row == row)
    }
}

/// Resolves table entries against entries that were already read.
pub struct Resolver<'a> {
    /// A table whose every entry is examined, including entries that address
    /// no row. A local table is owned by the archive, so its report is kept
    /// whole.
    local: Option<&'a StringTable>,
    /// The immutable built-in table, queried through its index so its
    /// million-entry table is never scanned or copied.
    builtin: Option<&'a IndexedTable>,
    types: &'a Types,
    prefix: MountPrefix,
}

/// The stored keys of one valid row.
struct RowKey {
    row: u32,
    type_id: Option<u8>,
    hash: Option<u64>,
    key: Option<u32>,
    context: Option<NameContext>,
}

/// One entry the lookup examines, and where it lives.
struct CandidateEntry<'a> {
    source: CandidateSource,
    position: usize,
    entry: &'a TableEntry,
    /// The entry's uses combined with those of a built-in entry for the same
    /// name and key, which the merged table would have folded into it.
    uses: Use,
    context: Option<NameContext>,
}

impl<'a> Resolver<'a> {
    /// Examines every entry of `table`.
    pub fn new(table: &'a StringTable, types: &'a Types, prefix: MountPrefix) -> Self {
        Self {
            local: Some(table),
            builtin: None,
            types,
            prefix,
        }
    }

    /// Examines only the built-in entries that can address a row.
    pub fn indexed(builtin: &'a IndexedTable, types: &'a Types, prefix: MountPrefix) -> Self {
        Self {
            local: None,
            builtin: Some(builtin),
            types,
            prefix,
        }
    }

    /// Examines every local entry and the built-in entries that can address a
    /// row.
    ///
    /// Local entries keep local precedence and their full report. The built-in
    /// table is queried through its index, so no merged copy of it is built.
    pub fn layered(
        local: &'a StringTable,
        builtin: &'a IndexedTable,
        types: &'a Types,
        prefix: MountPrefix,
    ) -> Self {
        Self {
            local: Some(local),
            builtin: Some(builtin),
            types,
            prefix,
        }
    }

    pub fn resolve(&self, entries: &[Entry]) -> ResolutionSet {
        let contextual: Vec<ContextualEntry<'_>> = entries
            .iter()
            .map(|entry| ContextualEntry {
                entry,
                context: None,
            })
            .collect();
        self.resolve_contextual(&contextual)
    }

    /// Resolves rows with the native owner context their caller established.
    /// A `None` context is a context-free lookup: it never selects a scoped
    /// record.
    pub fn resolve_contextual(&self, entries: &[ContextualEntry<'_>]) -> ResolutionSet {
        let mut rows: Vec<RowNames> = Vec::with_capacity(entries.len());
        let mut keys: Vec<RowKey> = Vec::with_capacity(entries.len());
        let mut index: HashMap<(Class, u64), Vec<usize>> = HashMap::new();
        let mut position_by_row: HashMap<u32, usize> = HashMap::new();
        let mut unusable_rows = 0;
        for input in entries {
            let entry = input.entry;
            let mut unusable = false;
            let hash = match &entry.name_hash {
                Ok(value) => *value,
                Err(_) => {
                    unusable = true;
                    None
                }
            };
            let key = match &entry.name_key {
                Ok(value) => *value,
                Err(_) => {
                    unusable = true;
                    None
                }
            };
            if unusable {
                unusable_rows += 1;
            }
            let position = rows.len();
            position_by_row.insert(entry.row, position);
            if let Some(hash) = hash {
                index
                    .entry((Class::Hash64, hash))
                    .or_default()
                    .push(position);
            }
            if let Some(key) = key {
                index
                    .entry((Class::Key32, u64::from(key)))
                    .or_default()
                    .push(position);
            }
            keys.push(RowKey {
                row: entry.row,
                type_id: entry.type_id(),
                hash,
                key,
                context: input.context,
            });
            rows.push(RowNames {
                row: entry.row,
                type_id: entry.type_id(),
                namespace: Namespace::Unknown,
                resolution: Resolution::Unresolved,
            });
        }

        let mut exact_concrete: Vec<Vec<Name>> = vec![Vec::new(); entries.len()];
        let mut global_concrete: Vec<Vec<Name>> = vec![Vec::new(); entries.len()];
        let mut exact_unknown: Vec<Vec<Name>> = vec![Vec::new(); entries.len()];
        let mut global_unknown: Vec<Vec<Name>> = vec![Vec::new(); entries.len()];
        let candidates = self.candidate_entries(&keys);
        let mut candidate_results = Vec::with_capacity(candidates.len());
        for candidate in &candidates {
            let entry = candidate.entry;
            let (outcome, name, verified) = match entry.declared {
                None => self.path_candidate(entry.name.as_bytes(), &keys, &index),
                Some(key) => self.user_mapping(&entry.name, key, &keys, &index),
            };
            let name = name.map(|mut name| {
                name.context = candidate.context;
                name
            });
            let concrete = candidate.uses.includes(Use::FILENAME);
            let unknown = candidate.uses.is_unknown();
            if !concrete && !unknown {
                continue;
            }
            if let CandidateOutcome::Matched(rows) = &outcome
                && let Some(name) = name
                && (concrete || unknown)
            {
                for row in rows {
                    let Some(&position) = position_by_row.get(row) else {
                        continue;
                    };
                    let exact = keys[position].context.is_some()
                        && keys[position].context == candidate.context;
                    let global = candidate.context.is_none();
                    let slot = match (concrete, unknown, exact, global) {
                        (true, _, true, _) => Some(&mut exact_concrete[position]),
                        (true, _, _, true) => Some(&mut global_concrete[position]),
                        (false, true, true, _) => Some(&mut exact_unknown[position]),
                        (false, true, _, true) => Some(&mut global_unknown[position]),
                        _ => None,
                    };
                    if let Some(slot) = slot {
                        add_name(slot, name.clone());
                    }
                }
            }
            candidate_results.push(CandidateResult {
                source: candidate.source,
                index: candidate.position,
                name: entry.name.as_ref().to_string(),
                verified,
                outcome,
            });
        }

        for position in 0..entries.len() {
            // Exact supported context first, then a globally unambiguous
            // mapping, then the unknown role fallback. A conflict in the
            // requested context stops the fallback: it is not overridden by a
            // global record or by an unclassified one.
            let names = if !exact_concrete[position].is_empty() {
                std::mem::take(&mut exact_concrete[position])
            } else if !global_concrete[position].is_empty() {
                std::mem::take(&mut global_concrete[position])
            } else if !exact_unknown[position].is_empty() {
                std::mem::take(&mut exact_unknown[position])
            } else {
                std::mem::take(&mut global_unknown[position])
            };
            rows[position].namespace = namespace(&keys[position], &names, self.types);
            rows[position].resolution = classify(names);
        }
        ResolutionSet {
            rows,
            candidates: candidate_results,
            unusable_rows,
        }
    }

    /// The entries worth examining: every entry of a local table, every
    /// built-in candidate path and every built-in entry whose declared key
    /// addresses a row.
    ///
    /// The order matches one merged table of both: the
    /// local entries first, then the built-in entries in table order. A
    /// built-in entry that repeats a local name and key is skipped, because
    /// merging folded its uses into the local entry.
    fn candidate_entries(&self, keys: &[RowKey]) -> Vec<CandidateEntry<'a>> {
        let mut candidates: Vec<CandidateEntry<'a>> = Vec::new();
        if let Some(local) = self.local {
            for (position, entry) in local.entries().iter().enumerate() {
                let uses = match self.builtin_duplicate(entry) {
                    Some(duplicate) => entry.uses.union(duplicate.uses),
                    None => entry.uses,
                };
                candidates.push(CandidateEntry {
                    source: CandidateSource::Local,
                    position,
                    entry,
                    uses,
                    context: entry.context,
                });
            }
        }
        let Some(builtin) = self.builtin else {
            return candidates;
        };
        let table = builtin.table().entries();
        let mut positions: Vec<u32> = builtin.paths().to_vec();
        for row in keys {
            if let Some(hash) = row.hash {
                positions.extend_from_slice(builtin.matching(Key::Hash64(hash)));
            }
            if let Some(key) = row.key {
                positions.extend_from_slice(builtin.matching(Key::Key32(key)));
            }
        }
        positions.sort_unstable();
        positions.dedup();
        let local = self.local;
        for position in positions {
            let entry = &table[position as usize];
            // A local entry with this name, key and context already carries
            // both uses. A scoped local entry does not stand in for the same
            // name in the global table.
            if local.is_some_and(|local| {
                local
                    .position_in_context(&entry.name, entry.declared, entry.context)
                    .is_some()
            }) {
                continue;
            }
            candidates.push(CandidateEntry {
                source: CandidateSource::Builtin,
                position: position as usize,
                entry,
                uses: entry.uses,
                context: entry.context,
            });
        }
        candidates
    }

    /// The built-in entry a merge would have folded into `entry`, when one
    /// exists. The index bounds the search: only the entries that declare the
    /// same key, or the candidate paths, are compared.
    fn builtin_duplicate(&self, entry: &TableEntry) -> Option<&'a TableEntry> {
        let builtin = self.builtin?;
        let table = builtin.table().entries();
        let positions = match entry.declared {
            Some(key) => builtin.matching(key),
            None => builtin.paths(),
        };
        positions
            .iter()
            .map(|&number| &table[number as usize])
            .find(|candidate| candidate.name == entry.name && candidate.context == entry.context)
    }

    fn path_candidate(
        &self,
        name: &[u8],
        keys: &[RowKey],
        index: &HashMap<(Class, u64), Vec<usize>>,
    ) -> (CandidateOutcome, Option<Name>, bool) {
        let address = match self.types.resolve(&self.prefix, &Candidate::Path(name)) {
            Ok(address) => address,
            Err(err) => return (CandidateOutcome::Unresolved(err), None, false),
        };
        let (class, value) = match address.key {
            Key::Hash64(hash) => (Class::Hash64, hash),
            Key::Key32(key) => (Class::Key32, u64::from(key)),
            Key::Metadata32(key) => (Class::Metadata32, u64::from(key)),
        };
        let rows: Vec<u32> = index
            .get(&(class, value))
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            .filter(|&&position| keys[position].type_id == Some(address.type_id))
            .map(|&position| keys[position].row)
            .collect();
        let name = (!rows.is_empty()).then(|| Name {
            text: String::from_utf8_lossy(name).into_owned(),
            declared: false,
            algorithm: class,
            context: None,
            verified: true,
        });
        (outcome(rows), name, true)
    }

    fn user_mapping(
        &self,
        name: &str,
        declared: Key,
        keys: &[RowKey],
        index: &HashMap<(Class, u64), Vec<usize>>,
    ) -> (CandidateOutcome, Option<Name>, bool) {
        let (class, value) = match declared {
            Key::Hash64(hash) => (Class::Hash64, hash),
            Key::Key32(key) => (Class::Key32, u64::from(key)),
            Key::Metadata32(key) => (Class::Metadata32, u64::from(key)),
        };
        let rows: Vec<u32> = index
            .get(&(class, value))
            .map(Vec::as_slice)
            .unwrap_or_default()
            .iter()
            // A type whose class is known only matches its own class, so the
            // 32-bit and 64-bit namespaces stay apart.
            .filter(|&&position| match keys[position].type_id {
                Some(type_id) => match self.types.class(type_id) {
                    Some(row_class) => row_class == class,
                    None => true,
                },
                None => true,
            })
            .map(|&position| keys[position].row)
            .collect();
        // A reported mapping states its key, so verification is needed even
        // when no row has that key. The indexed resolver only reaches entries
        // that share a row key, so this stays bounded.
        let verified = verifies(name, declared);
        let name = (!rows.is_empty()).then(|| Name {
            text: name.to_string(),
            declared: true,
            algorithm: class,
            context: None,
            verified,
        });
        (outcome(rows), name, verified)
    }
}

fn outcome(rows: Vec<u32>) -> CandidateOutcome {
    if rows.is_empty() {
        CandidateOutcome::NoRow
    } else {
        CandidateOutcome::Matched(rows)
    }
}

/// Keeps one entry per spelling, preferring a verified candidate path over a
/// verified mapping over an unconfirmed mapping.
fn add_name(names: &mut Vec<Name>, name: Name) {
    match names.iter_mut().find(|known| known.text == name.text) {
        Some(known) if strength(&name) > strength(known) => *known = name,
        Some(_) => {}
        None => names.push(name),
    }
}

fn strength(name: &Name) -> u8 {
    match (name.declared, name.verified) {
        (false, _) => 3,
        (true, true) => 2,
        (true, false) => 1,
    }
}

fn classify(names: Vec<Name>) -> Resolution {
    if names.is_empty() {
        return Resolution::Unresolved;
    }
    let mut folded = names.iter().map(|name| normalized(&name.text));
    let first = folded.next().unwrap_or_default();
    if folded.all(|other| other == first) {
        Resolution::Resolved(names)
    } else {
        Resolution::Ambiguous(names)
    }
}

fn namespace(row: &RowKey, names: &[Name], types: &Types) -> Namespace {
    let mut hash64 = false;
    let mut key32 = false;
    for name in names {
        match name.algorithm {
            Class::Hash64 => hash64 = true,
            Class::Key32 => key32 = true,
            Class::Metadata32 => {}
        }
    }
    match (hash64, key32) {
        (true, true) => return Namespace::Mixed,
        (true, false) => return Namespace::Hash64,
        (false, true) => return Namespace::Key32,
        (false, false) => {}
    }
    if let Some(class) = row.type_id.and_then(|type_id| types.class(type_id)) {
        return class.into();
    }
    match (row.hash.is_some(), row.key.is_some()) {
        (true, false) => Namespace::Hash64,
        (false, true) => Namespace::Key32,
        _ => Namespace::Unknown,
    }
}

#[cfg(test)]
#[path = "resolve/context_tests.rs"]
mod context_tests;
#[cfg(test)]
#[path = "resolve/roleless_tests.rs"]
mod roleless_tests;
#[cfg(test)]
mod tests;
