//! Candidate identifiers for the 32-bit hashes a metadata document stores.
//!
//! A hash is one way. A lookup returns candidates; the stored hash stays the
//! identity. Four states are kept apart, because a name that reproduces a hash
//! is weaker evidence than an identity someone established:
//!
//! | State | Meaning |
//! | ----- | ------- |
//! | [`Status::Unresolved`] | no candidate reproduces the hash |
//! | [`Status::Unique`] | exactly one candidate text reproduces it |
//! | [`Status::Ambiguous`] | more than one candidate text reproduces it |
//! | [`Status::Verified`] | one candidate carries an adjudicated basis |
//!
//! A unique candidate is *not* a confirmed original identifier. Nothing in a
//! decoded `PSIN` or `0DRP` document stores the identifier text, so no source
//! can settle it by re-reading the payload. Only an entry that states its
//! basis — [`Source::Adjudicated`] — reaches [`Status::Verified`], and that
//! entry still has to reproduce the hash.
//!
//! Several candidates for one hash are kept, never resolved by picking the
//! first. Each candidate keeps the sources that offered it and its original
//! spelling, including case.
//!
//! A catalog is derived from name tables in one of two shapes. The exhaustive
//! shape ([`Catalog::from_table`]) indexes every name, component and stem as an
//! owned candidate; the debug builder and the differential tests use it. The
//! other ([`Catalog::from_derived`]) reads a shared, immutable
//! [`NameIndex`](super::index::NameIndex) over the built-in tables and keeps no
//! copy of their text; a candidate is materialized when its hash is first asked
//! for and shared after that. Both answer the same questions with the same
//! candidates in the same order.

use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Cursor};
use std::ops::Deref;
use std::path::Path;
use std::sync::{Arc, RwLock};

use crate::rpf::names::StringTable;
use crate::rpf::names::lines::LineReader;
use crate::rpf::names::table::is_checked_name;

use super::hash::identifier_hash;
use super::index::DerivedNames;
use super::inventory::{Category, Inventory};
use crate::rpf::names::Use;

/// The only supported format version of a schema name file.
pub const VERSION: u32 = 1;
/// The domain a schema name file declares.
pub const DOMAIN: &str = "metadata32";

const VERSION_MARKER: &str = "# leonida-forge-schema-names:";
const DOMAIN_MARKER: &str = "# domain:";

/// Where a candidate text came from.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Source {
    /// A name in an existing archive or resource name table.
    #[default]
    Dictionary,
    /// A string in an initialized section of the GTA VI executable.
    Executable,
    /// A name an `RBF0` document stores as one of its own field names.
    Rbf0Identifier,
    /// Text-node or attribute text of an `RBF0` document.
    Rbf0Text,
    /// A text value of a `0DRP` metadata resource.
    OdrpText,
    /// A documented RAGE structure, field, class or enum identifier from an
    /// earlier generation.
    PreviousGeneration,
    /// An identity an analyst established, with a stated basis.
    Adjudicated,
}

impl Source {
    /// Every source, in report order. This order also decides which source is
    /// credited with naming a hash first.
    pub const ALL: [Source; 7] = [
        Source::Dictionary,
        Source::Adjudicated,
        Source::Rbf0Identifier,
        Source::Executable,
        Source::OdrpText,
        Source::Rbf0Text,
        Source::PreviousGeneration,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Source::Dictionary => "dictionary",
            Source::Executable => "executable",
            Source::Rbf0Identifier => "rbf0-identifier",
            Source::Rbf0Text => "rbf0-text",
            Source::OdrpText => "0drp-text",
            Source::PreviousGeneration => "previous-generation",
            Source::Adjudicated => "adjudicated",
        }
    }

    pub fn parse(text: &str) -> Option<Source> {
        Source::ALL.into_iter().find(|source| source.name() == text)
    }

    /// Where the source sits in [`Source::ALL`]. Every order that has to be
    /// stable uses this one, never the declaration order `Ord` derives.
    pub fn rank(self) -> usize {
        Source::ALL
            .iter()
            .position(|source| *source == self)
            .unwrap_or(Source::ALL.len())
    }
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// One distinct candidate text for a hash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// The text exactly as the source spelled it.
    pub text: Cow<'static, str>,
    /// Every source that offered this text, in [`Source::ALL`] order.
    pub sources: Vec<Source>,
    /// The stated basis of an adjudicated identity, if this text has one.
    pub basis: Option<String>,
    /// The native owner this candidate belongs to. `None` is global.
    pub context: Option<crate::rpf::names::NameContext>,
}

impl Candidate {
    /// Whether this text is an independently established identity rather than
    /// a preimage that merely reproduces the hash. A basis is required: an
    /// adjudicated record with no stated reason is not an identity.
    pub fn verified(&self) -> bool {
        self.sources.contains(&Source::Adjudicated)
            && self
                .basis
                .as_deref()
                .is_some_and(|basis| !basis.trim().is_empty())
    }
}

/// How well a hash is named.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Status {
    Unresolved,
    Unique,
    Ambiguous,
    Verified,
}

impl Status {
    /// Every state, in report order.
    pub const ALL: [Status; 4] = [
        Status::Unresolved,
        Status::Unique,
        Status::Ambiguous,
        Status::Verified,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Status::Unresolved => "unresolved",
            Status::Unique => "unique",
            Status::Ambiguous => "ambiguous",
            Status::Verified => "verified",
        }
    }
}

/// The candidates one hash has, materialized once and shared.
///
/// A catalog over the built-in tables reads ranges out of an index instead of
/// holding candidate objects, so the texts for a hash are built the first time
/// it is asked for. The handle keeps them alive for as long as a caller needs
/// them and lets a second reader share the same materialization. It derefs to
/// the candidates, so it reads like the slice it replaced.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Candidates(Arc<[Candidate]>);

impl Candidates {
    fn new(candidates: Vec<Candidate>) -> Self {
        Self(candidates.into())
    }

    /// Whether both handles are the same materialization.
    pub fn same(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for Candidates {
    type Target = [Candidate];

    fn deref(&self) -> &[Candidate] {
        &self.0
    }
}

/// The candidates a catalog holds for one hash.
///
/// `Verified` reports how many other texts also reproduce the hash, so an
/// established identity never hides a competing preimage. A unique or verified
/// answer carries its one candidate by value; the shared multi-candidate case
/// carries [`Candidates`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolution {
    Unresolved,
    Unique(Candidate),
    Ambiguous(Candidates),
    Verified {
        candidate: Candidate,
        alternatives: usize,
    },
}

impl Resolution {
    pub fn status(&self) -> Status {
        match self {
            Resolution::Unresolved => Status::Unresolved,
            Resolution::Unique(_) => Status::Unique,
            Resolution::Ambiguous(_) => Status::Ambiguous,
            Resolution::Verified { .. } => Status::Verified,
        }
    }
}

#[derive(Debug)]
pub enum CatalogError {
    Io(io::Error),
    Invalid { line: usize, message: String },
}

impl fmt::Display for CatalogError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CatalogError::Io(err) => err.fmt(f),
            CatalogError::Invalid { line, message } => write!(f, "line {line}: {message}"),
        }
    }
}

impl std::error::Error for CatalogError {}

impl From<io::Error> for CatalogError {
    fn from(err: io::Error) -> Self {
        CatalogError::Io(err)
    }
}

/// Whether `bytes` start with a schema name file's declaration. The reader
/// uses this to tell a metadata name file from an archive name table, which
/// uses a different domain.
///
/// Leading blank and comment lines are skipped, because [`Catalog::parse`]
/// accepts them: a file the parser would read must not be taken for a table.
pub fn is_catalog(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    for line in String::from_utf8_lossy(bytes).lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with(VERSION_MARKER) {
            return true;
        }
        if !trimmed.starts_with('#') {
            return false;
        }
    }
    false
}

/// Candidate names for metadata identifiers.
///
/// The layers are read in order: direct candidates first, then each derived
/// index. A merge appends a layer, which is what keeps the precedence and the
/// candidate order of the table a catalog came from.
#[derive(Default)]
pub struct Catalog {
    layers: Vec<Layer>,
    /// Texts each source offered, whether or not they matched anything.
    scanned: BTreeMap<Source, u64>,
    /// Candidates materialized per hash. Only a catalog with an indexed layer
    /// fills it; every other catalog answers from its own map.
    cache: RwLock<HashMap<u32, Candidates>>,
}

enum Layer {
    /// Candidates held directly: every insert, parsed file and local table.
    Owned(BTreeMap<u32, Vec<Candidate>>),
    /// A read-only index over an immutable table.
    Derived(DerivedNames),
}

impl Layer {
    fn candidates(&self) -> usize {
        match self {
            Layer::Owned(map) => map.values().map(Vec::len).sum(),
            Layer::Derived(names) => names.index().candidates(),
        }
    }
}

impl Clone for Layer {
    fn clone(&self) -> Self {
        match self {
            Layer::Owned(map) => Layer::Owned(map.clone()),
            Layer::Derived(names) => Layer::Derived(*names),
        }
    }
}

impl PartialEq for Layer {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Layer::Owned(left), Layer::Owned(right)) => left == right,
            (Layer::Derived(left), Layer::Derived(right)) => left.same(right),
            _ => false,
        }
    }
}

impl fmt::Debug for Layer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Layer::Owned(map) => f.debug_struct("Owned").field("hashes", &map.len()).finish(),
            Layer::Derived(names) => names.fmt(f),
        }
    }
}

impl Clone for Catalog {
    fn clone(&self) -> Self {
        // The materialized candidates belong to the shape, not to the clone;
        // the clone fills its own when a hash is asked for.
        Self {
            layers: self.layers.clone(),
            scanned: self.scanned.clone(),
            cache: RwLock::new(HashMap::new()),
        }
    }
}

impl fmt::Debug for Catalog {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Catalog")
            .field("layers", &self.layers)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Catalog {
    fn eq(&self, other: &Self) -> bool {
        self.layers == other.layers && self.scanned == other.scanned
    }
}

impl Eq for Catalog {}

/// The basis an adjudicated candidate keeps. Any other source has none, and an
/// empty or control-bearing basis is refused, so `verified` cannot be reached
/// without stating why and the text form always round-trips.
fn basis_of(source: Source, basis: Option<&str>) -> Option<String> {
    if source != Source::Adjudicated {
        return None;
    }
    basis
        .map(str::trim)
        .filter(|basis| !basis.is_empty() && !basis.chars().any(char::is_control))
        .map(str::to_string)
}

/// Adds one candidate text. Every distinct text is kept: a hash that holds
/// many of them is ambiguous, not truncated. A repeated text keeps the sources
/// it was offered by.
fn add(
    candidates: &mut Vec<Candidate>,
    text: Cow<'static, str>,
    source: Source,
    basis: Option<&str>,
    context: Option<crate::rpf::names::NameContext>,
) {
    let basis = basis_of(source, basis);
    if let Some(existing) = candidates
        .iter_mut()
        .find(|entry| entry.text == text && entry.context == context)
    {
        if !existing.sources.contains(&source) {
            existing.sources.push(source);
            existing
                .sources
                .sort_unstable_by_key(|source| source.rank());
        }
        if existing.basis.is_none() {
            existing.basis = basis;
        }
        return;
    }
    candidates.push(Candidate {
        text,
        sources: vec![source],
        basis,
        context,
    });
}

/// How well a slice of candidates names its hash, without materializing
/// anything else.
fn status_of(candidates: &[Candidate]) -> Status {
    if candidates.is_empty() {
        return Status::Unresolved;
    }
    let mut verified = candidates.iter().filter(|entry| entry.verified());
    match (verified.next(), verified.next()) {
        // One established identity; any competing preimage is counted so it is
        // never lost.
        (Some(_), None) => Status::Verified,
        // Two different adjudications for one hash disagree; neither wins.
        (Some(_), Some(_)) => Status::Ambiguous,
        (None, _) if candidates.len() == 1 => Status::Unique,
        (None, _) => Status::Ambiguous,
    }
}

/// Whether a table record can name a schema item in metadata.
///
/// A record that states only `filename` or `text` is stored data, not a name.
/// An unclassified record remains eligible only when its text can be an
/// identifier, because an old table may predate roles.
pub(crate) fn table_entry_is_identifier(entry: &crate::rpf::names::table::TableEntry) -> bool {
    entry.uses.includes(Use::IDENTIFIER)
        || (entry.uses.is_unknown()
            && crate::rpf::names::harvest::looks_like_identifier(&entry.name))
}

impl Catalog {
    pub fn new() -> Self {
        Self::default()
    }

    /// An index over an archive name table: every entry whose observed role is
    /// an identifier, each path component, and each component's stem.
    ///
    /// A record that states only `filename` or `text` is stored data, not a
    /// schema name, so it must not become an identifier candidate. A record
    /// that states no role at all is kept as the documented fallback, because a
    /// table written before roles existed may still name a field.
    ///
    /// The candidates are owned. For the shared built-in tables,
    /// [`Catalog::from_derived`] derives the same catalog without copying it.
    pub fn from_table(table: &StringTable) -> Self {
        let mut catalog = Self::new();
        for entry in table.entries() {
            if !table_entry_is_identifier(entry) {
                continue;
            }
            catalog.insert_name_in_context(&entry.name, Source::Dictionary, entry.context);
            for component in entry.name.split(['/', '\\']) {
                catalog.insert_name_in_context(component, Source::Dictionary, entry.context);
            }
        }
        catalog
    }

    /// The catalog [`Catalog::from_table`] derives, read from an index over the
    /// same table instead of copied out of it.
    pub fn from_derived(names: DerivedNames) -> Self {
        Self {
            layers: vec![Layer::Derived(names)],
            ..Self::default()
        }
    }

    /// The distinct hashes with at least one candidate.
    ///
    /// No hash is excluded by a budget. A merged catalog counts the union of
    /// its layers.
    pub fn len(&self) -> usize {
        match self.layers.as_slice() {
            [] => 0,
            [Layer::Owned(map)] => map.len(),
            [Layer::Derived(names)] => names.index().len(),
            layers => {
                let mut hashes: Vec<u32> = Vec::new();
                let mut derived: Vec<&super::index::NameIndex> = Vec::new();
                for layer in layers {
                    match layer {
                        Layer::Owned(map) => hashes.extend(map.keys().copied()),
                        Layer::Derived(names) => derived.push(names.index()),
                    }
                }
                match derived.as_slice() {
                    [] => {}
                    [index] => hashes.extend(index.hashes().iter().copied()),
                    indexes => {
                        for index in indexes {
                            hashes.extend_from_slice(index.hashes());
                        }
                    }
                }
                // Sorted and deduplicated rather than inserted into an ordered
                // set, so a union of more than a million hashes costs bytes per
                // hash and not a tree node per hash.
                hashes.sort_unstable();
                hashes.dedup();
                hashes.len()
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.layers.iter().all(|layer| match layer {
            Layer::Owned(map) => map.is_empty(),
            Layer::Derived(names) => names.index().is_empty(),
        })
    }

    /// The candidate texts the layers hold.
    ///
    /// A text an overlay shares with an indexed layer is counted once, because
    /// a hash an overlay names is materialized together with the indexed texts
    /// for it. Two indexed layers are counted separately; nothing builds that
    /// shape.
    pub fn candidates(&self) -> usize {
        match self.layers.as_slice() {
            [] => 0,
            [layer] => layer.candidates(),
            layers => {
                let derived: usize = layers
                    .iter()
                    .filter_map(|layer| match layer {
                        Layer::Derived(names) => Some(names.index().candidates()),
                        Layer::Owned(_) => None,
                    })
                    .sum();
                let mut owned: BTreeSet<u32> = BTreeSet::new();
                for layer in layers {
                    if let Layer::Owned(map) = layer {
                        owned.extend(map.keys().copied());
                    }
                }
                let shared: usize = owned
                    .iter()
                    .map(|hash| {
                        layers
                            .iter()
                            .filter_map(|layer| match layer {
                                Layer::Derived(names) => Some(names.index().count(*hash)),
                                Layer::Owned(_) => None,
                            })
                            .sum::<usize>()
                    })
                    .sum();
                let merged: usize = owned.iter().map(|hash| self.lookup(*hash).len()).sum();
                derived + merged - shared
            }
        }
    }

    /// The texts one source offered, matched or not.
    pub fn scanned(&self, source: Source) -> u64 {
        self.scanned.get(&source).copied().unwrap_or(0)
    }

    /// Counts a text this source offered. Bulk scans call this for every
    /// string they read, so the report can state how large a source was.
    pub fn note_scanned(&mut self, source: Source) {
        *self.scanned.entry(source).or_default() += 1;
    }

    /// Indexes one name, with its stem as well, so
    /// `data/effects/vfxglassinfo.zmt` also offers `vfxglassinfo`.
    pub fn insert_name(&mut self, name: &str, source: Source) {
        if name.is_empty() {
            return;
        }
        self.insert(name, source);
        if let Some((stem, _)) = name.rsplit_once('.')
            && !stem.is_empty()
        {
            self.insert(stem, source);
        }
    }

    /// Indexes one name, only when the inventory holds the hash it produces.
    /// This is how a bulk source stays bounded: a text that names nothing in
    /// the corpus is not stored.
    pub fn insert_name_in(
        &mut self,
        inventory: &Inventory,
        name: &str,
        source: Source,
    ) -> Option<u32> {
        let mut matched = self.insert_in(inventory, name, source);
        if let Some((stem, _)) = name.rsplit_once('.')
            && !stem.is_empty()
            && let Some(hash) = self.insert_in(inventory, stem, source)
        {
            matched = Some(hash);
        }
        matched
    }

    /// Indexes one text under the hash it reproduces.
    pub fn insert(&mut self, text: &str, source: Source) -> Option<u32> {
        if !is_checked_name(text) {
            return None;
        }
        let hash = identifier_hash(text.as_bytes());
        self.store(hash, Cow::Owned(text.to_string()), source, None);
        Some(hash)
    }

    /// Indexes one name and its stem in a native context.
    fn insert_name_in_context(
        &mut self,
        text: &str,
        source: Source,
        context: Option<crate::rpf::names::NameContext>,
    ) {
        self.insert_text_in_context(text, source, context);
        if let Some((stem, _)) = text.rsplit_once('.')
            && !stem.is_empty()
        {
            self.insert_text_in_context(stem, source, context);
        }
    }

    fn insert_text_in_context(
        &mut self,
        text: &str,
        source: Source,
        context: Option<crate::rpf::names::NameContext>,
    ) {
        if !is_checked_name(text) {
            return;
        }
        let hash = identifier_hash(text.as_bytes());
        self.store_in_context(hash, Cow::Owned(text.to_string()), source, None, context);
    }

    /// Indexes one text, only when the inventory holds the hash it produces.
    pub fn insert_in(&mut self, inventory: &Inventory, text: &str, source: Source) -> Option<u32> {
        if !is_checked_name(text) {
            return None;
        }
        let hash = identifier_hash(text.as_bytes());
        if !inventory.contains(hash) {
            return None;
        }
        self.store(hash, Cow::Owned(text.to_string()), source, None);
        Some(hash)
    }

    /// Stores one candidate. Every insert path goes through here, so a hash
    /// keeps every distinct text it is offered.
    fn store(&mut self, hash: u32, text: Cow<'static, str>, source: Source, basis: Option<&str>) {
        self.store_in_context(hash, text, source, basis, None);
    }

    fn store_in_context(
        &mut self,
        hash: u32,
        text: Cow<'static, str>,
        source: Source,
        basis: Option<&str>,
        context: Option<crate::rpf::names::NameContext>,
    ) {
        add(
            self.direct().entry(hash).or_default(),
            text,
            source,
            basis,
            context,
        );
    }

    /// The layer an insert appends to, created when the last layer is not a
    /// direct one. An insert therefore keeps the precedence it has always had:
    /// it lands after everything the catalog already held.
    fn direct(&mut self) -> &mut BTreeMap<u32, Vec<Candidate>> {
        self.invalidate();
        if !matches!(self.layers.last(), Some(Layer::Owned(_))) {
            self.layers.push(Layer::Owned(BTreeMap::new()));
        }
        match self.layers.last_mut() {
            Some(Layer::Owned(map)) => map,
            _ => unreachable!("an owned layer was just ensured"),
        }
    }

    /// Drops the materialized candidates, which a change to the layers
    /// invalidates.
    fn invalidate(&mut self) {
        if let Ok(cache) = self.cache.get_mut() {
            cache.clear();
        }
    }

    /// States that `text` is the identifier `hash` names, for the stated
    /// reason. The text still has to reproduce the hash; a mismatch is
    /// refused, so an adjudicated entry cannot disagree with the corpus.
    pub fn insert_adjudicated(&mut self, hash: u32, text: &str, basis: &str) -> bool {
        if basis_of(Source::Adjudicated, Some(basis)).is_none()
            || identifier_hash(text.as_bytes()) != hash
        {
            return false;
        }
        if !is_checked_name(text) {
            return false;
        }
        self.store(
            hash,
            Cow::Owned(text.to_string()),
            Source::Adjudicated,
            Some(basis),
        );
        true
    }

    /// Adds every candidate `other` holds, after everything this catalog
    /// already has. Duplicate texts keep both sources.
    pub fn merge(&mut self, other: Catalog) {
        let Catalog {
            layers, scanned, ..
        } = other;
        self.layers.extend(layers);
        for (source, texts) in scanned {
            *self.scanned.entry(source).or_default() += texts;
        }
        self.invalidate();
    }

    /// Drops every candidate whose hash the inventory does not hold, so a
    /// catalog built without an inventory filter stays as small as the corpus
    /// needs.
    pub fn retain(&mut self, inventory: &Inventory) -> usize {
        let before = self.len();
        let mut kept: BTreeMap<u32, Vec<Candidate>> = BTreeMap::new();
        for hash in self.identifiers() {
            if !inventory.contains(hash) {
                continue;
            }
            let candidates = self.lookup(hash);
            if !candidates.is_empty() {
                kept.insert(hash, candidates.to_vec());
            }
        }
        self.layers = if kept.is_empty() {
            Vec::new()
        } else {
            vec![Layer::Owned(kept)]
        };
        self.invalidate();
        before - self.len()
    }

    /// The distinct hashes with at least one candidate, in hash order.
    pub fn identifiers(&self) -> std::vec::IntoIter<u32> {
        let mut hashes: Vec<u32> = Vec::new();
        match self.layers.as_slice() {
            [] => {}
            [Layer::Owned(map)] => hashes.extend(map.keys().copied()),
            [Layer::Derived(names)] => hashes.extend_from_slice(names.index().hashes()),
            layers => {
                for layer in layers {
                    match layer {
                        Layer::Owned(map) => hashes.extend(map.keys().copied()),
                        Layer::Derived(names) => {
                            hashes.extend_from_slice(names.index().hashes());
                        }
                    }
                }
                hashes.sort_unstable();
                hashes.dedup();
            }
        }
        hashes.into_iter()
    }

    /// The candidates for a hash, in insertion order.
    ///
    /// An indexed layer stores ranges into its table, so the candidates are
    /// built the first time this hash is asked for and shared after that.
    pub fn lookup(&self, hash: u32) -> Candidates {
        if let Ok(cache) = self.cache.read()
            && let Some(candidates) = cache.get(&hash)
        {
            return candidates.clone();
        }
        let built = Candidates::new(self.materialize(hash));
        if self.has_index()
            && let Ok(mut cache) = self.cache.write()
        {
            cache.insert(hash, built.clone());
        }
        built
    }

    /// Whether any layer reads an index instead of holding candidates.
    fn has_index(&self) -> bool {
        self.layers
            .iter()
            .any(|layer| matches!(layer, Layer::Derived(_)))
    }

    /// Reads every layer in order and answers with the candidates for `hash`.
    fn materialize(&self, hash: u32) -> Vec<Candidate> {
        let mut out: Vec<Candidate> = Vec::new();
        for layer in &self.layers {
            match layer {
                Layer::Owned(map) => {
                    let Some(candidates) = map.get(&hash) else {
                        continue;
                    };
                    for candidate in candidates
                        .iter()
                        .filter(|candidate| candidate.context.is_none())
                    {
                        for source in &candidate.sources {
                            add(
                                &mut out,
                                candidate.text.clone(),
                                *source,
                                candidate.basis.as_deref(),
                                None,
                            );
                        }
                    }
                }
                Layer::Derived(names) => {
                    for text in names.index().texts(names.table(), hash) {
                        add(&mut out, text, Source::Dictionary, None, None);
                    }
                }
            }
        }
        out
    }

    /// The candidates for a hash in one native context. `None` is a
    /// context-free lookup and reads only global records; it never selects a
    /// scoped record arbitrarily. A known context prefers its exact records and
    /// falls back to the global records only when the context has none.
    pub fn lookup_in_context(
        &self,
        hash: u32,
        context: Option<crate::rpf::names::NameContext>,
    ) -> Candidates {
        let Some(context) = context else {
            return self.lookup(hash);
        };
        let mut out: Vec<Candidate> = Vec::new();
        for layer in &self.layers {
            match layer {
                Layer::Owned(map) => {
                    let Some(candidates) = map.get(&hash) else {
                        continue;
                    };
                    for candidate in candidates
                        .iter()
                        .filter(|candidate| candidate.context == Some(context))
                    {
                        for source in &candidate.sources {
                            add(
                                &mut out,
                                candidate.text.clone(),
                                *source,
                                candidate.basis.as_deref(),
                                Some(context),
                            );
                        }
                    }
                }
                Layer::Derived(names) => {
                    for text in names
                        .index()
                        .texts_in_context(names.table(), hash, Some(context))
                    {
                        add(&mut out, text, Source::Dictionary, None, Some(context));
                    }
                }
            }
        }
        if out.is_empty() {
            return self.lookup(hash);
        }
        Candidates::new(out)
    }

    /// The resolution of a hash in one native context.
    pub fn resolve_in_context(
        &self,
        hash: u32,
        context: Option<crate::rpf::names::NameContext>,
    ) -> Resolution {
        let candidates = self.lookup_in_context(hash, context);
        match status_of(&candidates) {
            Status::Unresolved => Resolution::Unresolved,
            Status::Unique => Resolution::Unique(candidates[0].clone()),
            Status::Ambiguous => Resolution::Ambiguous(candidates),
            Status::Verified => {
                let candidate = candidates
                    .iter()
                    .find(|entry| entry.verified())
                    .expect("the status says one candidate is verified");
                Resolution::Verified {
                    candidate: candidate.clone(),
                    alternatives: candidates.len() - 1,
                }
            }
        }
    }

    /// How well a hash is named.
    pub fn status(&self, hash: u32) -> Status {
        status_of(&self.lookup(hash))
    }

    /// Whether any candidate reproduces the hash, verified or not.
    pub fn resolves(&self, hash: u32) -> bool {
        !self.lookup(hash).is_empty()
    }

    /// How many of the hashes this catalog names fall in each state. The
    /// states always sum to [`Catalog::len`].
    pub fn status_counts(&self) -> BTreeMap<Status, usize> {
        let mut counts: BTreeMap<Status, usize> =
            Status::ALL.into_iter().map(|status| (status, 0)).collect();
        match self.layers.as_slice() {
            [] => {}
            [Layer::Owned(map)] => {
                for candidates in map.values() {
                    *counts.entry(status_of(candidates)).or_default() += 1;
                }
            }
            [Layer::Derived(names)] => {
                let ambiguous = names.index().ambiguous();
                *counts.entry(Status::Unique).or_default() += names.index().len() - ambiguous;
                *counts.entry(Status::Ambiguous).or_default() += ambiguous;
            }
            layers => {
                let derived: Vec<&DerivedNames> = layers
                    .iter()
                    .filter_map(|layer| match layer {
                        Layer::Derived(names) => Some(names),
                        Layer::Owned(_) => None,
                    })
                    .collect();
                let mut direct: BTreeSet<u32> = BTreeSet::new();
                for layer in layers {
                    if let Layer::Owned(map) = layer {
                        direct.extend(map.keys().copied());
                    }
                }
                // More than one index would make the overlap expensive to
                // settle without resolving every hash. No caller builds that.
                if derived.len() > 1 {
                    for hash in self.identifiers() {
                        *counts.entry(self.status(hash)).or_default() += 1;
                    }
                    return counts;
                }
                if let Some(names) = derived.first() {
                    let ambiguous = names.index().ambiguous();
                    *counts.entry(Status::Unique).or_default() += names.index().len() - ambiguous;
                    *counts.entry(Status::Ambiguous).or_default() += ambiguous;
                    // The index already counted the hashes a direct layer also
                    // names; take those back before resolving them.
                    for hash in &direct {
                        match names.index().count(*hash) {
                            0 => {}
                            1 => *counts.entry(Status::Unique).or_default() -= 1,
                            _ => *counts.entry(Status::Ambiguous).or_default() -= 1,
                        }
                    }
                }
                for hash in &direct {
                    *counts.entry(self.status(*hash)).or_default() += 1;
                }
            }
        }
        counts
    }

    /// The candidates for a hash, with the state they establish.
    pub fn resolve(&self, hash: u32) -> Resolution {
        let candidates = self.lookup(hash);
        match status_of(&candidates) {
            Status::Unresolved => Resolution::Unresolved,
            Status::Unique => Resolution::Unique(candidates[0].clone()),
            Status::Ambiguous => Resolution::Ambiguous(candidates),
            Status::Verified => {
                let candidate = candidates
                    .iter()
                    .find(|entry| entry.verified())
                    .expect("the status says one candidate is verified");
                Resolution::Verified {
                    candidate: candidate.clone(),
                    alternatives: candidates.len() - 1,
                }
            }
        }
    }

    /// The catalog as a schema name file: declarations, then one record per
    /// candidate, sorted by hash, then text, then source.
    ///
    /// This walks every hash, so a catalog over the built-in tables
    /// materializes all of it. It is the debug builder's export, not a path a
    /// document reader takes.
    pub fn to_text(&self) -> String {
        let all: Vec<(u32, Candidates)> = self
            .identifiers()
            .map(|hash| (hash, self.lookup(hash)))
            .collect();
        let mut records: Vec<(u32, &Candidate, Source)> = Vec::new();
        for (hash, candidates) in &all {
            for candidate in candidates.iter() {
                for source in &candidate.sources {
                    records.push((*hash, candidate, *source));
                }
            }
        }
        records.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.text.cmp(&right.1.text))
                .then_with(|| left.2.rank().cmp(&right.2.rank()))
        });
        let mut out = String::new();
        out.push_str(VERSION_MARKER);
        out.push(' ');
        out.push_str(&VERSION.to_string());
        out.push('\n');
        out.push_str(DOMAIN_MARKER);
        out.push(' ');
        out.push_str(DOMAIN);
        out.push('\n');
        for (hash, candidate, source) in records {
            out.push_str(&format!(
                "0x{hash:08X}\t{}\t{}",
                candidate.text,
                source.name()
            ));
            if source == Source::Adjudicated
                && let Some(basis) = &candidate.basis
            {
                out.push('\t');
                out.push_str(basis);
            }
            out.push('\n');
        }
        out
    }

    /// Reads a complete schema name file. A wrong domain, malformed records and
    /// an adjudicated record that does not reproduce its hash are errors.
    pub fn read(path: &Path) -> Result<Self, CatalogError> {
        Self::parse_reader(BufReader::new(fs::File::open(path)?))
    }

    /// Parses a complete byte slice. A slice cannot fail to read, so this
    /// convenience form delegates to [`Catalog::parse_reader`].
    pub fn parse(bytes: &[u8]) -> Result<Self, CatalogError> {
        Self::parse_reader(Cursor::new(bytes))
    }

    /// Parses records from `reader` through EOF. A record has no line-size
    /// ceiling. I/O errors are returned, never treated as EOF.
    pub fn parse_reader<R: BufRead>(reader: R) -> Result<Self, CatalogError> {
        let mut version = None;
        let mut domain = None;
        let mut catalog = Self::new();
        let mut lines = LineReader::new(reader);
        let mut buffer = Vec::new();
        while let Some(line_number) = lines.read_line(&mut buffer)? {
            let text =
                std::str::from_utf8(&buffer).map_err(|_| invalid(line_number, "not UTF-8"))?;
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(VERSION_MARKER) {
                let declared: u32 = rest
                    .trim()
                    .parse()
                    .map_err(|_| invalid(line_number, "the format version is not a number"))?;
                if declared != VERSION {
                    return Err(invalid(
                        line_number,
                        &format!("unsupported format version {declared}; expected {VERSION}"),
                    ));
                }
                version = Some(declared);
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix(DOMAIN_MARKER) {
                let declared = rest.trim();
                if declared != DOMAIN {
                    return Err(invalid(
                        line_number,
                        &format!(
                            "the file declares domain '{declared}'; a metadata name file is {DOMAIN}"
                        ),
                    ));
                }
                domain = Some(declared.to_string());
                continue;
            }
            if trimmed.starts_with('#') {
                continue;
            }
            if version.is_none() || domain.is_none() {
                return Err(invalid(
                    line_number,
                    "the version and domain declarations must come before the first record",
                ));
            }
            let fields: Vec<&str> = trimmed.split('\t').collect();
            if fields.len() < 3 || fields.len() > 4 {
                return Err(invalid(
                    line_number,
                    "a record is HASH<TAB>NAME<TAB>SOURCE with an optional basis",
                ));
            }
            let hash = parse_hash(fields[0])
                .ok_or_else(|| invalid(line_number, "the hash is not 0x and 8 hex digits"))?;
            let source = Source::parse(fields[2]).ok_or_else(|| {
                invalid(
                    line_number,
                    &format!("'{}' is not a known source", fields[2]),
                )
            })?;
            let basis = fields.get(3).map(|basis| basis.trim());
            if source == Source::Adjudicated && basis.is_none_or(str::is_empty) {
                return Err(invalid(
                    line_number,
                    "an adjudicated record must state its basis",
                ));
            }
            if source == Source::Adjudicated {
                if identifier_hash(fields[1].as_bytes()) != hash {
                    return Err(invalid(
                        line_number,
                        "an adjudicated name does not reproduce its hash",
                    ));
                }
                // The basis is present: the branch above refused a record
                // without one.
                let basis = basis.unwrap_or_default();
                if !catalog.insert_adjudicated(hash, fields[1], basis) {
                    return Err(invalid(
                        line_number,
                        "the adjudicated record could not be stored",
                    ));
                }
            } else if !catalog
                .insert(fields[1], source)
                .is_some_and(|value| value == hash)
            {
                return Err(invalid(
                    line_number,
                    "the name does not reproduce the declared hash",
                ));
            }
        }
        if version.is_none() || domain.is_none() {
            return Err(invalid(
                0,
                "the version and domain declarations are required",
            ));
        }
        Ok(catalog)
    }

    /// Coverage of an inventory, over all identifiers and per category.
    pub fn coverage(&self, inventory: &Inventory) -> Coverage {
        let mut coverage = Coverage {
            distinct: inventory.len(),
            occurrences: inventory.occurrences(),
            ..Coverage::default()
        };
        let mut categories: BTreeMap<Category, CategoryCoverage> = Category::ALL
            .into_iter()
            .map(|category| {
                (
                    category,
                    CategoryCoverage {
                        category,
                        ..CategoryCoverage::default()
                    },
                )
            })
            .collect();
        for identifier in inventory.identifiers() {
            let status = self.status(identifier.hash);
            coverage.tally(status, identifier.occurrences);
            for (category, count) in &identifier.categories {
                let entry = categories
                    .entry(*category)
                    .or_insert_with(|| CategoryCoverage {
                        category: *category,
                        ..CategoryCoverage::default()
                    });
                entry.tally(status, *count);
            }
        }
        coverage.categories = categories.into_values().collect();
        coverage
    }

    /// What each source contributed, in [`Source::ALL`] order.
    ///
    /// A hash is credited to the first source in that order that names it. A
    /// later source that names the same text is corroboration; a later source
    /// that names a different text adds an alternative and makes the hash
    /// ambiguous.
    pub fn contributions(&self, inventory: &Inventory) -> Vec<Contribution> {
        let mut contributions: BTreeMap<Source, Contribution> = Source::ALL
            .into_iter()
            .map(|source| {
                (
                    source,
                    Contribution {
                        source,
                        texts: self.scanned(source),
                        ..Contribution::default()
                    },
                )
            })
            .collect();
        for identifier in inventory.identifiers() {
            let candidates = self.lookup(identifier.hash);
            let naming: Vec<Source> = Source::ALL
                .into_iter()
                .filter(|source| {
                    candidates
                        .iter()
                        .any(|candidate| candidate.sources.contains(source))
                })
                .collect();
            let Some(primary) = naming.first().copied() else {
                continue;
            };
            let primary_text: Vec<&str> = candidates
                .iter()
                .filter(|candidate| candidate.sources.contains(&primary))
                .map(|candidate| candidate.text.as_ref())
                .collect();
            if let Some(entry) = contributions.get_mut(&primary) {
                entry.first += 1;
                entry.first_occurrences += identifier.occurrences;
            }
            for source in naming.iter().skip(1) {
                let same = candidates.iter().any(|candidate| {
                    candidate.sources.contains(source)
                        && primary_text.contains(&candidate.text.as_ref())
                });
                if let Some(entry) = contributions.get_mut(source) {
                    if same {
                        entry.corroborated += 1;
                    } else {
                        entry.alternative += 1;
                    }
                }
            }
        }
        contributions.into_values().collect()
    }
}

fn parse_hash(text: &str) -> Option<u32> {
    let value = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    if value.len() != 8 {
        return None;
    }
    u32::from_str_radix(value, 16).ok()
}

fn invalid(line: usize, message: &str) -> CatalogError {
    CatalogError::Invalid {
        line,
        message: message.to_string(),
    }
}

/// How many identifiers fall in one state.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    pub distinct: usize,
    pub occurrences: u64,
}

impl Tally {
    fn add(&mut self, occurrences: u64) {
        self.distinct += 1;
        self.occurrences += occurrences;
    }
}

/// Coverage of one identifier category.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CategoryCoverage {
    pub category: Category,
    /// Every identifier seen in this category.
    pub total: Tally,
    pub unresolved: Tally,
    pub unique: Tally,
    pub ambiguous: Tally,
    pub verified: Tally,
}

impl Default for CategoryCoverage {
    fn default() -> Self {
        Self {
            category: Category::Structure,
            total: Tally::default(),
            unresolved: Tally::default(),
            unique: Tally::default(),
            ambiguous: Tally::default(),
            verified: Tally::default(),
        }
    }
}

impl CategoryCoverage {
    fn tally(&mut self, status: Status, occurrences: u64) {
        self.total.add(occurrences);
        match status {
            Status::Unresolved => self.unresolved.add(occurrences),
            Status::Unique => self.unique.add(occurrences),
            Status::Ambiguous => self.ambiguous.add(occurrences),
            Status::Verified => self.verified.add(occurrences),
        }
    }
}

/// How much of an inventory a catalog names.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Coverage {
    pub distinct: usize,
    pub occurrences: u64,
    pub unresolved: Tally,
    pub unique: Tally,
    pub ambiguous: Tally,
    pub verified: Tally,
    pub categories: Vec<CategoryCoverage>,
}

impl Coverage {
    fn tally(&mut self, status: Status, occurrences: u64) {
        match status {
            Status::Unresolved => self.unresolved.add(occurrences),
            Status::Unique => self.unique.add(occurrences),
            Status::Ambiguous => self.ambiguous.add(occurrences),
            Status::Verified => self.verified.add(occurrences),
        }
    }

    /// Identifiers with at least one candidate, verified or not.
    pub fn named_distinct(&self) -> usize {
        self.distinct - self.unresolved.distinct
    }

    /// The share of distinct identifiers with at least one candidate.
    pub fn by_distinct(&self) -> f64 {
        share(self.named_distinct(), self.distinct)
    }

    /// The share of occurrences whose identifier has at least one candidate.
    pub fn by_occurrence(&self) -> f64 {
        share(
            (self.occurrences - self.unresolved.occurrences) as usize,
            self.occurrences as usize,
        )
    }
}

fn share(part: usize, whole: usize) -> f64 {
    if whole == 0 {
        0.0
    } else {
        part as f64 / whole as f64
    }
}

/// What one candidate source added to an inventory's coverage.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Contribution {
    pub source: Source,
    /// Texts the source offered, matched or not.
    pub texts: u64,
    /// Identifiers this source named first.
    pub first: usize,
    /// Occurrences of the identifiers this source named first.
    pub first_occurrences: u64,
    /// Identifiers an earlier source already named with the same text.
    pub corroborated: usize,
    /// Identifiers where this source names a different text, adding an
    /// alternative preimage.
    pub alternative: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn catalog() -> Catalog {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Dictionary);
        catalog
    }

    /// A table and its index with the `'static` lifetime a layer needs.
    fn leaked(
        text: &str,
    ) -> (
        &'static StringTable,
        &'static crate::schema::index::NameIndex,
    ) {
        let parsed = StringTable::parse(text.as_bytes());
        let mut names = StringTable::default();
        for entry in parsed.entries() {
            names.add(crate::rpf::names::table::TableEntry {
                name: entry.name.clone(),
                uses: Use::IDENTIFIER,
                declared: entry.declared,
                context: None,
            });
        }
        let table: &'static StringTable = Box::leak(Box::new(names));
        let index: &'static crate::schema::index::NameIndex =
            Box::leak(Box::new(crate::schema::index::NameIndex::build(table)));
        (table, index)
    }

    #[test]
    fn a_text_only_record_is_not_an_identifier_candidate() {
        use crate::rpf::names::table::TableEntry;

        let mut table = StringTable::default();
        table.add(TableEntry {
            name: "fMass".into(),
            uses: Use::IDENTIFIER,
            declared: None,
            context: None,
        });
        table.add(TableEntry {
            name: "a stored value".into(),
            uses: Use::TEXT,
            declared: None,
            context: None,
        });
        table.add(TableEntry {
            name: "a/path/name.rpf".into(),
            uses: Use::FILENAME,
            declared: None,
            context: None,
        });
        table.add(TableEntry {
            name: "0A/ǈW".into(),
            uses: Use::UNKNOWN,
            declared: None,
            context: None,
        });
        table.add(TableEntry {
            name: "unclassifiedField".into(),
            uses: Use::UNKNOWN,
            declared: None,
            context: None,
        });
        let catalog = Catalog::from_table(&table);
        assert!(!catalog.lookup(identifier_hash(b"fMass")).is_empty());
        assert!(
            catalog
                .lookup(identifier_hash(b"a stored value"))
                .is_empty()
        );
        assert!(
            catalog
                .lookup(identifier_hash(b"a/path/name.rpf"))
                .is_empty()
        );
        assert!(
            catalog
                .lookup(identifier_hash("0A/ǈW".as_bytes()))
                .is_empty()
        );
        assert!(
            !catalog
                .lookup(identifier_hash(b"unclassifiedField"))
                .is_empty()
        );
    }

    #[test]
    fn a_derived_table_applies_the_same_identifier_rule() {
        use crate::rpf::names::table::TableEntry;

        let mut table = StringTable::default();
        for (name, uses) in [
            ("data/effects/vfxglassinfo.zmt", Use::FILENAME),
            ("0A/ǈW", Use::UNKNOWN),
            ("unclassifiedField", Use::UNKNOWN),
            ("fMass", Use::IDENTIFIER),
        ] {
            table.add(TableEntry {
                name: name.into(),
                uses,
                declared: None,
                context: None,
            });
        }
        let source: &'static StringTable = Box::leak(Box::new(table));
        let index: &'static crate::schema::index::NameIndex =
            Box::leak(Box::new(crate::schema::index::NameIndex::build(source)));
        let catalog = Catalog::from_derived(DerivedNames::new(source, index));
        assert!(catalog.lookup(identifier_hash(b"vfxglassinfo")).is_empty());
        assert!(
            catalog
                .lookup(identifier_hash("0A/ǈW".as_bytes()))
                .is_empty()
        );
        assert!(
            !catalog
                .lookup(identifier_hash(b"unclassifiedField"))
                .is_empty()
        );
        assert!(!catalog.lookup(identifier_hash(b"fMass")).is_empty());
    }

    #[test]
    fn a_hash_with_no_candidate_is_unresolved() {
        assert_eq!(catalog().status(0x1234_5678), Status::Unresolved);
        assert!(Catalog::new().lookup(0x1234_5678).is_empty());
    }

    #[test]
    fn one_text_is_a_unique_candidate() {
        let catalog = catalog();
        assert_eq!(catalog.status(0x0c92_8991), Status::Unique);
        assert_eq!(catalog.lookup(0x0c92_8991)[0].text, "Position".to_string());
    }

    #[test]
    fn the_original_case_is_kept_and_case_is_significant() {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Dictionary);
        catalog.insert("position", Source::Executable);
        // Two spellings hash differently, so they are two hashes.
        assert_eq!(catalog.len(), 2);
        assert_eq!(
            catalog.lookup(identifier_hash(b"Position"))[0].text,
            "Position"
        );
        assert_eq!(
            catalog.lookup(identifier_hash(b"position"))[0].text,
            "position"
        );
    }

    #[test]
    fn a_collision_keeps_both_texts_and_is_ambiguous() {
        // A constructed 32-bit collision: both spellings are the same
        // identifier hash. A catalog must never pick one.
        let (first, second) = ("aqaa", "elue");
        assert_eq!(identifier_hash(first.as_bytes()), 0x18be_d31f);
        assert_eq!(identifier_hash(second.as_bytes()), 0x18be_d31f);
        let mut catalog = Catalog::new();
        catalog.insert(first, Source::Dictionary);
        catalog.insert(second, Source::Executable);
        let resolution = catalog.resolve(0x18be_d31f);
        assert_eq!(resolution.status(), Status::Ambiguous);
        match resolution {
            Resolution::Ambiguous(candidates) => {
                let texts: Vec<&str> = candidates
                    .iter()
                    .map(|candidate| candidate.text.as_ref())
                    .collect();
                assert_eq!(texts, [first, second]);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_same_text_from_two_sources_stays_unique_and_keeps_both_sources() {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Dictionary);
        catalog.insert("Position", Source::Executable);
        assert_eq!(catalog.status(0x0c92_8991), Status::Unique);
        assert_eq!(
            catalog.lookup(0x0c92_8991)[0].sources,
            [Source::Dictionary, Source::Executable]
        );
    }

    #[test]
    fn an_adjudicated_identity_is_verified_and_needs_its_basis() {
        let mut catalog = Catalog::new();
        assert!(!catalog.insert_adjudicated(0x0c92_8991, "Position", "  "));
        // A text that does not reproduce the hash is refused.
        assert!(!catalog.insert_adjudicated(0x0c92_8991, "position", "stated"));
        assert_eq!(catalog.status(0x0c92_8991), Status::Unresolved);
        assert!(catalog.insert_adjudicated(
            0x0c92_8991,
            "Position",
            "the field is stored in the same order as the documented previous generation"
        ));
        assert_eq!(catalog.status(0x0c92_8991), Status::Verified);
        assert!(catalog.lookup(0x0c92_8991)[0].verified());
    }

    #[test]
    fn a_candidate_that_is_not_adjudicated_is_never_verified() {
        let catalog = catalog();
        assert_eq!(catalog.status(0x0c92_8991), Status::Unique);
        assert!(!catalog.lookup(0x0c92_8991)[0].verified());
    }

    #[test]
    fn an_inventory_bound_insert_keeps_only_matching_texts() {
        let mut inventory = Inventory::new();
        inventory.insert(0x0c92_8991, Category::Field, 3);
        let mut catalog = Catalog::new();
        assert_eq!(
            catalog.insert_in(&inventory, "Position", Source::OdrpText),
            Some(0x0c92_8991)
        );
        assert_eq!(
            catalog.insert_in(&inventory, "Chevrolet", Source::OdrpText),
            None
        );
        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.candidates(), 1);
    }

    #[test]
    fn the_text_form_round_trips_through_its_parser() {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Dictionary);
        catalog.insert("Position", Source::Executable);
        catalog.insert("Flags", Source::OdrpText);
        catalog.insert_adjudicated(0x6098_a50e, "Key", "the value table orders it first");
        let text = catalog.to_text();
        assert!(text.starts_with("# leonida-forge-schema-names: 1\n# domain: metadata32\n"));
        let parsed = Catalog::parse(text.as_bytes()).expect("a schema name file");
        assert_eq!(parsed, catalog);
        assert_eq!(parsed.status(0x6098_a50e), Status::Verified);
    }

    #[test]
    fn the_parser_refuses_a_wrong_domain_and_a_foreign_hash() {
        let header =
            "# leonida-forge-schema-names: 1\n# domain: key32\n0x0C928991\tPosition\tdictionary\n";
        assert!(Catalog::parse(header.as_bytes()).is_err());
        let wrong = "# leonida-forge-schema-names: 1\n# domain: metadata32\n0x0C928992\tPosition\tdictionary\n";
        assert!(Catalog::parse(wrong.as_bytes()).is_err());
        let no_basis = "# leonida-forge-schema-names: 1\n# domain: metadata32\n0x0C928991\tPosition\tadjudicated\n";
        assert!(Catalog::parse(no_basis.as_bytes()).is_err());
    }

    #[test]
    fn a_file_the_parser_accepts_is_detected_as_a_schema_file() {
        // `parse` allows comment lines above the declaration, so the detector
        // must too, or a valid name file is loaded as an archive table.
        let with_comment =
            "# written by hand\n\n# leonida-forge-schema-names: 1\n# domain: metadata32\n";
        assert!(Catalog::parse(with_comment.as_bytes()).is_ok());
        assert!(is_catalog(with_comment.as_bytes()));
        assert!(is_catalog(
            b"\xEF\xBB\xBF# leonida-forge-schema-names: 1\n# domain: metadata32\n"
        ));
        assert!(!is_catalog(b"data/effects/vfxglassinfo.zmt\n"));
        assert!(!is_catalog(b"# an archive name list\ndata/x.zmt\n"));
    }

    #[test]
    fn every_colliding_text_a_hash_holds_is_kept() {
        // Only a crafted collision set offers this many texts for one hash, so
        // the candidates are constructed directly. Nothing caps them: the hash
        // is ambiguous, every text is resolved and every text is serialized.
        let hash = 0x18be_d31f;
        let texts: Vec<String> = (0..40)
            .map(|index| format!("candidate{index:02}"))
            .collect();
        let mut candidates = Vec::new();
        for text in &texts {
            add(
                &mut candidates,
                Cow::Owned(text.clone()),
                Source::Executable,
                None,
                None,
            );
        }
        let mut catalog = Catalog::new();
        catalog.layers = vec![Layer::Owned(BTreeMap::from([(hash, candidates)]))];

        assert_eq!(catalog.len(), 1);
        assert_eq!(catalog.candidates(), 40);
        assert_eq!(catalog.status(hash), Status::Ambiguous);
        assert_eq!(catalog.status_counts()[&Status::Ambiguous], 1);
        let found = catalog.lookup(hash);
        let kept: Vec<&str> = found
            .iter()
            .map(|candidate| candidate.text.as_ref())
            .collect();
        assert_eq!(kept, texts.iter().map(String::as_str).collect::<Vec<_>>());

        let text = catalog.to_text();
        let records: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(records.len(), 40);
        assert_eq!(
            records.first().copied(),
            Some("0x18BED31F\tcandidate00\texecutable")
        );
        assert_eq!(
            records.last().copied(),
            Some("0x18BED31F\tcandidate39\texecutable")
        );
    }

    #[test]
    fn a_text_two_layers_hold_is_one_candidate_with_both_sources() {
        // `aqaa` and `elue` reproduce one hash. The direct layer offers the
        // first, the index offers both, and the later text is not suppressed.
        let (table, index) = leaked("aqaa\nelue\n");
        let mut catalog = Catalog::new();
        assert!(catalog.insert("aqaa", Source::Executable).is_some());
        catalog.merge(Catalog::from_derived(DerivedNames::new(table, index)));

        assert_eq!(catalog.len(), 1);
        let candidates = catalog.lookup(0x18be_d31f);
        assert_eq!(candidates.len(), 2);
        assert_eq!(candidates[0].text, "aqaa");
        assert_eq!(
            candidates[0].sources,
            [Source::Dictionary, Source::Executable]
        );
        assert_eq!(candidates[1].text, "elue");
        assert_eq!(catalog.status(0x18be_d31f), Status::Ambiguous);
    }

    #[test]
    fn a_cached_answer_follows_a_mutation() {
        let (table, index) = leaked("aqaa\n");
        let mut catalog = Catalog::from_derived(DerivedNames::new(table, index));
        let collision = 0x18be_d31f;
        let other = identifier_hash(b"Position");
        // Cache a hit and a miss.
        assert_eq!(catalog.status(collision), Status::Unique);
        assert_eq!(catalog.resolve(other), Resolution::Unresolved);
        // An insert appends a layer, which must drop both.
        assert!(catalog.insert("elue", Source::Executable).is_some());
        assert!(catalog.insert("Position", Source::Executable).is_some());
        assert_eq!(catalog.status(collision), Status::Ambiguous);
        assert_eq!(catalog.lookup(collision).len(), 2);
        assert_eq!(catalog.status(other), Status::Unique);
        let mut expected = vec![collision, other];
        expected.sort_unstable();
        assert_eq!(catalog.identifiers().collect::<Vec<u32>>(), expected);
        assert_eq!(
            catalog.status_counts().values().sum::<usize>(),
            catalog.len()
        );
    }

    #[test]
    fn a_final_table_record_without_a_newline_is_included() {
        let table = StringTable::parse(b"Position\nFlags\nfMa");
        assert_eq!(table.entries().len(), 3);

        let mut names = StringTable::default();
        for name in ["Position", "Flags", "fMa"] {
            names.add(crate::rpf::names::table::TableEntry {
                name: name.into(),
                uses: Use::IDENTIFIER,
                declared: None,
                context: None,
            });
        }
        let catalog = Catalog::from_table(&names);
        assert!(matches!(
            catalog.resolve(identifier_hash(b"fMa")),
            Resolution::Unique(_)
        ));

        let source: &'static StringTable = Box::leak(Box::new(names));
        let index: &'static crate::schema::index::NameIndex =
            Box::leak(Box::new(crate::schema::index::NameIndex::build(source)));
        let derived = Catalog::from_derived(DerivedNames::new(source, index));
        assert!(matches!(
            derived.resolve(identifier_hash(b"fMa")),
            Resolution::Unique(_)
        ));
    }

    #[test]
    fn the_text_form_is_sorted_and_deduplicated() {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Executable);
        catalog.insert("Position", Source::Executable);
        catalog.insert("Flags", Source::Dictionary);
        let text = catalog.to_text();
        let records: Vec<&str> = text.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            records,
            [
                "0x0C928991\tPosition\texecutable",
                "0x4B621302\tFlags\tdictionary"
            ]
        );
    }

    #[test]
    fn a_filename_table_does_not_offer_identifier_candidates() {
        let table = StringTable::parse(b"data/effects/vfxglassinfo.zmt\n");
        let catalog = Catalog::from_table(&table);
        assert!(catalog.lookup(identifier_hash(b"vfxglassinfo")).is_empty());
        assert!(catalog.is_empty());
    }

    #[test]
    fn a_catalog_keeps_a_context_separate_from_global() {
        use crate::rpf::names::NameContext;
        use crate::rpf::names::table::TableEntry;

        let owner = NameContext::structure(0x1234_5678);
        let hash = 0x18be_d31f;
        let mut table = StringTable::default();
        for (name, context) in [("aqaa", None), ("elue", Some(owner))] {
            table.add(TableEntry {
                name: name.into(),
                uses: Use::IDENTIFIER,
                declared: None,
                context,
            });
        }
        let catalog = Catalog::from_table(&table);
        assert_eq!(
            catalog.resolve(hash).status(),
            Status::Unique,
            "a context-free lookup reads only the global record"
        );
        assert!(matches!(
            catalog.resolve_in_context(hash, Some(owner)),
            Resolution::Unique(candidate) if candidate.text == "elue"
        ));
        assert!(matches!(
            catalog.resolve_in_context(hash, Some(NameContext::structure(0x8765_4321))),
            Resolution::Unique(candidate) if candidate.text == "aqaa"
        ));
    }

    #[test]
    fn an_identifier_record_offers_its_components_and_stems() {
        use crate::rpf::names::table::TableEntry;

        let mut table = StringTable::default();
        table.add(TableEntry {
            name: "data/effects/vfxglassinfo.zmt".into(),
            uses: Use::IDENTIFIER,
            declared: None,
            context: None,
        });
        let catalog = Catalog::from_table(&table);
        assert_eq!(
            catalog.lookup(identifier_hash(b"vfxglassinfo"))[0].text,
            "vfxglassinfo".to_string()
        );
        assert_eq!(
            catalog.lookup(identifier_hash(b"vfxglassinfo.zmt")).len(),
            1
        );
    }

    #[test]
    fn an_offer_that_repeats_is_stored_once() {
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Dictionary);
        catalog.insert("Position", Source::Dictionary);
        assert_eq!(catalog.lookup(0x0c92_8991).len(), 1);
        assert_eq!(catalog.lookup(0x0c92_8991)[0].sources.len(), 1);
    }

    #[test]
    fn the_source_order_decides_who_is_credited_first() {
        let mut inventory = Inventory::new();
        inventory.insert(0x0c92_8991, Category::Field, 2);
        let mut catalog = Catalog::new();
        catalog.insert("Position", Source::Executable);
        catalog.insert("Position", Source::Dictionary);
        let contributions = catalog.contributions(&inventory);
        let by_source = |source: Source| {
            contributions
                .iter()
                .find(|entry| entry.source == source)
                .cloned()
                .expect("the source has an entry")
        };
        assert_eq!(by_source(Source::Dictionary).first, 1);
        assert_eq!(by_source(Source::Dictionary).first_occurrences, 2);
        assert_eq!(by_source(Source::Executable).corroborated, 1);
        assert_eq!(by_source(Source::Executable).first, 0);
        assert_eq!(by_source(Source::OdrpText).texts, 0);
    }
}
