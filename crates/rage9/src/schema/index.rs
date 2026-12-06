//! A compact index from a 32-bit metadata identifier hash to the texts of one
//! immutable name table.
//!
//! [`Catalog::from_table`](super::Catalog) derives its candidates by hashing
//! every name, every path component and every stem and storing the texts it
//! finds. Over the million names the application carries that costs seconds
//! and hundreds of megabytes, and the result is rebuilt for every document a
//! reader opens. The same derivation can be stored as ranges into the table
//! that already holds the text: a text costs the hash it reproduces plus a
//! twelve-byte range, no text is copied, and one index serves every catalog
//! derived from the same table.
//!
//! The index is what [`Catalog`](super::Catalog) reads when it is given
//! [`DerivedNames`]; [`Catalog::from_table`](super::Catalog) stays the
//! exhaustive, owned derivation the debug builder and the differential tests
//! use.
//!
//! The index is immutable and holds no reference to its table, so the two are
//! paired explicitly in [`DerivedNames`]. Text is read through the table at
//! lookup time, so an entry position that is stale against a different table
//! would be a defect; the pairing exists to make that impossible to express in
//! [`Catalog`](super::Catalog).

use std::borrow::Cow;

use crate::rpf::names::table::is_checked_name;
use crate::rpf::names::{NameContext, StringTable};

use super::hash::identifier_hash;

/// The longest group the index deduplicates by comparing every pair. A hash
/// with more colliding texts than this is deduplicated by sorting them.
///
/// This selects an algorithm, not an admission bound: both paths keep exactly
/// the distinct texts, in table order, and neither drops one.
const LINEAR_GROUP: usize = 64;

/// One text of the table, as a range into the name of one entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TextRef {
    entry: u32,
    start: u32,
    len: u32,
}

/// A reference only when its entry, offset and length fit the index's `u32`
/// representation. A larger name fails explicitly at the call site.
fn text_ref(entry: u32, start: usize, len: usize) -> Option<TextRef> {
    Some(TextRef {
        entry,
        start: u32::try_from(start).ok()?,
        len: u32::try_from(len).ok()?,
    })
}

impl TextRef {
    /// The text this range holds, borrowed from the table.
    fn text_of<'a>(&self, table: &'a StringTable) -> &'a str {
        debug_assert!((self.entry as usize) < table.entries().len());
        let name = table.entries()[self.entry as usize].name.as_ref();
        let start = self.start as usize;
        let end = start + self.len as usize;
        debug_assert!(end <= name.len(), "a text range stays inside its name");
        &name[start..end]
    }

    /// The text this range holds. Embedded names borrow the generated
    /// artifact's pool, so a component of one borrows as well and the
    /// candidate keeps no copy.
    fn text<'a>(&self, table: &'a StringTable) -> Cow<'a, str> {
        let text = self.text_of(table);
        match &table.entries()[self.entry as usize].name {
            Cow::Borrowed(_) => Cow::Borrowed(text),
            Cow::Owned(_) => Cow::Owned(text.to_string()),
        }
    }
}

/// One candidate text under the hash it reproduces.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IndexEntry {
    hash: u32,
    text: TextRef,
    context: Option<NameContext>,
}

/// The identifier hashes of one immutable name table, sorted, with every text
/// that reproduces each one.
///
/// Nothing is capped. A hash keeps every distinct text that reproduces it, and
/// the index keeps every hash the table offers.
#[derive(Debug, PartialEq, Eq)]
pub struct NameIndex {
    /// Sorted by hash, then in the order the table offered the texts.
    entries: Vec<IndexEntry>,
    /// The distinct hashes, ascending.
    hashes: Vec<u32>,
    /// Hashes with more than one distinct text.
    ambiguous: usize,
}

impl NameIndex {
    /// Indexes `table`. The table is only read; the index keeps positions into
    /// it, not the text.
    ///
    /// The work is one pass over the table's names, then one sort. Each name
    /// contributes itself, its stem, and every path component with its stem,
    /// which is exactly what [`Catalog::from_table`](super::Catalog) indexes.
    ///
    /// A text costs one sixteen-byte record and no copy of its bytes. The
    /// count is bounded by the table's own byte limit: a component needs at
    /// least one byte and a separator, so a table of `n` bytes offers fewer
    /// than `2n` texts.
    pub fn build(table: &StringTable) -> Self {
        let mut texts: Vec<IndexEntry> = Vec::with_capacity(table.entries().len() * 2);
        let mut ranges: Vec<(usize, usize)> = Vec::with_capacity(8);
        for (number, entry) in table.entries().iter().enumerate() {
            if !super::catalog::table_entry_is_identifier(entry) {
                continue;
            }
            let entry_number = u32::try_from(number).expect("a table fits a u32 of entries");
            let name = entry.name.as_ref();
            ranges.clear();
            ranges_of(name, &mut ranges);
            for &(start, len) in &ranges {
                let text = &name[start..start + len];
                if !is_checked_name(text) {
                    continue;
                }
                texts.push(IndexEntry {
                    hash: identifier_hash(text.as_bytes()),
                    text: text_ref(entry_number, start, len)
                        .expect("a name component exceeds the index representation"),
                    context: entry.context,
                });
            }
        }
        // Stable, so the texts of one hash keep the order the table offered
        // them and a repeated text is recognised as one candidate.
        texts.sort_by_key(|entry| (entry.hash, entry.context));
        let mut kept: Vec<IndexEntry> = Vec::new();
        let mut hashes: Vec<u32> = Vec::new();
        let mut ambiguous = 0;
        let mut start = 0;
        while start < texts.len() {
            let hash = texts[start].hash;
            let context = texts[start].context;
            let mut end = start + 1;
            while end < texts.len() && texts[end].hash == hash && texts[end].context == context {
                end += 1;
            }
            let group = &texts[start..end];
            let first = kept.len();
            if group.len() <= LINEAR_GROUP {
                for candidate in group {
                    let repeated = kept[first..]
                        .iter()
                        .any(|existing| same_text(table, existing.text, candidate.text));
                    if !repeated {
                        kept.push(*candidate);
                    }
                }
            } else {
                push_distinct_by_text(table, group, &mut kept);
            }
            if hashes.last() != Some(&hash) {
                hashes.push(hash);
            }
            if kept.len() - first > 1 {
                ambiguous += 1;
            }
            start = end;
        }
        // The candidates are fewer than the texts they were derived from, so
        // the growth capacity is given back rather than kept for the process's
        // lifetime.
        kept.shrink_to_fit();
        hashes.shrink_to_fit();
        Self {
            entries: kept,
            hashes,
            ambiguous,
        }
    }

    /// The distinct hashes with at least one candidate.
    pub fn len(&self) -> usize {
        self.hashes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.hashes.is_empty()
    }

    /// The candidate texts held, over every hash.
    pub fn candidates(&self) -> usize {
        self.entries.len()
    }

    /// The hashes more than one text reproduces.
    pub fn ambiguous(&self) -> usize {
        self.ambiguous
    }

    /// The distinct hashes, ascending.
    pub fn hashes(&self) -> &[u32] {
        &self.hashes
    }

    /// Where `hash` sits among the distinct hashes, or `None`.
    pub fn position(&self, hash: u32) -> Option<usize> {
        let position = self.hashes.partition_point(|value| *value < hash);
        (self.hashes.get(position) == Some(&hash)).then_some(position)
    }

    /// How many distinct texts reproduce `hash`.
    pub fn count(&self, hash: u32) -> usize {
        let (start, end) = self.range(hash);
        end - start
    }

    /// The global texts that reproduce `hash`, in the order the table offered
    /// them. A contextual record is never a context-free answer.
    pub fn texts<'a>(
        &'a self,
        table: &'a StringTable,
        hash: u32,
    ) -> impl Iterator<Item = Cow<'a, str>> + 'a {
        self.texts_in_context(table, hash, None)
    }

    /// The texts for `hash` in exactly one context. `None` selects the global
    /// records.
    pub fn texts_in_context<'a>(
        &'a self,
        table: &'a StringTable,
        hash: u32,
        context: Option<NameContext>,
    ) -> impl Iterator<Item = Cow<'a, str>> + 'a {
        let (start, end) = self.range(hash);
        self.entries[start..end]
            .iter()
            .filter(move |entry| entry.context == context)
            .map(move |entry| entry.text.text(table))
    }

    /// Whether any contextual record names `hash`.
    pub fn has_context(&self, hash: u32) -> bool {
        let (start, end) = self.range(hash);
        self.entries[start..end]
            .iter()
            .any(|entry| entry.context.is_some())
    }

    fn range(&self, hash: u32) -> (usize, usize) {
        let start = self.entries.partition_point(|entry| entry.hash < hash);
        let end = self.entries.partition_point(|entry| entry.hash <= hash);
        (start, end)
    }
}

/// An immutable name table together with the identifier index over it.
///
/// [`Catalog`](super::Catalog) holds one of these as a read-only layer instead
/// of copying the table's names into candidates. Both references must come from
/// the same table; [`DerivedNames::new`] is the only constructor that pairs
/// them.
#[derive(Clone, Copy)]
pub struct DerivedNames {
    table: &'static StringTable,
    index: &'static NameIndex,
}

impl DerivedNames {
    pub fn new(table: &'static StringTable, index: &'static NameIndex) -> Self {
        Self { table, index }
    }

    pub fn table(&self) -> &'static StringTable {
        self.table
    }

    pub fn index(&self) -> &'static NameIndex {
        self.index
    }

    /// Whether both layers read the same table and the same index.
    pub fn same(&self, other: &Self) -> bool {
        std::ptr::eq(self.table, other.table) && std::ptr::eq(self.index, other.index)
    }
}

impl PartialEq for DerivedNames {
    fn eq(&self, other: &Self) -> bool {
        self.same(other)
    }
}

impl Eq for DerivedNames {}

impl std::fmt::Debug for DerivedNames {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DerivedNames")
            .field("hashes", &self.index.len())
            .field("candidates", &self.index.candidates())
            .finish()
    }
}

fn same_text(table: &StringTable, left: TextRef, right: TextRef) -> bool {
    left.len == right.len && left.text_of(table) == right.text_of(table)
}

/// Pushes the distinct texts of one hash, in table order.
///
/// A group larger than [`LINEAR_GROUP`] is deduplicated by sorting its texts,
/// which keeps the work at `n log n` instead of the pairwise comparison's
/// `n²`. The result is the same set of texts in the same order.
fn push_distinct_by_text(table: &StringTable, group: &[IndexEntry], kept: &mut Vec<IndexEntry>) {
    let mut order: Vec<u32> = (0..group.len() as u32).collect();
    order.sort_unstable_by(|left, right| {
        let left_text = group[*left as usize].text;
        let right_text = group[*right as usize].text;
        left_text
            .text_of(table)
            .cmp(right_text.text_of(table))
            .then_with(|| left.cmp(right))
    });
    let mut distinct: Vec<u32> = Vec::with_capacity(order.len());
    let mut previous: Option<TextRef> = None;
    for &index in &order {
        let text = group[index as usize].text;
        if previous.is_some_and(|previous| same_text(table, previous, text)) {
            continue;
        }
        previous = Some(text);
        distinct.push(index);
    }
    // Back to table order, which is the order the texts were offered in.
    distinct.sort_unstable();
    kept.extend(distinct.into_iter().map(|index| group[index as usize]));
}

/// The byte ranges of one entry name that
/// [`Catalog::insert_name`](super::Catalog) indexes, in the order it indexes
/// them: the name and its stem, then every path component and its stem.
fn ranges_of(name: &str, out: &mut Vec<(usize, usize)>) {
    if name.is_empty() {
        return;
    }
    component(name, 0, name.len(), out);
    let mut start = 0;
    for (index, byte) in name.bytes().enumerate() {
        if byte == b'/' || byte == b'\\' {
            component(name, start, index, out);
            start = index + 1;
        }
    }
    component(name, start, name.len(), out);
}

/// One text and, when it has an extension, its stem. An empty range is not a
/// name, so it contributes nothing.
fn component(name: &str, start: usize, end: usize, out: &mut Vec<(usize, usize)>) {
    if start >= end {
        return;
    }
    out.push((start, end - start));
    let part = &name[start..end];
    if let Some((stem, _)) = part.rsplit_once('.')
        && !stem.is_empty()
    {
        out.push((start, stem.len()));
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::super::catalog::Catalog;
    use super::super::{Resolution, Status};
    use super::*;

    fn table(text: &str) -> StringTable {
        let parsed = StringTable::parse(text.as_bytes());
        let mut table = StringTable::default();
        for entry in parsed.entries() {
            table.add(crate::rpf::names::TableEntry {
                name: entry.name.clone(),
                uses: crate::rpf::names::Use::IDENTIFIER,
                declared: entry.declared,
                context: None,
            });
        }
        table
    }

    /// A table and its index with the `'static` lifetime a derived layer needs.
    fn leaked(text: &str) -> (&'static StringTable, &'static NameIndex) {
        let table: &'static StringTable = Box::leak(Box::new(table(text)));
        let index: &'static NameIndex = Box::leak(Box::new(NameIndex::build(table)));
        (table, index)
    }

    /// A table over text that already outlives the test, built the way the
    /// generated artifact is: no position index and no copy of a name, so a
    /// million-entry fixture stays affordable.
    fn borrowed_table(names: impl IntoIterator<Item = &'static str>) -> &'static StringTable {
        let entries: Vec<crate::rpf::names::TableEntry> = names
            .into_iter()
            .map(|name| crate::rpf::names::TableEntry {
                name: Cow::Borrowed(name),
                uses: crate::rpf::names::Use::IDENTIFIER,
                declared: None,
                context: None,
            })
            .collect();
        Box::leak(Box::new(StringTable::from_records(entries)))
    }

    /// `count` distinct names of a fixed width, one per line.
    fn names(count: usize) -> String {
        let mut out = String::with_capacity(count * 10);
        for index in 0..count {
            out.push_str("id");
            out.push_str(&index.to_string());
            out.push('\n');
        }
        out
    }

    /// Paths with extensions, shared components, case variants, a known
    /// 32-bit collision, an empty component and a name without an extension.
    fn corpus() -> String {
        let mut text = String::new();
        for number in 0..800 {
            text.push_str(&format!(
                "data/effects/set{number}/vfxglassinfo{number}.zmt\n"
            ));
        }
        text.push_str("Position\nposition\nfMass\naqaa\nelue\na//b.\n.C\n");
        text
    }

    #[test]
    fn an_entry_offers_its_components_and_stems() {
        let mut ranges = Vec::new();
        ranges_of("data/effects/vfxglassinfo.zmt", &mut ranges);
        let name = "data/effects/vfxglassinfo.zmt";
        let texts: Vec<&str> = ranges
            .iter()
            .map(|&(start, len)| &name[start..start + len])
            .collect();
        assert_eq!(
            texts,
            [
                "data/effects/vfxglassinfo.zmt",
                "data/effects/vfxglassinfo",
                "data",
                "effects",
                "vfxglassinfo.zmt",
                "vfxglassinfo"
            ]
        );
    }

    #[test]
    fn an_empty_component_is_not_a_name() {
        let mut ranges = Vec::new();
        ranges_of("a//b.", &mut ranges);
        let name = "a//b.";
        let texts: Vec<&str> = ranges
            .iter()
            .map(|&(start, len)| &name[start..start + len])
            .collect();
        assert_eq!(texts, ["a//b.", "a//b", "a", "b.", "b"]);
    }

    #[test]
    fn a_repeated_text_is_stored_once_per_hash() {
        // The component `c.zmt` of one row spells the same text as the whole
        // entry of another.
        let table = table("c.zmt\na/c.zmt\n");
        let index = NameIndex::build(&table);
        assert_eq!(index.texts(&table, identifier_hash(b"c.zmt")).count(), 1);
        assert_eq!(index.ambiguous(), 0);
    }

    #[test]
    fn texts_come_back_in_table_order() {
        let table = table("aqaa\nelue\n");
        let index = NameIndex::build(&table);
        assert_eq!(index.count(0x18be_d31f), 2);
        assert_eq!(index.ambiguous(), 1);
        assert_eq!(
            index
                .texts(&table, 0x18be_d31f)
                .collect::<Vec<Cow<'_, str>>>(),
            ["aqaa", "elue"]
        );
    }

    #[test]
    fn a_control_name_names_nothing() {
        let table = table("position\n");
        let index = NameIndex::build(&table);
        // A NUL is a control byte, so `is_checked_name` refuses it and the
        // text names nothing.
        assert_eq!(index.count(identifier_hash(b"posi\0tion")), 0);
        assert_eq!(index.count(identifier_hash(b"position")), 1);
    }

    #[test]
    fn the_indexed_catalog_matches_the_owned_derivation() {
        let source = corpus();
        let owned = Catalog::from_table(&table(&source));
        let (table, index) = leaked(&source);
        let derived = Catalog::from_derived(DerivedNames::new(table, index));

        assert_eq!(derived.len(), owned.len());
        assert_eq!(derived.candidates(), owned.candidates());
        assert_eq!(derived.status_counts(), owned.status_counts());
        assert_eq!(derived.to_text(), owned.to_text());
        assert_eq!(
            derived.identifiers().collect::<Vec<u32>>(),
            owned.identifiers().collect::<Vec<u32>>()
        );
        for hash in owned.identifiers() {
            assert_eq!(derived.resolve(hash), owned.resolve(hash), "{hash:08X}");
            assert_eq!(
                derived.lookup(hash).to_vec(),
                owned.lookup(hash).to_vec(),
                "{hash:08X}"
            );
        }
        // The collision is the case both shapes have to keep ambiguous.
        assert_eq!(derived.status(0x18be_d31f), Status::Ambiguous);
        assert_eq!(derived.resolve(0x18be_d31f), owned.resolve(0x18be_d31f));
    }

    #[test]
    fn an_empty_table_indexes_to_nothing() {
        let (table, index) = leaked("");
        let catalog = Catalog::from_derived(DerivedNames::new(table, index));
        assert!(catalog.is_empty());
        assert_eq!(catalog.len(), 0);
        assert_eq!(catalog.candidates(), 0);
        assert_eq!(catalog.resolve(0x0c92_8991), Resolution::Unresolved);
    }

    #[test]
    fn a_local_table_precedes_the_index() {
        // `aqaa` and `elue` collide, and one is local, one built in.
        let (indexed, index) = leaked("aqaa\n");
        let mut catalog = Catalog::from_table(&table("elue\n"));
        catalog.merge(Catalog::from_derived(DerivedNames::new(indexed, index)));
        assert_eq!(catalog.lookup(0x18be_d31f).len(), 2);
        assert_eq!(catalog.lookup(0x18be_d31f)[0].text, "elue");
        assert_eq!(catalog.lookup(0x18be_d31f)[1].text, "aqaa");
        assert_eq!(catalog.status(0x18be_d31f), Status::Ambiguous);
        let counts = catalog.status_counts();
        assert_eq!(counts.values().sum::<usize>(), catalog.len());
        assert_eq!(counts[&Status::Ambiguous], 1);
    }

    #[test]
    fn one_materialization_serves_every_reader() {
        let (table, index) = leaked(&corpus());
        let catalog = Catalog::from_derived(DerivedNames::new(table, index));
        let hash = identifier_hash(b"fMass");
        assert!(catalog.lookup(hash).same(&catalog.lookup(hash)));
        assert_eq!(catalog.lookup(hash).len(), 1);
    }

    #[test]
    fn a_missing_hash_is_unresolved() {
        let (table, index) = leaked(&corpus());
        let catalog = Catalog::from_derived(DerivedNames::new(table, index));
        assert!(catalog.lookup(0).is_empty());
        assert_eq!(catalog.status(0), Status::Unresolved);
        assert!(!catalog.resolves(0));
        assert_eq!(catalog.resolve(0), Resolution::Unresolved);
    }

    #[test]
    fn parallel_readers_agree() {
        fn read(catalog: &Catalog, hashes: &[u32]) -> Vec<(Status, usize)> {
            hashes
                .iter()
                .map(|hash| (catalog.status(*hash), catalog.lookup(*hash).len()))
                .collect()
        }
        let (table, index) = leaked(&corpus());
        let catalog = Arc::new(Catalog::from_derived(DerivedNames::new(table, index)));
        let hashes: Vec<u32> = catalog.identifiers().collect();
        let first = read(&catalog, &hashes);
        let mut handles = Vec::new();
        for _ in 0..8 {
            let catalog = catalog.clone();
            let hashes = hashes.clone();
            handles.push(std::thread::spawn(move || read(&catalog, &hashes)));
        }
        for handle in handles {
            assert_eq!(handle.join().expect("a reader finished"), first);
        }
    }

    #[test]
    fn a_large_collision_group_keeps_every_distinct_text_in_table_order() {
        // A group larger than `LINEAR_GROUP` is deduplicated by sorting. The
        // duplicate is the last entry, so it can only be recognised after the
        // sort, and the kept order stays the table's.
        let source: &'static str = Box::leak(
            (0..LINEAR_GROUP + 6)
                .map(|index| format!("t{index:02}\n"))
                .collect::<String>()
                .into_boxed_str(),
        );
        let table = borrowed_table(source.lines());
        let group: Vec<IndexEntry> = (0..source.lines().count())
            .map(|entry| IndexEntry {
                hash: 0,
                text: TextRef {
                    entry: entry as u32,
                    start: 0,
                    len: 3,
                },
                context: None,
            })
            .collect();
        let mut with_duplicate = group.clone();
        with_duplicate.push(group[10]);

        let mut kept = Vec::new();
        push_distinct_by_text(table, &with_duplicate, &mut kept);
        let texts: Vec<&str> = kept.iter().map(|entry| entry.text.text_of(table)).collect();
        assert_eq!(texts, source.lines().collect::<Vec<&str>>());
    }

    #[test]
    fn a_catalog_beyond_the_former_hash_budget_keeps_every_name() {
        // The removed budget admitted 1,048,576 distinct hashes. This corpus
        // has more, and the last name is offered after the old cut-off, so a
        // surviving budget would have dropped it.
        const COUNT: usize = 1_056_000;
        let source: &'static str = Box::leak(names(COUNT).into_boxed_str());
        let table = borrowed_table(source.lines());
        let index: &'static NameIndex = Box::leak(Box::new(NameIndex::build(table)));
        let mut catalog = Catalog::from_derived(DerivedNames::new(table, index));

        assert!(catalog.len() > 1_048_576, "only {} hashes", catalog.len());
        assert!(
            catalog.len() > COUNT - 1_000,
            "{} of {COUNT} names",
            catalog.len()
        );
        for name in ["id0", "id528000", "id1055999"] {
            assert!(
                catalog.resolves(identifier_hash(name.as_bytes())),
                "{name} does not resolve"
            );
        }
        let hashes: Vec<u32> = catalog.identifiers().collect();
        assert_eq!(hashes.len(), catalog.len());

        // An overlay above the old budget: names the index already holds add
        // nothing, names it does not add exactly their own hashes.
        let mut overlay = Catalog::new();
        for name in ["id0", "id1055999", "beyond-table-a", "beyond-table-b"] {
            assert!(
                overlay
                    .insert(name, super::super::Source::Dictionary)
                    .is_some()
            );
        }
        let added = ["beyond-table-a", "beyond-table-b"]
            .iter()
            .filter(|name| catalog.status(identifier_hash(name.as_bytes())) == Status::Unresolved)
            .count();
        assert_eq!(added, 2, "the overlay names are new");
        let before = catalog.len();
        catalog.merge(overlay);
        assert_eq!(catalog.len(), before + added);
        assert!(catalog.len() > 1_048_576);
        let shared = catalog.lookup(identifier_hash(b"id0"));
        assert_eq!(shared.len(), 1);
        assert_eq!(shared[0].sources, [super::super::Source::Dictionary]);
    }

    #[test]
    fn two_catalogs_over_one_index_share_it() {
        let (table, index) = leaked(&corpus());
        let first = Catalog::from_derived(DerivedNames::new(table, index));
        let second = Catalog::from_derived(DerivedNames::new(table, index));
        // Equal because both layers read the same table and the same index;
        // neither derived one.
        assert_eq!(first, second);
        let hash = identifier_hash(b"fMass");
        assert_eq!(first.lookup(hash).to_vec(), second.lookup(hash).to_vec());
    }

    #[test]
    fn the_index_keeps_global_and_contextual_texts_apart() {
        use crate::rpf::names::{NameContext, StringTable, TableEntry, Use};

        let owner = NameContext::structure(0x1234_5678);
        let mut table = StringTable::default();
        for (name, context) in [("aqaa", None), ("elue", Some(owner))] {
            table.add(TableEntry {
                name: name.into(),
                uses: Use::IDENTIFIER,
                declared: None,
                context,
            });
        }
        let table: &'static StringTable = Box::leak(Box::new(table));
        let index: &'static NameIndex = Box::leak(Box::new(NameIndex::build(table)));
        let hash = identifier_hash(b"aqaa");
        let global: Vec<String> = index
            .texts(table, hash)
            .map(|text| text.into_owned())
            .collect();
        assert_eq!(global, ["aqaa"]);
        let exact: Vec<String> = index
            .texts_in_context(table, hash, Some(owner))
            .map(|text| text.into_owned())
            .collect();
        assert_eq!(exact, ["elue"]);
        assert!(index.has_context(hash));
    }

    #[test]
    fn a_text_offset_that_does_not_fit_u32_is_refused() {
        assert!(text_ref(0, u32::MAX as usize, 1).is_some());
        #[cfg(target_pointer_width = "64")]
        assert!(text_ref(0, u32::MAX as usize + 1, 1).is_none());
    }
}
